#!/usr/bin/env bash
# needs-triage.sh: whether iterate-pr triages this cycle (#3308), and how a review stop's gate
# feedback decides it (#3721).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

run_needs() { # PRIOR_CONTEXTS [GATE_FEEDBACK]
  run_script needs-triage.sh "PRIOR_CONTEXTS=$1" "GATE_FEEDBACK=${2:-}"
}

agg_entry() { # BLOCKING(true|false)
  jq -cn --argjson b "$1" '{step: "review-aggregator", iteration: 0, context: "",
    markers: (if $b then ["has_blocking_findings"] else [] end),
    structured_output: ({blocking_findings: (if $b then [{reviewer: "Performance", file: "a", line: 1}] else [] end)} | tojson)}'
}
fcr_entry() { # COUNT
  jq -cn --argjson n "$1" '{step: "fetch-change-requests", iteration: 0, context: "", markers: [],
    structured_output: ({change_requests: [range(0; $n) | {id: ., body: "please change"}]} | tojson)}'
}
stop_entry() { # STOPPED(true|false)
  jq -cn --argjson s "$1" '{step: "review-stop", iteration: 0, context: "",
    markers: (if $s then ["stop_for_review"] else [] end),
    structured_output: ({review_stop_reason: (if $s then "repeat" else "" end)} | tojson)}'
}
arr() { jq -cs '.'; }

case_begin "blocking findings without a stop: triage, no gate feedback"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry false; } | arr)"
assert_exit 0
assert_marker needs_triage
assert_jq '.review_gate_feedback == ""'

case_begin "change requests alone: triage"
run_needs "$( { fcr_entry 2; agg_entry false; stop_entry false; } | arr)"
assert_marker needs_triage

case_begin "nothing blocking: no triage, the field still emitted"
run_needs "$( { fcr_entry 0; agg_entry false; } | arr)"
assert_no_markers
assert_jq '.review_gate_feedback == ""'

case_begin "a review stop approved without feedback skips triage despite findings and change requests"
run_needs "$( { fcr_entry 1; agg_entry true; stop_entry true; } | arr)" ""
assert_exit 0
assert_no_markers
assert_jq '.review_gate_feedback == ""'
assert_context_contains "without feedback"

case_begin "a review stop approved with feedback triages with it"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry true; } | arr)" "Keep the ASCII fast path; drop the non-ASCII finding."
assert_marker needs_triage
assert_jq '.review_gate_feedback == "Keep the ASCII fast path; drop the non-ASCII finding."'

case_begin "feedback without a stop this cycle (an earlier gate's) is ignored"
run_needs "$( { stop_entry true; fcr_entry 0; agg_entry true; stop_entry false; } | arr)" "old feedback"
assert_marker needs_triage
assert_jq '.review_gate_feedback == ""'

case_begin "a literal placeholder counts as no feedback"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry true; } | arr)" '{{human_approval.feedback}}'
assert_no_markers
assert_jq '.review_gate_feedback == ""'

case_begin "invalid prior contexts: no triage, exit 0"
run_needs "not json"
assert_exit 0
assert_no_markers
assert_jq '.review_gate_feedback == ""'

finish

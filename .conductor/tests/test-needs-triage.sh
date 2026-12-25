#!/usr/bin/env bash
# needs-triage.sh: whether iterate-pr triages this cycle (#3308), and how a review stop's gate
# decides it (#3721): approved accepts the PR, rejected (on_reject = continue, #3724) runs another
# round with the feedback.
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
rejected_entry() {
  jq -cn '{step: "stop-gate-rejected", iteration: 0, context: "", markers: ["stop_gate_rejected"]}'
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
assert_context_contains "approved"

case_begin "a review stop approved with a note still accepts the PR: no triage, the note not passed on"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry true; } | arr)" "Looks fine, ship it."
assert_no_markers
assert_jq '.review_gate_feedback == ""'
assert_context_contains "accepted as it stands"

case_begin "a review stop rejected with feedback triages with it"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry true; rejected_entry; } | arr)" "Keep the ASCII fast path; drop the non-ASCII finding."
assert_marker needs_triage
assert_jq '.review_gate_feedback == "Keep the ASCII fast path; drop the non-ASCII finding."'
assert_context_contains "rejected with feedback"

case_begin "a review stop rejected without feedback triages as usual"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry true; rejected_entry; } | arr)" ""
assert_marker needs_triage
assert_jq '.review_gate_feedback == ""'
assert_context_contains "rejected without feedback"

case_begin "an earlier cycle's rejection doesn't count: this cycle's gate was approved"
run_needs "$( { stop_entry true; rejected_entry; fcr_entry 0; agg_entry true; stop_entry true; } | arr)" "old feedback"
assert_no_markers
assert_jq '.review_gate_feedback == ""'

case_begin "feedback without a stop this cycle (an earlier gate's) is ignored"
run_needs "$( { stop_entry true; fcr_entry 0; agg_entry true; stop_entry false; } | arr)" "old feedback"
assert_marker needs_triage
assert_jq '.review_gate_feedback == ""'

case_begin "a literal placeholder counts as no feedback"
run_needs "$( { fcr_entry 0; agg_entry true; stop_entry true; rejected_entry; } | arr)" '{{human_approval.feedback}}'
assert_marker needs_triage
assert_jq '.review_gate_feedback == ""'

# A bot's reply can't answer a Security finding, so the review stop shows it (#3853).
answered_entry() { # ANSWERED_BY_PERSON(true|false)
  jq -cn --argjson p "$1" '{step: "review-aggregator", iteration: 0, context: "", markers: [],
    structured_output: ({blocking_findings: [], answered_findings: [
      {reviewer: "Security", file: "a", line: 1, answered_by_person: $p}]} | tojson)}'
}

case_begin "a rejected stop whose only finding is a bot-answered Security one triages"
run_needs "$( { fcr_entry 0; answered_entry false; stop_entry true; rejected_entry; } | arr)" ""
assert_marker needs_triage

case_begin "a bot-answered Security finding alone triages; a person's answer doesn't"
run_needs "$( { fcr_entry 0; answered_entry false; stop_entry false; } | arr)"
assert_marker needs_triage
run_needs "$( { fcr_entry 0; answered_entry true; stop_entry false; } | arr)"
assert_no_markers

case_begin "invalid prior contexts: no triage, exit 0"
run_needs "not json"
assert_exit 0
assert_no_markers
assert_jq '.review_gate_feedback == ""'

# #4413: a history too large for the environment arrives as PRIOR_CONTEXTS_FILE.
case_begin "a history of 300,000 bytes in PRIOR_CONTEXTS_FILE triages as in PRIOR_CONTEXTS"
big_compare "$( { fcr_entry 2; agg_entry true; stop_entry false; } | arr)" run_script needs-triage.sh GATE_FEEDBACK=
assert_exit 0
assert_marker needs_triage
assert_context_contains "2 change request candidates"

case_begin "a rejected review stop in a 300,000-byte PRIOR_CONTEXTS_FILE passes the feedback on as in PRIOR_CONTEXTS"
big_compare "$( { fcr_entry 0; agg_entry true; stop_entry true; rejected_entry; } | arr)" \
  run_script needs-triage.sh "GATE_FEEDBACK=Keep the fast path."
assert_marker needs_triage
assert_jq '.review_gate_feedback == "Keep the fast path."'

case_begin "a PRIOR_CONTEXTS_FILE that can't be read fails the step and names the file"
D=$(scratch_dir)
run_with_prior_file "$D/missing.json" "$(big_exec_guard)" run_script needs-triage.sh GATE_FEEDBACK=
assert_exit 1
assert_stderr_contains "$D/missing.json"
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"

finish

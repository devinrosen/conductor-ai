#!/usr/bin/env bash
# disputed-reviewers.sh: which reviewers a pushback-only re-review re-runs (#3720).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

run_disputed() { run_script disputed-reviewers.sh "PRIOR_CONTEXTS=$1"; }

# agg_entry BLOCKING_JSON — a review-aggregator entry with these blocking findings.
agg_entry() {
  jq -cn --argjson b "$1" '{step: "review-aggregator", iteration: 0, context: "", markers: [],
    structured_output: ({blocking_findings: $b, overall_approved: ($b | length == 0), summary: "s"} | tojson)}'
}
# bf REVIEWER [ALSO_JSON] — a blocking finding.
bf() {
  jq -cn --arg r "$1" --argjson also "${2:-[]}" \
    '{reviewer: $r, file: "src/a.rs", line: 1, severity: "warning", message: "m"}
     + (if ($also | length) > 0 then {also_raised_by: $also} else {} end)'
}
# triage_entry TRIAGED_JSON
triage_entry() {
  jq -cn --argjson t "$1" '{step: "triage-reviews", iteration: 0, context: "", markers: ["has_pushback"],
    structured_output: ({triaged: $t} | tojson)}'
}
tr_item() { # REVIEWER OUTCOME [SOURCE]
  jq -cn --arg r "$1" --arg o "$2" --arg s "${3:-}" \
    '{file: "src/a.rs", line: 1, reviewer: $r, outcome: $o, reason: "x"} + (if $s != "" then {source: $s} else {} end)'
}
arr() { jq -cs '.'; }

case_begin "one disputed Performance warning: only review-performance"
run_disputed "$( { agg_entry "[$(bf Performance)]"; triage_entry "[$(tr_item Performance pushback)]"; } | arr)"
assert_exit 0
assert_no_markers
assert_jq '.only_reviewers == "review-performance"'
assert_context_contains "Performance"

case_begin "also_raised_by adds its reviewers"
run_disputed "$(agg_entry "[$(bf Performance '["Error Handling"]')]" | arr)"
assert_jq '.only_reviewers == "review-error-handling,review-performance"'

case_begin "triage pushback and clarify reviewers are included; a change request is not"
run_disputed "$( { agg_entry "[$(bf Performance)]"
  triage_entry "[$(tr_item Security pushback), $(tr_item 'Test Coverage' clarify), $(tr_item Architecture address), $(tr_item alice pushback change-request)]"; } | arr)"
assert_jq '.only_reviewers == "review-performance,review-security,review-test-coverage"'

case_begin "Workflow Validation maps to validate-workflows; a hook reviewer to its review- step"
run_disputed "$(agg_entry "[$(bf 'Workflow Validation'), $(bf 'DB Migrations')]" | arr)"
assert_jq '.only_reviewers == "review-db-migrations,validate-workflows"'

case_begin "the latest review-aggregator and triage entries win"
run_disputed "$( { agg_entry "[$(bf Security)]"; agg_entry "[$(bf Performance)]"; } | arr)"
assert_jq '.only_reviewers == "review-performance"'

case_begin "an Aggregator finding belongs to no reviewer: the full review"
run_disputed "$(agg_entry "[$(bf Performance), $(bf Aggregator)]" | arr)"
assert_exit 0
assert_jq '.only_reviewers == ""'
assert_context_contains "Aggregator"

case_begin "no blocking finding and no pushback: the full review"
run_disputed "$(agg_entry '[]' | arr)"
assert_exit 0
assert_jq '.only_reviewers == ""'

case_begin "a bot-answered Security finding is disputed; a person's answer isn't (#3853)"
for person in false true; do
  run_disputed "$(agg_entry "[$(bf Performance)]" | jq -c --argjson a "[$(bf Security)]" --argjson p "$person" \
    '.structured_output |= (fromjson + {answered_findings: ($a | map(. + {answered_by_person: $p}))} | tojson)' | arr)"
  if [ "$person" = false ]; then
    assert_jq '.only_reviewers == "review-performance,review-security"'
  else
    assert_jq '.only_reviewers == "review-performance"'
  fi
done

case_begin "no prior contexts: the full review, not a failure"
run_disputed ""
assert_exit 0
assert_jq '.only_reviewers == ""'

finish

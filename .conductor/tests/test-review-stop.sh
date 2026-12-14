#!/usr/bin/env bash
# review-stop.sh: iterate-pr stops at the human_approval gate on a repeated finding or at the
# round cap (#3721).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

run_stop() { # PRIOR_CONTEXTS [MAX_REVIEW_ROUNDS]
  if [ "$#" -ge 2 ]; then
    run_script review-stop.sh "PRIOR_CONTEXTS=$1" "MAX_REVIEW_ROUNDS=$2"
  else
    run_script review-stop.sh "PRIOR_CONTEXTS=$1"
  fi
}

# agg_entry BLOCKING_JSON — a review-aggregator entry with these blocking findings.
agg_entry() {
  jq -cn --argjson b "$1" '{step: "review-aggregator", iteration: 0, context: "",
    markers: (if ($b | length) > 0 then ["has_blocking_findings"] else [] end),
    structured_output: ({blocking_findings: $b, overall_approved: ($b | length == 0), summary: "s"} | tojson)}'
}
# bf REVIEWER FILE LINE MESSAGE [EXTRA_JSON] — a blocking finding.
bf() {
  local extra="${5:-}"
  [ -n "$extra" ] || extra='{}'
  jq -cn --arg r "$1" --arg f "$2" --argjson l "$3" --arg m "$4" --argjson extra "$extra" \
    '{reviewer: $r, file: $f, line: $l, severity: "warning", title: "t", message: $m} + $extra'
}
# triage_entry TRIAGED_JSON
triage_entry() {
  jq -cn --argjson t "$1" '{step: "triage-reviews", iteration: 0, context: "", markers: [],
    structured_output: ({triaged: $t} | tojson)}'
}
# tr_item REVIEWER FILE LINE OUTCOME REASON [SOURCE]
tr_item() {
  jq -cn --arg r "$1" --arg f "$2" --argjson l "$3" --arg o "$4" --arg why "$5" --arg s "${6:-}" \
    '{file: $f, line: $l, reviewer: $r, outcome: $o, reason: $why} + (if $s != "" then {source: $s} else {} end)'
}
arr() { jq -cs '.'; }

assert_all_fields() {
  assert_jq 'has("markers") and has("context") and has("review_stop_reason") and has("review_rounds") and has("review_stop_prompt")'
  assert_jq '[.review_blocking, .review_repeated, .review_max_rounds] | all(type == "string")'
}
# assert_counts BLOCKING REPEATED MAX_ROUNDS — the three number fields, exactly.
assert_counts() {
  assert_jq ".review_blocking == \"$1\" and .review_repeated == \"$2\" and .review_max_rounds == \"$3\""
}

case_begin "a finding re-raised by the same reviewer on the same file after a pushback stops at the gate"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates per call')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'only ASCII reaches this path')]"
  agg_entry "[$(bf Performance src/a.rs 12 'still allocates for non-ASCII text')]"; } | arr)"
assert_exit 0
assert_marker stop_for_review
assert_all_fields
assert_jq '.review_stop_reason == "repeat"'
assert_jq '.review_rounds == "2"'
assert_counts 1 1 3
assert_jq '.context == "Stopping at the review gate (repeat): round 2 of 3, 1 blocking findings, 1 repeated."'
assert_jq '.review_stop_prompt | contains("**Performance** `src/a.rs:12`")'
assert_jq '.review_stop_prompt | contains("pushed back on in round 1: only ASCII reaches this path")'
assert_jq '.review_stop_prompt | contains("raised in rounds 1, 2")'
assert_jq '.review_stop_prompt | contains("**Approve** to accept the PR as it stands")'
assert_jq '.review_stop_prompt | contains("**Reject** to run another round")'

case_begin "addressed and then raised again narrowed (a line within 10) stops"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 40 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 40 address 'valid')]"
  agg_entry "[$(bf Performance src/a.rs 48 'allocates on the slow path')]"; } | arr)"
assert_marker stop_for_review
assert_jq '.review_stop_reason == "repeat"'
assert_jq '.review_stop_prompt | contains("addressed in round 1")'

case_begin "carried_from matches on reviewer and file whatever the line"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 address 'valid')]"
  agg_entry "[$(bf Performance src/a.rs 200 'Still open from the previous review' '{"carried_from": "abc123"}')]"; } | arr)"
assert_marker stop_for_review
assert_jq '.review_stop_reason == "repeat"'

case_begin "a far line without carried_from is not a repeat"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 address 'valid')]"
  agg_entry "[$(bf Performance src/a.rs 200 'another problem')]"; } | arr)"
assert_no_markers
assert_all_fields
assert_jq '.review_stop_reason == "" and .review_stop_prompt == "" and .review_rounds == "2"'

case_begin "a repeat found through also_raised_by stops"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates' '{"also_raised_by": ["Architecture"]}')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'fine')]"
  agg_entry "[$(bf Architecture src/a.rs 11 'allocates')]"; } | arr)"
assert_marker stop_for_review
assert_jq '.review_stop_reason == "repeat"'

case_begin "a clarify counts as an earlier triage"
run_stop "$( { agg_entry "[$(bf 'Error Handling' src/b.rs 5 'unwrap')]"
  triage_entry "[$(tr_item 'Error Handling' src/b.rs 5 clarify 'which error?')]"
  agg_entry "[$(bf 'Error Handling' src/b.rs 5 'unwrap')]"; } | arr)"
assert_marker stop_for_review

case_begin "the round cap stops with every open blocking finding in the prompt"
run_stop "$( { agg_entry "[$(bf Security src/a.rs 1 'first')]"
  triage_entry "[$(tr_item Security src/a.rs 1 address 'valid')]"
  agg_entry "[$(bf Performance src/b.rs 1 'second')]"
  triage_entry "[$(tr_item Performance src/b.rs 1 address 'valid')]"
  agg_entry "[$(bf Architecture src/c.rs 1 'third arch'), $(bf 'Test Coverage' src/d.rs 3 'third tests')]"; } | arr)" 3
assert_marker stop_for_review
assert_all_fields
assert_jq '.review_stop_reason == "cap"'
assert_jq '.review_rounds == "3"'
assert_counts 2 0 3
assert_jq '.review_stop_prompt | contains("round 3 of 3")'
assert_jq '.review_stop_prompt | contains("**Architecture** `src/c.rs:1`") and contains("third arch")'
assert_jq '.review_stop_prompt | contains("**Test Coverage** `src/d.rs:3`") and contains("third tests")'

case_begin "a repeat at the cap reports both"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'fine')]"
  agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"; } | arr)" 2
assert_marker stop_for_review
assert_jq '.review_stop_reason == "repeat+cap"'
assert_counts 1 1 2

case_begin "findings that change each round under the cap don't stop"
run_stop "$( { agg_entry "[$(bf Security src/a.rs 1 'first')]"
  triage_entry "[$(tr_item Security src/a.rs 1 address 'valid')]"
  agg_entry "[$(bf Performance src/b.rs 1 'second')]"; } | arr)" 3
assert_exit 0
assert_no_markers
assert_all_fields
assert_jq '.review_stop_reason == "" and .review_stop_prompt == ""'
assert_counts 1 0 3
assert_jq '.context == "Review round 2 of 3, 1 blocking findings, none repeated; no stop."'

case_begin "a run whose findings resolve doesn't stop at or past the cap"
run_stop "$( { agg_entry "[$(bf Security src/a.rs 1 'first')]"
  triage_entry "[$(tr_item Security src/a.rs 1 address 'valid')]"
  agg_entry "[$(bf Performance src/b.rs 1 'second')]"
  triage_entry "[$(tr_item Performance src/b.rs 1 address 'valid')]"
  agg_entry '[]'; } | arr)" 3
assert_no_markers
assert_jq '.review_rounds == "3" and .review_stop_reason == ""'
assert_counts 0 0 3

case_begin "a first review with no findings reports 0, not empty"
run_stop "$(agg_entry '[]' | arr)"
assert_exit 0
assert_no_markers
assert_all_fields
assert_jq '.review_rounds == "1"'
assert_counts 0 0 3

case_begin "the same file from a different reviewer is not a repeat"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'fine')]"
  agg_entry "[$(bf Security src/a.rs 10 'injection')]"; } | arr)"
assert_no_markers

case_begin "the same reviewer on a different file is not a repeat"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'fine')]"
  agg_entry "[$(bf Performance src/b.rs 10 'allocates')]"; } | arr)"
assert_no_markers

case_begin "change-request triage entries are ignored"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 address 'asked' change-request)]"
  agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"; } | arr)"
assert_no_markers

case_begin "a triage entry after the latest aggregator is not an earlier round"
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'fine')]"; } | arr)"
assert_no_markers
assert_jq '.review_rounds == "1"'

case_begin "MAX_REVIEW_ROUNDS falls back to 3 when empty, not a number, 0 or a literal placeholder"
THREE="$( { agg_entry "[$(bf Security src/a.rs 1 'a')]"; agg_entry "[$(bf Performance src/b.rs 1 'b')]"
  agg_entry "[$(bf Architecture src/c.rs 1 'c')]"; } | arr)"
TWO="$( { agg_entry "[$(bf Security src/a.rs 1 'a')]"; agg_entry "[$(bf Performance src/b.rs 1 'b')]"; } | arr)"
for bad in "" abc 0 -1 '{{max_review_rounds}}'; do
  run_stop "$TWO" "$bad"
  assert_no_markers
  assert_counts 1 0 3
  run_stop "$THREE" "$bad"
  assert_marker stop_for_review
  assert_jq '.review_stop_reason == "cap"'
  assert_counts 1 0 3
done
run_stop "$THREE" abc
assert_context_contains "not a positive integer"

case_begin "MAX_REVIEW_ROUNDS=1 stops on the first blocking review"
run_stop "$(agg_entry "[$(bf Security src/a.rs 1 'a')]" | arr)" 1
assert_marker stop_for_review
assert_jq '.review_stop_reason == "cap" and .review_rounds == "1"'

case_begin "no aggregator yet: no stop"
run_stop "$(triage_entry '[]' | arr)"
assert_exit 0
assert_no_markers
assert_all_fields
assert_counts "" "" ""

case_begin "missing or invalid prior contexts: exit 0, no stop"
run_stop ""
assert_exit 0
assert_no_markers
assert_all_fields
assert_jq '.review_stop_prompt == ""'
assert_counts "" "" ""
run_stop "not json"
assert_exit 0
assert_no_markers
assert_all_fields
assert_counts "" "" ""

finish

#!/usr/bin/env bash
# review-stop.sh: iterate-pr stops at the human_approval gate on a repeated finding or at the
# round cap (#3721).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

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

# submitted HEAD INCOMPLETE [ID] — the submit-review entry that follows a new review's aggregator.
submitted() {
  jq -cn --arg h "$1" --argjson inc "$2" --argjson id "${3:-55}" '{step: "submit-review", iteration: 0, context: "",
    markers: [], structured_output: ({review_id: $id, reviewed_sha: $h, incomplete: $inc} | tojson)}'
}
HEAD_SHA=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
OLD_SHA=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb

assert_all_fields() {
  assert_jq '[.review_stop_pr, .review_stop_head, .review_stop_review_id, .review_stop_incomplete] | all(type == "string")'
  assert_jq '.review_stop_findings | type == "array"'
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
# No submit-review entry: nothing can be accepted, and the prompt says so (#3853).
assert_jq '.review_stop_prompt | contains("**Approve** only stops iterating: the PR will not merge on it")'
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

case_begin "MAX_REVIEW_ROUNDS falls back to 3 when empty, not a number or 0"
THREE="$( { agg_entry "[$(bf Security src/a.rs 1 'a')]"; agg_entry "[$(bf Performance src/b.rs 1 'b')]"
  agg_entry "[$(bf Architecture src/c.rs 1 'c')]"; } | arr)"
TWO="$( { agg_entry "[$(bf Security src/a.rs 1 'a')]"; agg_entry "[$(bf Performance src/b.rs 1 'b')]"; } | arr)"
for bad in "" abc 0 -1; do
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

# --- what the gate shows, for an acceptance (#3853) ---

# two_findings_repeat — a repeat of one finding, with another one open, on a new review.
two_findings_repeat() { # HEAD INCOMPLETE
  { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
    submitted "$OLD_SHA" false 11
    triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'fine')]"
    agg_entry "[$(bf Performance src/a.rs 12 'still allocates'), $(bf Security src/b.rs 3 'unchecked path')]"
    submitted "$1" "$2" 6325627099; } | arr
}

case_begin "a stop records the PR, the commit, the review and every blocking finding"
run_script review-stop.sh "PRIOR_CONTEXTS=$(two_findings_repeat "$HEAD_SHA" false)" PR_NUMBER=7
assert_marker stop_for_review
assert_all_fields
assert_jq '.review_stop_reason == "repeat"'
assert_jq ".review_stop_pr == \"7\" and .review_stop_head == \"$HEAD_SHA\""
assert_jq '.review_stop_review_id == "6325627099" and .review_stop_incomplete == "false"'
assert_jq '.review_stop_findings == [
  {reviewer: "Performance", file: "src/a.rs", line: 12, severity: "warning", message: "still allocates"},
  {reviewer: "Security", file: "src/b.rs", line: 3, severity: "warning", message: "unchecked path"}]'

case_begin "on a repeat the prompt also lists the other open blocking findings"
assert_jq '.review_stop_prompt | contains("**Other open blocking findings:**")'
assert_jq '.review_stop_prompt | contains("**Security** `src/b.rs:3` (warning): unchecked path")'
assert_jq '[.review_stop_prompt | match("src/a.rs:12"; "g")] | length == 1'

case_begin "the prompt names the commit and says what each answer leads to"
assert_jq '.review_stop_prompt | contains("**Approve** to accept these findings at commit `aaaaaaa`")'
assert_jq '.review_stop_prompt | contains("goes on to `verify-and-merge`") and contains("outside the queue, run `verify-and-merge`")'
assert_jq '.review_stop_prompt | contains("New commits need a review") and contains("still needs its sign-off")'
assert_jq '.review_stop_prompt | contains("**Reject** to run another round") and contains("**Cancel** the run")'

case_begin "a long message is recorded whole, though the prompt cuts it"
LONG=$(printf 'x%.0s' $(seq 1 400))
run_script review-stop.sh "PRIOR_CONTEXTS=$( { agg_entry "[$(bf Security src/a.rs 1 "$LONG")]"; submitted "$HEAD_SHA" false; } | arr)" \
  PR_NUMBER=7 MAX_REVIEW_ROUNDS=1
assert_marker stop_for_review
assert_jq '.review_stop_findings[0].message | length == 400'
assert_jq '.review_stop_prompt | contains("**Open blocking findings**") and (contains("Other open") | not)'

case_begin "a reused review gives its own ID and commit, not an earlier submit-review's"
REUSED=$(agg_entry "[$(bf Security src/a.rs 1 'a')]" \
  | jq -c --arg h "$HEAD_SHA" '.structured_output |= (fromjson + {review_id: 77, reviewed_sha: $h, incomplete: false} | tojson)')
run_script review-stop.sh "PRIOR_CONTEXTS=$( { agg_entry '[]'; submitted "$OLD_SHA" false 11; printf '%s\n' "$REUSED"; } | arr)" \
  PR_NUMBER=7 MAX_REVIEW_ROUNDS=1
assert_marker stop_for_review
assert_jq ".review_stop_head == \"$HEAD_SHA\" and .review_stop_review_id == \"77\" and .review_stop_incomplete == \"false\""

case_begin "a submit-review entry from before the latest review is not used"
run_script review-stop.sh "PRIOR_CONTEXTS=$( { agg_entry '[]'; submitted "$OLD_SHA" false 11; agg_entry "[$(bf Security src/a.rs 1 'a')]"; } | arr)" \
  PR_NUMBER=7 MAX_REVIEW_ROUNDS=1
assert_marker stop_for_review
assert_jq '.review_stop_head == "" and .review_stop_review_id == "" and .review_stop_incomplete == ""'

case_begin "an incomplete review or an unknown PR: approving only stops iterating"
run_script review-stop.sh "PRIOR_CONTEXTS=$(two_findings_repeat "$HEAD_SHA" true)" PR_NUMBER=7
assert_marker stop_for_review
assert_jq '.review_stop_incomplete == "true"'
assert_jq '.review_stop_prompt | contains("**Approve** only stops iterating") and contains("the review is incomplete") and contains("In the queue the item then fails.")'
for pr in ""; do
  run_script review-stop.sh "PRIOR_CONTEXTS=$(two_findings_repeat "$HEAD_SHA" false)" "PR_NUMBER=$pr"
  assert_jq '.review_stop_pr == ""'
  assert_jq '.review_stop_prompt | contains("**Approve** only stops iterating") and contains("PR number is not known")'
done

case_begin "a result without its commit fails the step and names the field (#4729)"
run_script review-stop.sh "PRIOR_CONTEXTS=$(two_findings_repeat "" false)" PR_NUMBER=7
assert_exit 1
assert_stderr_contains '`reviewed_sha`: expected a 40-character commit, got ""'
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"

case_begin "a conductor without review-result only warns (#4729)"
OLD_CONDUCTOR="$(scratch_dir)/conductor"
printf '%s\n' '#!/bin/sh' "echo \"error: unrecognized subcommand 'review-result'\" >&2" 'exit 2' > "$OLD_CONDUCTOR"
chmod +x "$OLD_CONDUCTOR"
run_script review-stop.sh "PRIOR_CONTEXTS=$(two_findings_repeat "" false)" PR_NUMBER=7 VERIFY_CONFIG_CONDUCTOR="$OLD_CONDUCTOR"
assert_exit 0
assert_marker stop_for_review
assert_stderr_contains "the result of submit-review is not checked"
assert_jq '.review_stop_prompt | contains("**Approve** only stops iterating") and contains("reviewed commit is not known")'

case_begin "a Security finding only a bot answered is shown and recorded, as the review posts it"
ANSWERED=$(agg_entry "[$(bf Performance src/a.rs 1 'a')]" | jq -c '
  def sec($line; $person): {reviewer: "Security", file: "src/b.rs", line: $line, severity: "warning",
    message: "by \(if $person then "a person" else "a bot" end)", answered_by: "x", reply: "r", answered_by_person: $person};
  .structured_output |= (fromjson + {answered_findings: [sec(3; false), sec(40; true),
    {reviewer: "Architecture", file: "src/c.rs", line: 1, severity: "warning", message: "m"}]} | tojson)')
run_script review-stop.sh "PRIOR_CONTEXTS=$( { printf '%s\n' "$ANSWERED"; submitted "$HEAD_SHA" false; } | arr)" \
  PR_NUMBER=7 MAX_REVIEW_ROUNDS=1
assert_marker stop_for_review
assert_counts 2 0 1
assert_jq '.review_stop_findings == [
  {reviewer: "Performance", file: "src/a.rs", line: 1, severity: "warning", message: "a"},
  {reviewer: "Security", file: "src/b.rs", line: 3, severity: "warning", message: "by a bot"}]'
assert_jq '.review_stop_prompt | contains("by a bot") and (contains("by a person") | not)'

case_begin "no stop: the acceptance fields are empty"
run_script review-stop.sh "PRIOR_CONTEXTS=$( { agg_entry "[$(bf Security src/a.rs 1 'a')]"; submitted "$HEAD_SHA" false; } | arr)" PR_NUMBER=7
assert_no_markers
assert_jq '[.review_stop_pr, .review_stop_head, .review_stop_review_id, .review_stop_incomplete] | all(. == "")'
assert_jq '.review_stop_findings == []'

case_begin "only sign-off findings open: stop with reason sign_off on the first round (#3986)"
SO='{"severity": "critical", "sign_off": true}'
run_script review-stop.sh "PRIOR_CONTEXTS=$( { agg_entry "[$(bf 'Test Coverage' src/t.rs 9 'Removed test gone has no cited decision' "$SO")]"
  submitted "$HEAD_SHA" false; } | arr)" PR_NUMBER=7
assert_exit 0
assert_marker stop_for_review
assert_all_fields
assert_jq '.review_stop_reason == "sign_off"'
assert_counts 1 0 3
assert_jq '.review_stop_prompt | contains("only findings that need a person'"'"'s sign-off are open")'
assert_jq '.review_stop_prompt | contains("**Test Coverage** `src/t.rs:9`")'
assert_jq '.review_stop_prompt | contains("**Approve** to accept the removal")'
assert_jq '.review_stop_prompt | contains("restore `<test>`")'
assert_jq '.review_stop_findings | length == 1'

case_begin "a sign-off stop on an incomplete review never says approving accepts the removal (#3986)"
run_stop "$( { agg_entry "[$(bf 'Test Coverage' src/t.rs 9 'gone' "$SO")]"; submitted "$HEAD_SHA" true; } | arr)"
assert_marker stop_for_review
assert_jq '.review_stop_prompt | contains("**Approve** only stops iterating")'
assert_jq '.review_stop_prompt | contains("to accept the removal") | not'
assert_jq '.review_stop_prompt | contains("restore `<test>`")'

case_begin "sign-off findings at the round cap: reason sign_off+cap"
run_stop "$( { agg_entry "[$(bf 'Test Coverage' src/t.rs 9 'gone' "$SO")]"; } | arr)" 1
assert_marker stop_for_review
assert_jq '.review_stop_reason == "sign_off+cap"'

case_begin "a sign-off finding next to another blocking finding: no sign_off stop"
run_stop "$( { agg_entry "[$(bf 'Test Coverage' src/t.rs 9 'gone' "$SO"),$(bf Performance src/a.rs 10 'allocates')]"; } | arr)"
assert_exit 0
assert_no_markers
assert_jq '.review_stop_reason == ""'

case_begin "the record keeps the sign-off findings apart, and the prompt says how long they hold (#4312)"
run_script review-stop.sh "PRIOR_CONTEXTS=$( { agg_entry "[$(bf 'Test Coverage' src/t.rs 4 'Removed test `gone`' '{"sign_off": true}')]"
  submitted "$HEAD_SHA" false; } | arr)" PR_NUMBER=7
assert_marker stop_for_review
assert_jq '.review_stop_sign_offs == .review_stop_findings and (.review_stop_sign_offs | length) == 1'
assert_jq '.review_stop_prompt | contains("is not asked about again on this PR while it stays removed or flipped")'
# At the cap, beside an ordinary finding, which is only in review_stop_findings.
run_stop "$( { agg_entry "[$(bf 'Test Coverage' src/t.rs 4 'Removed test `gone`' '{"sign_off": true}'), $(bf Performance src/a.rs 1 'allocates')]"
  submitted "$HEAD_SHA" false; } | arr)" 1
assert_marker stop_for_review
assert_jq '(.review_stop_findings | length) == 2 and [.review_stop_sign_offs[].file] == ["src/t.rs"]'
assert_jq '.review_stop_sign_offs[0] | keys == ["file", "line", "message", "reviewer", "severity"]'
run_stop "$( { agg_entry "[$(bf Performance src/a.rs 1 'allocates')]"; submitted "$HEAD_SHA" false; } | arr)" 1
assert_jq '.review_stop_sign_offs == []'
assert_jq '.review_stop_prompt | contains("not asked about again") | not'

# #4413: a history too large for the environment arrives as PRIOR_CONTEXTS_FILE.
case_begin "a history of 300,000 bytes in PRIOR_CONTEXTS_FILE stops at the gate as in PRIOR_CONTEXTS"
H="$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates per call')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 pushback 'only ASCII reaches this path')]"
  agg_entry "[$(bf Performance src/a.rs 12 'still allocates for non-ASCII text')]"; } | arr)"
big_compare "$H" run_script review-stop.sh
assert_exit 0
assert_marker stop_for_review
assert_jq '.review_stop_reason == "repeat" and .review_rounds == "2"'

case_begin "a PRIOR_CONTEXTS_FILE that can't be read fails the step and names the file"
D=$(scratch_dir)
run_with_prior_file "$D/missing.json" "$(big_exec_guard)" run_script review-stop.sh
assert_exit 1
assert_stderr_contains "$D/missing.json"
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"

finish

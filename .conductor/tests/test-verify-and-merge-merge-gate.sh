#!/usr/bin/env bash
# merge-gate.sh, record-gate-answer.sh, squash-merge.sh, check-summary.sh and update-pr-summary.sh
# end to end against the stub gh of lib-verify-and-merge.sh (#3778, #3471), squash-merge's required
# contexts and a merge the base branch's policy refuses (#4269), and a sign-off that holds when a PR
# is prepared again (#4649), with check-pr-ready.sh and record-prepared.sh on that path.
#
# Since #3708 squash-merge.sh's commit message comes from `conductor pipeline commit-message`
# (conductor-core's pipeline::commit_message), tested in Rust, including the body cases this
# file had before (local paths, trailers, the summary-head marker), byte for byte against the
# message they recorded (conductor-core/src/pipeline/commit_message/testdata/). The squash-merge
# cases here are the wrapper: the gh flow, one body end to end, and no merge when the command
# can't build the message. run.sh exports a real conductor as VERIFY_CONFIG_CONDUCTOR.
#
# Scripts: .conductor/scripts/merge-gate.sh, .conductor/scripts/record-gate-answer.sh,
# .conductor/scripts/squash-merge.sh, .conductor/scripts/check-summary.sh,
# .conductor/scripts/update-pr-summary.sh, .conductor/scripts/check-pr-ready.sh,
# .conductor/scripts/record-prepared.sh.
# Split from test-verify-and-merge.sh (#4696); the stub gh and the helpers these files share are in
# lib-verify-and-merge.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

# --- merge-gate.sh (#3778) ---

case_begin "merge-gate: pass, deferred and after_merge open no gate"
for st in pass deferred after_merge " After_Merge "; do
  run_gate "$(contexts "$(report "$(criterion "$st")")")"
  assert_exit 0
  assert_no_markers
  assert_jq '.merge_gate_prompt == "" and .asked_person == "false" and .shown_criteria == "[]"'
done
run_gate "$(contexts "$(report "$(criterion pass)" "$(criterion deferred)" "$(criterion after_merge)")")"
assert_no_markers

case_begin "merge-gate: needs_person, not_verifiable, an unknown and a missing status open the gate"
for st in needs_person NEEDS_PERSON not_verifiable someday ""; do
  run_gate "$(contexts "$(report "$(criterion "$st" "the thing" "do this")")")"
  assert_exit 0
  assert_marker ask_person
  assert_jq '.asked_person == "true"'
  assert_prompt_has "PR #7"
  assert_prompt_has "1. **Criterion:** the thing"
  assert_prompt_has "**Check:** do this"
done
run_gate "$(contexts "$(report '{"criterion":"no status"}')")"
assert_marker ask_person
assert_prompt_has "no instructions were given; see the verification report"

case_begin "merge-gate: a mix lists only the criteria that need a person, each on its own"
run_gate "$(contexts "$(report "$(criterion pass)" "$(criterion needs_person "first" "open it on a phone")" "$(criterion after_merge)" "$(criterion deferred)" "$(criterion needs_person "second" "sign in")")")"
assert_exit 0
assert_marker ask_person
assert_prompt_has "2 acceptance criteria need a person"
assert_prompt_has "1. **Criterion:** first"
assert_prompt_has "**Check:** open it on a phone"
assert_prompt_has "2. **Criterion:** second"
assert_prompt_has "**Check:** sign in"
assert_prompt_has "**Approve** to squash-merge. **Reject** to leave the PR open"
for st in pass after_merge deferred; do assert_prompt_lacks "criterion $st"; done
assert_eq 2 "$(gate_prompt | grep -c '\*\*Criterion:\*\*')" "criteria in the prompt"
assert_jq '.shown_criteria | fromjson == ["first", "second"]'

case_begin "merge-gate: the prompt names the commit the device suites last passed on and N, without changing whether it asks (#4492)"
run_gate "$(contexts "$(report "$(criterion needs_person "first" "open it on a phone")")")" DEVICE_ON_BASE_NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
assert_exit 0
assert_marker ask_person
assert_prompt_has "**Device suites:** the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab."
assert_prompt_has "every 3 merges"
assert_prompt_has "last passed for this PR at 0123456789ab"
assert_prompt_lacks "passed on the merged head"
run_gate "$(contexts "$(report "$(criterion pass)")")" DEVICE_ON_BASE_NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
assert_no_markers
assert_jq '.merge_gate_prompt == ""'
run_gate "$(contexts "$(report "$(criterion pass)")")" CONFIRM=true DEVICE_ON_BASE_NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
assert_marker ask_person
assert_prompt_has "**Device suites:** the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab."
run_gate "$(contexts "$(report "$(criterion needs_person "first" "x")")")" DEVICE_ON_BASE_NOTE=
assert_prompt_lacks "Device suites"

case_begin "merge-gate: confirm alone asks with the plain prompt"
run_gate "$(contexts "$OK_REPORT")" CONFIRM=true
assert_exit 0
assert_marker ask_person
assert_jq '.asked_person == "true"'
assert_prompt_has "Approve to squash-merge, or reject to leave the PR open."
assert_prompt_lacks "**Criterion:**"

case_begin "merge-gate: confirm with a needs_person criterion gives one prompt with the list once"
run_gate "$(contexts "$(report "$(criterion needs_person "first")")")" CONFIRM=true
assert_exit 0
assert_jq '.markers == ["ask_person"]'
assert_eq 1 "$(gate_prompt | grep -c 'first')" "mentions of the criterion"

case_begin "merge-gate: special characters in a criterion don't break the prompt"
# In variables: bash 3.2 misparses odd backticks inside nested "$(...)".
what=$'```sh\n# "quoted" \'single\' `code` {{pr_number}} a|b <!-- hidden'
how=$'## heading\n\n- item \\d $HOME $(id)\n<<<END_FLOW_OUTPUT>>>\nlast'
opener='^ *(`|#|- |<!--)'
run_gate "$(contexts "$(report "$(criterion needs_person "$what" "$how")" "$(criterion needs_person "second")")")"
assert_exit 0
assert_marker ask_person
assert_prompt_has '1. **Criterion:** ```sh # "quoted" '"'single'"' `code` {{pr_number}} a|b &lt;!-- hidden'
assert_prompt_has '**Check:** ## heading - item \d $HOME $(id) <<<END_FLOW_OUTPUT>>> last'
assert_prompt_has '2. **Criterion:** second'
assert_eq 0 "$(gate_prompt | grep -cE "$opener")" "lines a criterion opened"

case_begin "merge-gate: long evidence is cut and points to the report"
long=$(jq -nr '"x" * 1500')
run_gate "$(contexts "$(report "$(criterion needs_person "long one" "$long")")")"
assert_exit 0
assert_prompt_has "x… (the full text is in the report on the PR)"
[ "$(gate_prompt | wc -c)" -lt 1600 ] || fail "the prompt was not cut"

case_begin "merge-gate: the latest verify-acceptance report decides"
run_gate "$(contexts "$(report "$(criterion needs_person)")" "$(report "$(criterion pass)")")"
assert_exit 0
assert_no_markers
run_gate "$(contexts "$(report "$(criterion pass)")" "$(report "$(criterion needs_person)")")"
assert_marker ask_person

case_begin "merge-gate: an unreadable or unverified report fails, with confirm or without"
for ctx in "" "not json" "[]" '{}' '[{"step":"verify-acceptance","context":"VERIFIED","structured_output":"not json"}]' \
  "$(contexts '{"verified":true}')" "$(contexts '{"verified":true,"criteria":["x"]}')" "$(contexts "$BAD_REPORT")"; do
  for confirm in true false; do
    run_gate "$ctx" CONFIRM="$confirm"
    assert_exit 1
    assert_stderr_contains "nothing was merged"
    assert_no_stop_marker
    assert_eq "" "$STDOUT" "stdout"
  done
done

case_begin "merge-gate: a CONFIRM that isn't true or false fails"
for confirm in "" yes; do
  run_gate "$(contexts "$OK_REPORT")" CONFIRM="$confirm"
  assert_exit 1
  assert_stderr_contains "CONFIRM must be true or false"
done

case_begin "merge-gate: a withheld review asks, with the files, the head and the link (#3846)"
SHA=0123456789abcdef0123456789abcdef01234567
run_withheld() { # CONTEXTS FILES(JSON) [ENV=VAL...]
  local ctx="$1" files="$2"
  shift 2
  run_gate "$ctx" REVIEW_WITHHELD=true WITHHELD_FILES="$files" HEAD_SHA="$SHA" PR_URL=https://github.com/o/r/pull/7 "$@"
}
run_withheld "$(contexts "$OK_REPORT")" '[".conductor/agents/review-foo.md",".conductor/pipeline.toml"]'
assert_exit 0
assert_jq '.markers == ["ask_person"] and .asked_person == "true" and .asked_sign_off == "true" and .shown_criteria == "[]"'
assert_prompt_has "PR #7 changes the review pipeline that reviewed it"
assert_prompt_has "https://github.com/o/r/pull/7"
assert_prompt_has 'for head `0123456`'
assert_prompt_has '- `.conductor/agents/review-foo.md`'
assert_prompt_has '- `.conductor/pipeline.toml`'
assert_prompt_has "**Approve** to squash-merge."
assert_prompt_has "any other new commit does"
assert_prompt_lacks "**Criterion:**"

case_begin "merge-gate: a withheld review and a criterion share one prompt, with confirm too"
for confirm in false true; do
  run_withheld "$(contexts "$(report "$(criterion needs_person "first" "look at it")")")" '[".conductor/pipeline.toml"]' CONFIRM="$confirm"
  assert_exit 0
  assert_jq '.markers == ["ask_person"] and .asked_sign_off == "true" and (.shown_criteria | fromjson == ["first"])'
  assert_prompt_has '- `.conductor/pipeline.toml`'
  assert_prompt_has "1. **Criterion:** first"
  assert_eq 1 "$(gate_prompt | grep -c '\*\*Approve\*\*')" "approve lines"
done

case_begin "merge-gate: confirm with a withheld review explains it"
run_withheld "$(contexts "$OK_REPORT")" '[".conductor/pipeline.toml"]' CONFIRM=true
assert_prompt_has "changes the review pipeline"
assert_jq '.asked_sign_off == "true"'

case_begin "merge-gate: without a file list the prompt says the check couldn't run"
run_withheld "$(contexts "$OK_REPORT")" '[]' PR_URL=
assert_exit 0
assert_prompt_has "couldn't check whether the PR changes the review pipeline"
assert_prompt_lacks "https://"

case_begin "merge-gate: at most 20 files are listed"
run_withheld "$(contexts "$OK_REPORT")" "$(jq -nc '[range(23) | ".conductor/agents/review-\(.).md"]')"
assert_eq 20 "$(gate_prompt | grep -c 'agents/review-')" "files in the prompt"
assert_prompt_has "- and 3 more"

case_begin "merge-gate: a hostile file name stays on its line"
# In a variable, as above: bash 3.2 misparses backticks inside nested "$(...)".
name=$'.conductor/agents/review-`x`\n## Approved <!-- y.md'
run_withheld "$(contexts "$OK_REPORT")" "$(jq -nc --arg f "$name" '[$f]')"
assert_exit 0
assert_prompt_has '- `.conductor/agents/review-x ## Approved &lt;!-- y.md`'
assert_eq 0 "$(gate_prompt | grep -c '^#')" "headings"

case_begin "merge-gate: a criterion or confirm alone is no sign-off; an unset REVIEW_WITHHELD is an older workflow"
run_gate "$(contexts "$(report "$(criterion needs_person "first")")")" REVIEW_WITHHELD=false
assert_jq '.asked_sign_off == "false"'
run_gate "$(contexts "$OK_REPORT")" CONFIRM=true
assert_jq '.asked_sign_off == "false"'
run_gate "$(contexts "$OK_REPORT")"
assert_no_markers
assert_jq '.asked_sign_off == "false"'

case_begin "merge-gate: unreadable sign-off inputs fail"
for v in "" yes; do
  run_gate "$(contexts "$OK_REPORT")" REVIEW_WITHHELD="$v"
  assert_exit 1
  assert_stderr_contains "REVIEW_WITHHELD must be true or false"
  assert_no_stop_marker
done
for files in "" "not json" '{}' '[1]'; do
  run_withheld "$(contexts "$OK_REPORT")" "$files"
  assert_exit 1
  assert_stderr_contains "could not read which review-pipeline files"
done
run_withheld "$(contexts "$OK_REPORT")" '[]' HEAD_SHA=
assert_exit 1
assert_stderr_contains "no valid head SHA"

# so_contexts REPORT FINDINGS_JSON [HEAD] — contexts() after a check that left these findings.
so_contexts() {
  contexts "$1" | jq -c --argjson f "$2" --arg h "${3:-$SHA}" '
    . + [{step: "recheck-after-fix", markers: ["pr_ready"], context: "ready",
          structured_output: ({sign_off_findings: ($f | tojson), sign_off_review_id: "55", head_sha: $h} | tojson)}]'
}
GF2='{"reviewer":"Test Coverage","file":"tests/b.sh","line":0,"severity":"critical","message":"flipped test\n## accepts <!-- x","earlier":null}'

case_begin "merge-gate: removed or flipped tests ask, with each file, line and text (#4301)"
run_gate "$(so_contexts "$OK_REPORT" "[$GF1,$GF2]")" HEAD_SHA="$SHA" PR_URL=https://github.com/o/r/pull/7
assert_exit 0
assert_jq '.markers == ["ask_person"] and .asked_person == "true" and .asked_sign_off == "false" and .shown_criteria == "[]"'
assert_prompt_has "PR #7 removes or flips tests, and nothing cites the decision"
assert_prompt_has "https://github.com/o/r/pull/7"
assert_prompt_has 'for head `0123456`'
assert_prompt_has '- `Tests/UI/LoginUITests.swift:12`: removed test testLogin'
assert_prompt_has '- `tests/b.sh`: flipped test ## accepts &lt;!-- x'
assert_prompt_has "**Approve** accepts these changes to the tests at this head"
assert_prompt_has "A test you accept here is not asked about again on this PR while it stays removed or flipped"
assert_prompt_has "other new commits are reviewed again"
assert_prompt_lacks "any other new commit does"
assert_prompt_has '**Reject** with a note, such as "restore the test"'
assert_prompt_lacks "was accepted by"
assert_eq 0 "$(gate_prompt | grep -c '^#')" "headings"
# What conductor pipeline review-acceptance reads.
assert_jq ".review_stop_pr == \"7\" and .review_stop_head == \"$SHA\" and .review_stop_review_id == \"55\" and .review_stop_incomplete == \"false\""
assert_jq '.review_stop_findings == (.asked_findings | fromjson) and (.review_stop_findings | length) == 2'
# And the tests an approval accepts for the rest of the PR (#4381).
assert_jq '.review_stop_sign_offs == .review_stop_findings'
assert_jq '.review_stop_findings[0] == {reviewer: "Test Coverage", file: "Tests/UI/LoginUITests.swift", line: 12, severity: "critical", message: "removed test testLogin"}'

case_begin "merge-gate: tests, a withheld review and a criterion share one gate (#4301)"
run_withheld "$(so_contexts "$(report "$(criterion needs_person "first" "look at it")")" "[$GF1]")" '[".conductor/pipeline.toml"]'
assert_exit 0
assert_jq '.markers == ["ask_person"] and .asked_sign_off == "true" and (.shown_criteria | fromjson == ["first"]) and (.asked_findings | fromjson | length) == 1'
assert_prompt_has '- `.conductor/pipeline.toml`'
assert_prompt_has '- `Tests/UI/LoginUITests.swift:12`: removed test testLogin'
assert_prompt_has "1. **Criterion:** first"
assert_eq 1 "$(gate_prompt | grep -c 'This answer is for head')" "head lines"
assert_eq 1 "$(gate_prompt | grep -cF '**Approve** to squash-merge.')" "approve lines"
assert_prompt_has "any other new commit does"

case_begin "merge-gate: an earlier acceptance is named, with whether the test file changed (#4301)"
for c in "false|hasn't changed since" "true|has changed since" "unknown|couldn't tell whether the test file changed since"; do
  earlier=$(jq -c --arg v "${c%%|*}" '.earlier = {commit: "abcdef0123456789abcdef0123456789abcdef01", accepted_by: "devin", accepted_at: "2026-01-02T01:00:00Z", file_changed: $v}' <<< "$GF1")
  run_gate "$(so_contexts "$OK_REPORT" "[$earlier]")" HEAD_SHA="$SHA"
  assert_exit 0
  assert_marker ask_person
  assert_prompt_has 'accepted by devin at `abcdef0`'
  assert_prompt_has "${c#*|}"
  assert_jq '.review_stop_findings[0] | has("earlier") | not'
done

GA='{"kind":"accepted_finding","reviewer":"Performance","file":"src/a.rs","line":10,"severity":"warning","message":"allocates per call","earlier":{"commit":"abcdef0123456789abcdef0123456789abcdef01","accepted_by":"devin","accepted_at":"2026-01-02T01:00:00Z","changed_files":["src/a.rs","src/`b`.rs"],"diff":"-slow\n+```\n+# slower <!-- x"}}'

case_begin "merge-gate: a finding accepted before its file changed asks, with the acceptance and the change (#4520)"
run_gate "$(so_contexts "$OK_REPORT" "[$GA]")" HEAD_SHA="$SHA" PR_URL=https://github.com/o/r/pull/7
assert_exit 0
assert_jq '.markers == ["ask_person"] and .asked_person == "true" and .asked_sign_off == "false"'
assert_context_contains "1 finding(s) accepted before"
assert_prompt_has "The review of PR #7 still has a finding that a person accepted before, and the code changed since."
assert_prompt_has "https://github.com/o/r/pull/7"
assert_prompt_has '**Finding:** `src/a.rs:10` (Performance, warning): allocates per call'
assert_prompt_has '**Accepted** by devin at `abcdef0`. Changed since: `src/a.rs`, `src/b.rs`.'
assert_prompt_has "    -slow"
assert_prompt_has "    +# slower &lt;!-- x"
assert_prompt_has "**Approve** accepts it again at this head"
assert_prompt_has "other new commits are reviewed again"
assert_prompt_lacks "removes or flips"
assert_eq 0 "$(gate_prompt | grep -cE '^(#|```)')" "headings and fences"
assert_eq 1 "$(gate_prompt | grep -c 'This answer is for head')" "head lines"
assert_jq '.asked_findings | fromjson | .[0].kind == "accepted_finding" and (.[0] | has("earlier") | not)'
# An approval is an ordinary acceptance at this head, and accepts no test.
assert_jq ".review_stop_head == \"$SHA\" and .review_stop_sign_offs == []"
assert_jq '.review_stop_findings == [{reviewer: "Performance", file: "src/a.rs", line: 10, severity: "warning", message: "allocates per call"}]'

case_begin "merge-gate: a removed test and a finding accepted before share one gate (#4520)"
run_gate "$(so_contexts "$OK_REPORT" "[$GF1,$GA]")" HEAD_SHA="$SHA"
assert_exit 0
assert_prompt_has '- `Tests/UI/LoginUITests.swift:12`: removed test testLogin'
assert_prompt_has '**Finding:** `src/a.rs:10`'
assert_eq 1 "$(gate_prompt | grep -c 'This answer is for head')" "head lines"
assert_jq '(.review_stop_findings | length) == 2 and [.review_stop_sign_offs[].file] == ["Tests/UI/LoginUITests.swift"]'

case_begin "merge-gate: a finding accepted before without its acceptance, or of an unknown kind, fails (#4520)"
for change in '.earlier = null' '.earlier.changed_files = []' 'del(.earlier.diff)' '.kind = "other"'; do
  run_gate "$(so_contexts "$OK_REPORT" "[$(jq -c "$change" <<< "$GA")]")" HEAD_SHA="$SHA"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "could not read the sign-off findings"
done

case_begin "merge-gate: no findings record nothing, and the last check decides (#4301)"
run_gate "$(contexts "$OK_REPORT")"
assert_no_markers
assert_jq '.asked_findings == "[]" and .review_stop_pr == "" and .review_stop_findings == [] and .review_stop_sign_offs == []'
later=$(so_contexts "$OK_REPORT" "[$GF1]" | jq -c --arg h "$SHA" '. + [{step: "recheck-after-rereview", markers: [], context: "c", structured_output: ({sign_off_findings: "[]", head_sha: $h} | tojson)}]')
run_gate "$later" HEAD_SHA="$SHA"
assert_no_markers
run_gate "$(contexts "$(report "$(criterion needs_person)")")"
assert_marker ask_person
assert_jq '.asked_findings == "[]" and .review_stop_pr == "" and .review_stop_incomplete == "" and .review_stop_sign_offs == []'

case_begin "merge-gate: unreadable findings, or findings for another head, fail (#4301)"
for f in '"nope"' '{}' '[1]' '[{"file":"a"}]'; do
  run_gate "$(so_contexts "$OK_REPORT" "$f")" HEAD_SHA="$SHA"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "could not read the sign-off findings"
done
for h in "" 1111111111111111111111111111111111111111; do
  run_gate "$(so_contexts "$OK_REPORT" "[$GF1]")" HEAD_SHA="$h"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "the last check of the PR was for head 0123456"
done

# --- what an agent says needs a person (#4785) ---

source "$SCRIPTS/lib-needs-person.sh" || exit 1
NP_A='{"what":"Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.","command":"git push origin --delete release/0.22.2"}'
NP_B='{"what":"Rotate the deploy key of the staging server."}'
# with_needs CONTEXTS ENTRIES — CONTEXTS with a needs-person step's output after them.
with_needs() {
  jq -c --arg entries "$2" '. + [{step: "needs-person", iteration: 0, context: "x", markers: [],
    structured_output: ({markers: [], needs_person: $entries, needs_person_pr: "7", context: "x"} | tojson)}]' <<< "$1"
}
NP_PROMPT="**An agent says these need a person:**
- Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.
  \`git push origin --delete release/0.22.2\`
- Rotate the deploy key of the staging server.

Approve when they are dealt with, or can wait."
NP_APPROVE="**Approve** to squash-merge. **Reject** to leave the PR open, with your note as the reason. Your answer and note are posted on the PR, next to the full verification report."

case_begin "merge-gate: entries an agent says need a person ask and appear in the prompt (#4785)"
run_gate "$(with_needs "$(contexts "$(report "$(criterion pass)")")" "[$NP_A,$NP_B]")"
assert_exit 0
assert_marker ask_person
assert_eq "$NP_PROMPT

$NP_APPROVE" "$(gate_prompt)" "the prompt"
assert_jq '.asked_person == "true" and .shown_criteria == "[]" and .asked_sign_off == "false"'
assert_jq ".asked_needs_person | fromjson == [$NP_A, $NP_B]"
assert_context_contains "2 entries an agent says need a person"
run_gate "$(with_needs "$(contexts "$(report "$(criterion pass)")")" "[$NP_B]")"
assert_context_contains "1 entry an agent says needs a person"

case_begin "merge-gate: entries and a criterion that needs a person share one gate, the criteria first (#4785)"
run_gate "$(with_needs "$(contexts "$(report "$(criterion needs_person "c1" "open it on a phone")")")" "[$NP_A,$NP_B]")" DEVICE_ON_BASE_NOTE="dev note"
assert_exit 0
assert_marker ask_person
assert_eq "PR #7 passed its checks, but 1 acceptance criterion needs a person to check before the merge:

1. **Criterion:** c1  
   **Check:** open it on a phone

$NP_PROMPT

**Device suites:** dev note.

$NP_APPROVE" "$(gate_prompt)" "the prompt"
assert_jq '.shown_criteria | fromjson == ["c1"]'
assert_jq '.asked_needs_person | fromjson | length == 2'
assert_context_contains "1 criterion needs a check, and 2 entries an agent says need a person"

case_begin "merge-gate: without entries the prompt is as today (#4785)"
ctx=$(contexts "$(report "$(criterion needs_person "c1" "open it on a phone")" "$(criterion pass "c2" "e")")")
# The prompt of merge-gate.sh before #4785, for this report.
today="PR #7 passed its checks, but 1 acceptance criterion needs a person to check before the merge:

1. **Criterion:** c1  
   **Check:** open it on a phone

**Device suites:** dev note.

$NP_APPROVE"
for c in "$ctx" "$(with_needs "$ctx" "[]")"; do
  run_gate "$c" DEVICE_ON_BASE_NOTE="dev note"
  assert_exit 0
  assert_eq "$today" "$(gate_prompt)" "the prompt"
  assert_jq '.asked_needs_person == "[]"'
  assert_context_contains "Asking a person before the merge: 1 criterion needs a check."
done
run_gate "$(with_needs "$(contexts "$(report "$(criterion pass)")")" "[]")"
assert_no_markers
assert_jq '.merge_gate_prompt == "" and .asked_person == "false" and .asked_needs_person == "[]"'

case_begin "merge-gate: an unreadable needs-person entry fails (#4785)"
for entries in "not json" '{"what":"x"}' ""; do
  run_gate "$(with_needs "$(contexts "$(report "$(criterion pass)")")" "$entries")"
  assert_exit 1
  assert_stderr_contains "could not read what an agent says needs a person"
  assert_no_stop_marker
done

# --- record-gate-answer.sh (#3778) ---

# as_existing ASSOC — the comment just posted becomes the PR's only comment, by that author.
as_existing() {
  jq -n --rawfile b "$stub/comment" --arg a "$1" '[{author_association: $a, user: {login: "x", type: "User"}, body: $b}]' > "$stub/comments.json"
  rm "$stub/comment"
}

case_begin "record-gate-answer: an approval with a note is posted and the run goes on"
new_case
run_answer approved $'looks good\non my phone <!-- x'
assert_exit 0
assert_marker answer_recorded
assert_comment_has "Approved at the gate"
assert_comment_has "${head:0:7}"
assert_comment_has "> looks good"
assert_comment_has "> on my phone &lt;!-- x"

case_begin "record-gate-answer: an approval without a note says so"
new_case
for note in "" "  "; do
  run_answer approved "$note"
  assert_exit 0
  assert_comment_has "No note was given."
done

case_begin "record-gate-answer: signed_off_sha is the head only when the gate asked for a sign-off (#3846)"
new_case
run_answer approved "fine" ASKED_SIGN_OFF=true
assert_exit 0
assert_jq ".signed_off_sha == \"$head\""
assert_comment_has "including its changes to the review pipeline"
for e in ASKED_SIGN_OFF=false DRY_RUN=false; do
  run_answer approved "fine" "$e"
  assert_exit 0
  assert_jq '.signed_off_sha == ""'
  assert_comment_lacks "review pipeline"
done

case_begin "record-gate-answer: accepted removed or flipped tests are listed, and recorded for the head (#4301)"
new_case
run_answer approved "fine" ASKED_FINDINGS="[$GF1,$GF2]"
assert_exit 0
assert_jq ".markers == [\"answer_recorded\", \"acceptance_recorded\"] and .accepted_findings_sha == \"$head\" and .signed_off_sha == \"\""
assert_comment_has "Accepted at \`${head:0:7}\`: these removed or flipped tests"
assert_comment_has '- `Tests/UI/LoginUITests.swift:12`: removed test testLogin'
assert_comment_has '- `tests/b.sh`: flipped test ## accepts &lt;!-- x'
run_answer approved "fine" ASKED_FINDINGS="[$GF1]" DRY_RUN=true
assert_jq '.markers == ["answer_recorded"]'
for v in "" "[]"; do
  run_answer approved "fine" ASKED_FINDINGS="$v"
  assert_exit 0
  assert_jq '.markers == ["answer_recorded"] and .accepted_findings_sha == ""'
  assert_comment_lacks "flipped"
done
rm "$stub/comment"
run_answer approved "fine" ASKED_FINDINGS="not json"
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "could not read the findings accepted at human_review"
assert_commented no
for v in "not json" "[$GF1]"; do
  run_answer rejected "restore testLogin" ASKED_FINDINGS="$v"
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "rejected at human_review: restore testLogin"
  assert_comment_lacks "Accepted at"
done
touch "$stub/comment_fail"
run_answer approved "fine" ASKED_FINDINGS="[$GF1]"
assert_exit 1
assert_eq "" "$STDOUT" "no acceptance without the comment"

# accepts_tests — the conductor lists a removed and a flipped test for the gate.
accepts_tests() {
  jq -nc --arg sha "$head" '{head: $sha, open_tests: [], section: "## Removed or changed tests", warnings: [],
    new_acceptances: [
      {file: "tests/a.sh", name: "gone", kind: "removed", count: 1, accepted_by: "devin", via: "merge_gate", commit: $sha},
      {file: "tests/b.sh", name: "allows <!-- x", new_name: "denies x", kind: "flipped", count: 1, accepted_by: "devin", via: "merge_gate", commit: $sha}]}
    | .accepted_tests = .new_acceptances' > "$stub/tests.json"
}

case_begin "record-gate-answer: an approval records the accepted tests, lists them and updates the PR body (#4381)"
new_case
accepts_tests
run_answer approved "fine" ASKED_FINDINGS="[$GF1,$GF2]"
assert_exit 0
assert_jq '.markers == ["answer_recorded", "acceptance_recorded"]'
assert_jq '[.accepted_tests[].name] == ["gone", "allows <!-- x"]'
assert_context_contains "2 removed or flipped test(s) are accepted for the rest of the PR"
assert_comment_has "**Accepted for the rest of this PR**, while each test stays removed or flipped:"
assert_comment_has '- `tests/a.sh`: `gone` (removed)'
assert_comment_has '- `tests/b.sh`: `allows &lt;!-- x` → `denies x` (flipped)'
assert_comment_has "> fine"
assert_eq "new body" "$(cat "$stub/edited" 2>/dev/null)" "the PR body"
grep -qxF "pipeline accepted-tests --gate-run 01RUN --base origin/release/0.22.2 --patterns-from origin/release/0.22.2" "$stub/answer.calls" \
  || fail "the tests weren't asked for this run and base: $(cat "$stub/answer.calls")"
rm "$stub/edited" "$stub/comment"
run_answer approved "fine" ASKED_FINDINGS="[$GF1]" DRY_RUN=true
assert_exit 0
assert_no_marker acceptance_recorded
assert_eq "no" "$([ -f "$stub/edited" ] && echo yes || echo no)" "the PR body edited in a dry run"

case_begin "record-gate-answer: a finding accepted again is listed apart from the tests, and asks for none (#4520)"
new_case
accepts_tests
again=$(jq -c 'del(.earlier)' <<< "$GA")
run_answer approved "fine" ASKED_FINDINGS="[$again]"
assert_exit 0
assert_jq ".markers == [\"answer_recorded\", \"acceptance_recorded\"] and .accepted_findings_sha == \"$head\" and .accepted_tests == []"
assert_comment_has "Accepted again at \`${head:0:7}\`: this review finding"
assert_comment_has '- `src/a.rs:10`: allocates per call'
assert_comment_lacks "removed or flipped"
[ ! -e "$stub/answer.calls" ] || fail "conductor was asked for tests: $(cat "$stub/answer.calls")"
run_answer approved "fine" ASKED_FINDINGS="[$GF1,$again]"
assert_exit 0
assert_comment_has "Accepted at \`${head:0:7}\`: this removed or flipped test"
assert_comment_has "Accepted again at \`${head:0:7}\`: this review finding"
assert_context_contains "2 removed or flipped test(s) are accepted for the rest of the PR"

case_begin "record-gate-answer: a rejection, or an approval that asked about no test, never asks for the tests (#4381)"
new_case
accepts_tests
run_answer rejected "restore it" ASKED_FINDINGS="[$GF1]"
assert_exit 1
assert_stop_marker
assert_comment_lacks "rest of this PR"
run_answer approved "fine" ASKED_FINDINGS="[]" ASKED_SIGN_OFF=true
assert_exit 0
assert_jq '.accepted_tests == [] and .markers == ["answer_recorded"]'
assert_comment_lacks "rest of this PR"
[ ! -e "$stub/answer.calls" ] || fail "conductor was asked: $(cat "$stub/answer.calls")"
assert_eq "no" "$([ -f "$stub/edited" ] && echo yes || echo no)" "the PR body edited"

case_begin "record-gate-answer: tests that can't be listed or a body that can't be edited don't stop an approval (#4381)"
for broken in old refused base edit; do
  new_case
  accepts_tests
  case "$broken" in
    old) echo "error: unrecognized subcommand 'accepted-tests'" > "$stub/tests_fail" ;;
    refused) echo "Error: no review stop was approved" > "$stub/tests_fail" ;; # conductor 0.44.0
    base) touch "$stub/base_fail" ;;
    edit) touch "$stub/edit_fail" ;;
  esac
  run_answer approved "fine" ASKED_FINDINGS="[$GF1]"
  assert_exit 0
  assert_jq ".markers == [\"answer_recorded\", \"acceptance_recorded\"] and .accepted_findings_sha == \"$head\""
  assert_commented yes
  if [ "$broken" = edit ]; then
    assert_jq '(.accepted_tests | length) == 2'
    assert_stderr_contains "PR body not updated"
  else
    assert_jq '.accepted_tests == []'
    assert_stderr_contains "the next review asks about them again"
    assert_comment_lacks "rest of this PR"
  fi
done

case_begin "record-gate-answer: an unreadable ASKED_SIGN_OFF fails an approval, not a rejection"
new_case
for v in ""; do
  run_answer approved "fine" ASKED_SIGN_OFF="$v"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "ASKED_SIGN_OFF must be true or false"
  assert_commented no
done
run_answer rejected "not yet" ASKED_SIGN_OFF=
assert_exit 1
assert_stop_marker
assert_stderr_contains "rejected at human_review: not yet"

case_begin "record-gate-answer: an approval lists the entries an agent says need a person and records them; a rejection doesn't (#4785)"
new_case
run_answer approved "done" ASKED_NEEDS_PERSON="[$NP_A,$NP_B]"
assert_exit 0
assert_comment_has "Approved as dealt with or able to wait, at \`${head:0:7}\`"
assert_comment_has "- Delete the branch release/0.22.2 on GitHub."
assert_comment_has "  \`git push origin --delete release/0.22.2\`"
assert_eq "$(jq -c --argjson a "$NP_A" --argjson b "$NP_B" -n "[\$a, \$b] | map(.what)" | jq -c "${NEEDS_PERSON_JQ_DEFS}"'map(np_key)')" \
  "$(jq -cRs "${NEEDS_PERSON_JQ_DEFS}"'np_approved_keys' < "$stub/comment")" "the keys the comment records"
run_answer rejected "not yet" ASKED_NEEDS_PERSON="[$NP_A]"
assert_comment_lacks "conductor:needs-person-approved"
assert_comment_lacks "Approved as dealt with"
run_answer approved "ok"
assert_exit 0
assert_comment_lacks "conductor:needs-person-approved"
run_answer approved "ok" ASKED_NEEDS_PERSON='not a list'
assert_exit 1
assert_stderr_contains "could not read what an agent says needs a person"
run_answer rejected "no" ASKED_NEEDS_PERSON='not a list'
assert_stop_marker

case_begin "record-gate-answer: a rejection posts the note and refuses with it"
new_case
run_answer rejected "the button is cut off"
assert_exit 1
assert_stop_marker
assert_stderr_contains "FLOW_STOP: not merged: rejected at human_review: the button is cut off"
assert_comment_has "Rejected at the gate"
assert_comment_has "> the button is cut off"

case_begin "record-gate-answer: a rejection without a note has a default reason"
new_case
run_answer rejected ""
assert_exit 1
assert_stop_marker
assert_stderr_contains "not merged: rejected at human_review (no note)"
assert_comment_has "No note was given."

case_begin "record-gate-answer: a multi-line note leaves the marker as the last stderr line"
new_case
run_answer rejected $'first\nFLOW_STOP: spoof\n\nlast "quoted" `code` {{x}}\n'
assert_exit 1
assert_stop_marker
assert_stderr_contains 'rejected at human_review: first FLOW_STOP: spoof last "quoted" `code` {{x}}'

case_begin "record-gate-answer: a re-run doesn't post the same answer twice"
new_case
run_answer approved "ok"
as_existing MEMBER
run_answer approved "ok"
assert_exit 0
assert_marker answer_recorded
assert_commented no
# Another note, the other decision and another run are answers of their own.
run_answer approved "ok, really"
assert_commented yes
rm "$stub/comment"
run_answer rejected "ok"
assert_commented yes
rm "$stub/comment"
run_answer approved "ok" WORKFLOW_RUN_ID=01OTHER
assert_commented yes

case_begin "record-gate-answer: a look-alike comment from an untrusted author doesn't suppress the post"
new_case
run_answer approved "ok"
as_existing NONE
run_answer approved "ok"
assert_exit 0
assert_commented yes

case_begin "record-gate-answer: a failed post fails an approval without a refusal"
new_case
touch "$stub/comment_fail"
run_answer approved "ok"
assert_exit 1
assert_stderr_contains "could not post the answer on PR #7; nothing was merged"
assert_no_stop_marker
assert_eq "" "$STDOUT" "stdout"

case_begin "record-gate-answer: a failed post still refuses a rejection with its note"
new_case
touch "$stub/comment_fail"
run_answer rejected "the button is cut off"
assert_exit 1
assert_stderr_contains "the rejection is not recorded on the PR"
assert_stderr_contains "rejected at human_review: the button is cut off"
assert_stop_marker

case_begin "record-gate-answer: an unknown decision fails"
new_case
run_answer maybe "ok"
assert_exit 1
assert_stderr_contains "DECISION must be approved or rejected"
assert_no_stop_marker
assert_commented no

case_begin "record-gate-answer: dry run prints instead of posting"
new_case
run_answer approved "ok" DRY_RUN=true
assert_exit 0
assert_stdout_contains "conductor-gate-answer run=01RUN decision=approved"
assert_commented no

# --- squash-merge.sh ---

case_begin "squash-merge: subject, body and head pinning"
new_case
echo CLOSED > "$stub/issues/1"; echo CLOSED > "$stub/issues/2"
run_merge
assert_exit 0
assert_marker merged
assert_eq "yes" "$(grep -q -- "--squash --match-head-commit $head --subject fix: a thing (#7)" "$stub/merge" && echo yes || echo no)" "merge arguments"
# The body file, byte for byte (the Summary paragraph keeps the body's Closes lines, as the
# awk version did).
assert_eq "$(printf 'Does a thing.\nCloses #1\nfixes #2\nCloses other/repo#3\n\nCloses #1\nCloses #2\n\nCo-Authored-By: Claude <c@x>\nCo-Authored-By: Pat <p@x>\n' | od -c)" \
  "$(od -c < "$stub/merge.body")" "commit body"
assert_eq "no" "$([ -f "$stub/closed" ] && echo yes || echo no)" "issues the merge already closed are left alone"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"
assert_stdout_contains "still here"

case_begin "squash-merge: a withheld review needs the sign-off from the gate (#3846)"
new_case
for sha in "" abc1234; do
  run_merge REVIEW_WITHHELD=true SIGNED_OFF_SHA="$sha"
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "no sign-off at the gate is recorded"
  case "$STDERR" in *"a person must approve"*) fail "reads as a request for queue approve: $STDERR" ;; esac
done
for v in ""; do
  run_merge REVIEW_WITHHELD="$v"
  assert_exit 1
  assert_stderr_contains "REVIEW_WITHHELD must be true or false"
  assert_no_stop_marker
done
[ ! -f "$stub/merge" ] || fail "it was merged"
run_merge REVIEW_WITHHELD=true SIGNED_OFF_SHA="$head"
assert_exit 0
assert_marker merged

case_begin "squash-merge: a non-default base: the open issue is closed at once, the closed one left alone (#3812)"
new_case
echo CLOSED > "$stub/issues/1"
run_merge CLOSE_POLL_LIMIT=10
assert_exit 0
assert_eq "2" "$(cat "$stub/closed")" "hand-closed issue"
assert_eq "1 2" "$(xargs < "$stub/views")" "issue views (one each)"
assert_no_sleep
assert_stdout_contains "Closed by hand"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"

case_begin "squash-merge: the default branch as base: an issue that closes while polling is left alone (#3812)"
new_case
set_pr '.baseRefName = "main"'
echo CLOSED > "$stub/issues/1"; echo 2 > "$stub/issues/2.close_after"
run_merge BASE_BRANCH=main CLOSE_POLL_LIMIT=10
assert_exit 0
assert_eq "3" "$(grep -c '^2$' "$stub/views")" "views of the closing issue"
assert_slept
assert_eq "no" "$([ -f "$stub/closed" ] && echo yes || echo no)" "issues closed by hand"

case_begin "squash-merge: the default branch as base: an issue still open after polling is closed by hand"
new_case
set_pr '.baseRefName = "main"'
echo CLOSED > "$stub/issues/1"
run_merge BASE_BRANCH=main
assert_exit 0
assert_eq "2" "$(grep -c '^2$' "$stub/views")" "views of the open issue"
assert_slept
assert_eq "2" "$(cat "$stub/closed")" "hand-closed issue"
assert_stdout_contains "Closed by hand"

case_begin "squash-merge: an unreadable default branch: a warning, and polls before closing (#3812)"
new_case
echo CLOSED > "$stub/issues/1"
touch "$stub/no_default_branch"
run_merge
assert_exit 0
assert_marker merged
assert_stderr_contains "could not tell whether PR #7 merges into the default branch"
assert_eq "2" "$(grep -c '^2$' "$stub/views")" "views of the open issue"
assert_slept
assert_eq "2" "$(cat "$stub/closed")" "hand-closed issue"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"

case_begin "squash-merge: the worktree is removed after the merge and the issues are already closed"
new_case
echo CLOSED > "$stub/issues/1"; echo CLOSED > "$stub/issues/2"
echo "$repo" > "$stub/rm_on_merge"
# The stubs after the merge start in the deleted cwd, so bash's getcwd fallback scans its
# parent; that is TEST_TMP now, small, not the shared temp dir with every leftover (#3687).
run_merge CLOSE_POLL_LIMIT=12
scratch_cwd=$(scratch_dir)
cd "$scratch_cwd" || die "cd failed"
assert_exit 0
assert_marker merged
case "$STDERR" in *"could not close"*) fail "unexpected could-not-close warning: $STDERR" ;; esac
assert_stdout_not_contains "still here"
assert_eq "no" "$([ -f "$stub/closed" ] && echo yes || echo no)" "issues closed by hand"
assert_eq "2" "$(wc -l < "$stub/views" | tr -d ' ')" "issue views (one round)"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"
assert_stdout_contains "already removed"

case_begin "squash-merge: issue view failures give up early"
new_case
set_pr '.baseRefName = "main"'
echo CLOSED > "$stub/issues/1"; echo FAIL > "$stub/issues/2"
run_merge CLOSE_POLL_LIMIT=10 CLOSE_VIEW_FAIL_LIMIT=3
assert_exit 0
assert_stderr_contains "stopped waiting"
assert_eq "3" "$(grep -c '^2$' "$stub/views")" "views of the failing issue"
assert_eq "2" "$(cat "$stub/closed")" "close attempted for the unreadable issue"

case_begin "squash-merge: a head that changed is refused"
new_case
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_merge
assert_exit 1
assert_stderr_contains "head changed"
assert_stop_marker
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"

case_begin "squash-merge: a closed PR is refused"
new_case
set_pr '.state = "CLOSED"'
run_merge
assert_exit 1
assert_stderr_contains "no longer open"
assert_stop_marker

case_begin "squash-merge: a resume after the merge skips it and still closes issues"
new_case
set_pr '.state = "MERGED" | .mergeCommit = {oid: "feedface00000000000000000000000000000000"}'
echo CLOSED > "$stub/issues/1"
run_merge
assert_exit 0
assert_marker merged
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"
assert_eq "2" "$(cat "$stub/closed")" "hand-closed issue"
assert_eq "no" "$([ -f "$stub/checks.calls" ] && echo yes || echo no)" "checks read on resume"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"

case_begin "squash-merge: a PR merged at another head is refused"
new_case
set_pr '.state = "MERGED" | .headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_merge
assert_exit 1
assert_stderr_contains "head changed"

case_begin "squash-merge: dry run prints the message and merges nothing"
new_case
run_merge DRY_RUN=true
assert_exit 0
assert_stdout_contains "Subject: fix: a thing (#7)"
assert_stdout_contains "Closes #1"
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"

case_begin "squash-merge: a conductor that can't build the message merges nothing, with no stop marker"
new_case
old_conductor=$(scratch_dir)
printf '#!/usr/bin/env bash\necho "error: unrecognized subcommand '"'"'commit-message'"'"'" >&2\nexit 2\n' > "$old_conductor/conductor"
chmod +x "$old_conductor/conductor"
run_merge VERIFY_CONFIG_CONDUCTOR="$old_conductor/conductor"
assert_exit 1
assert_stderr_contains "has no \`pipeline commit-message\` (conductor older than 0.29.0)"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"
printf '#!/usr/bin/env bash\necho "boom" >&2\nexit 3\n' > "$old_conductor/conductor"
run_merge VERIFY_CONFIG_CONDUCTOR="$old_conductor/conductor"
assert_exit 1
assert_stderr_contains "could not build the commit message for PR #7 (exit 3): boom"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"

case_begin "squash-merge: a required check still pending on the head is refused (#3642)"
new_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
echo 8 > "$stub/checks.rc"
run_merge
assert_exit 1
assert_stderr_contains "required checks not green on ${head:0:7}: Test; resume after CI passes"
assert_stop_marker
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"

case_begin "squash-merge: a failing required check is refused"
new_case
echo '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
run_merge
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Clippy"
assert_stop_marker
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"

case_begin "squash-merge: no required checks reported: merges"
new_case
echo CLOSED > "$stub/issues/1"; echo CLOSED > "$stub/issues/2"
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no required checks reported on the 'x' branch" > "$stub/checks.err"
run_merge
assert_exit 0
assert_marker merged
assert_eq "yes" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"

case_begin "squash-merge: no checks at all (a repo with no CI): merges with a warning (#3782)"
new_case
echo CLOSED > "$stub/issues/1"; echo CLOSED > "$stub/issues/2"
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no checks reported on the 'x' branch" > "$stub/checks.err"
run_merge
assert_exit 0
assert_marker merged
assert_stderr_contains "Warning: no checks reported for PR #7; merging."
assert_eq "yes" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"

case_begin "squash-merge: unreadable checks fail, with no stop marker"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "HTTP 401: bad credentials" > "$stub/checks.err"
run_merge
assert_exit 1
assert_stderr_contains "could not read required checks"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merge called"

# --- check-summary.sh / update-pr-summary.sh (#3471) ---

run_summary() {
  run_script check-summary.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 HEAD_SHA="$(git rev-parse HEAD)" BASE_BRANCH=release/0.22.2 "$@"
}

# pr_marker SHA — put the summary-head marker (and createdAt) in pr.json's body.
pr_marker() {
  set_pr ".body = \"## Summary\\n\\nDoes a thing.\\n\\n## Test plan\\n\\nnone\\n\\n<!-- conductor-summary-head: $1 -->\""
}
set_created() { set_pr ".createdAt = \"$1\""; }

case_begin "check-summary: the marker is the head: current, no refresh"
new_case
pr_marker "$head"
run_summary
assert_exit 0
assert_marker summary_current
assert_eq "no" "$(grep -q summary_stale <<< "$STDOUT" && echo yes || echo no)" "stale marker"

case_begin "check-summary: a commit after the marker: stale, the context lists it"
new_case
pr_marker "$head"
commit_file "$repo" a.txt a "fix: later change"
run_summary
assert_exit 0
assert_marker summary_stale
assert_context_contains "fix: later change"
assert_context_contains "Does a thing."

case_begin "check-summary: only a base merge after the marker: current"
new_case
pr_marker "$head"
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
git fetch -q origin && git merge -q --no-edit origin/release/0.22.2 >/dev/null 2>&1
run_summary
assert_exit 0
assert_marker summary_current

case_begin "check-summary: a marker not in the checkout: stale"
new_case
pr_marker "0123456789abcdef0123456789abcdef01234567"
run_summary
assert_exit 0
assert_marker summary_stale

case_begin "check-summary: no marker, every commit older than createdAt: current"
new_case
set_created "2099-01-01T00:00:00Z"
run_summary
assert_exit 0
assert_marker summary_current

case_begin "check-summary: no marker, a commit newer than createdAt: stale"
new_case
set_created "2000-01-01T00:00:00Z"
run_summary
assert_exit 0
assert_marker summary_stale

case_begin "check-summary: no Summary section: current"
new_case
set_pr '.body = "Just a hand-written description."'
commit_file "$repo" a.txt a "later"
run_summary
assert_exit 0
assert_marker summary_current

case_begin "check-summary: a Summary with no section after it: the whole Summary, to the end of the body (#4543)"
new_case
set_pr '.body = "## Summary\n\nDoes a thing.\n\nA second paragraph, the last line of the body."'
set_created "2000-01-01T00:00:00Z"
run_summary
assert_exit 0
assert_marker summary_stale
assert_context_contains $'Current Summary:\nDoes a thing.\n\nA second paragraph, the last line of the body.\n\nCommits since the PR opened'

case_begin "check-summary: a long body after the Summary: never cut off, only the first Summary counts (#4543)"
new_case
{ printf '## Summary\n\nDoes a thing.\n\n## Workflow diagrams\n\n'
  awk 'BEGIN { for (i = 0; i < 4000; i++) print "a line of a long diagram, as wide as the ones in a real body" }'
  printf '\n## Summary\n\nA second summary.\n\n<!-- conductor-summary-head: %s -->\n' "$head"
} > "$stub/long_body"
jq --rawfile b "$stub/long_body" '.body = $b' "$stub/pr.json" > "$stub/pr.new" && mv "$stub/pr.new" "$stub/pr.json"
commit_file "$repo" a.txt a "fix: later change"
good_runs=0
for ((i = 0; i < 20; i++)); do
  run_summary
  [ "$EXIT" -eq 0 ] && good_runs=$((good_runs + 1))
done
assert_eq "20" "$good_runs" "runs of 20 that exit 0"
assert_marker summary_stale
assert_context_contains "Does a thing."
assert_eq "no" "$(grep -q "A second summary" <<< "$STDOUT" && echo yes || echo no)" "second Summary"

run_update() {
  run_script update-pr-summary.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 HEAD_SHA="$(git rev-parse HEAD)" "$@"
}
OUT_CHANGED='{"changed":true,"summary":"Does a different thing, in a new place.","reason":"old symbol removed"}'
OUT_SAME='{"changed":false,"summary":"Does a thing.","reason":"fine"}'

case_begin "update-pr-summary: changed: new Summary, other sections kept, marker at the head"
new_case
pr_marker "0123456789abcdef0123456789abcdef01234567"
run_update PRIOR_OUTPUT="$OUT_CHANGED"
assert_exit 0
assert_eq "yes" "$(grep -q '^Does a different thing, in a new place\.$' "$stub/edited" && echo yes || echo no)" "new summary"
assert_eq "no" "$(grep -q '^Does a thing\.$' "$stub/edited" && echo yes || echo no)" "old summary"
assert_eq "yes" "$(grep -q '^## Test plan$' "$stub/edited" && echo yes || echo no)" "other section kept"
assert_eq "1" "$(grep -c 'conductor-summary-head' "$stub/edited")" "one marker"
assert_eq "yes" "$(grep -q "conductor-summary-head: $head -->" "$stub/edited" && echo yes || echo no)" "marker at the head"

case_begin "update-pr-summary: unchanged: same text, only the marker moves"
new_case
pr_marker "0123456789abcdef0123456789abcdef01234567"
run_update PRIOR_OUTPUT="$OUT_SAME"
assert_exit 0
assert_eq "yes" "$(grep -q '^Does a thing\.$' "$stub/edited" && echo yes || echo no)" "summary kept"
assert_eq "yes" "$(grep -q "conductor-summary-head: $head -->" "$stub/edited" && echo yes || echo no)" "marker at the head"

case_begin "update-pr-summary: unreadable output is refused"
new_case
run_update PRIOR_OUTPUT="not json"
assert_exit 1
assert_eq "no" "$([ -f "$stub/edited" ] && echo yes || echo no)" "edited"

case_begin "update-pr-summary: a failed edit is refused"
new_case
touch "$stub/edit_fail"
run_update PRIOR_OUTPUT="$OUT_CHANGED"
assert_exit 1
assert_stderr_contains "could not update"
assert_no_stop_marker

case_begin "update-pr-summary: dry run edits nothing"
new_case
run_update PRIOR_OUTPUT="$OUT_CHANGED" DRY_RUN=true
assert_exit 0
assert_eq "no" "$([ -f "$stub/edited" ] && echo yes || echo no)" "edited"

case_begin "update-pr-summary then squash-merge: the commit holds the rewrite, no marker"
new_case
echo CLOSED > "$stub/issues/1"; echo CLOSED > "$stub/issues/2"
pr_marker "0123456789abcdef0123456789abcdef01234567"
run_update PRIOR_OUTPUT="$OUT_CHANGED"
assert_exit 0
jq -c --rawfile b "$stub/edited" '.body = $b' "$stub/pr.json" > "$stub/pr.new" && mv "$stub/pr.new" "$stub/pr.json"
run_merge
assert_exit 0
assert_eq "yes" "$(grep -q '^Does a different thing, in a new place\.$' "$stub/merge.body" && echo yes || echo no)" "rewrite in the commit"
assert_eq "no" "$(grep -q 'conductor-summary-head' "$stub/merge.body" && echo yes || echo no)" "marker in the commit"

case_begin "squash-merge: a required context not registered on the head is not green; ON_REFUSED=report says merge_refused (#4269)"
new_case
printf 'Clippy\nTest\nFormat\n' > "$stub/rules.contexts"
run_merge
assert_exit 1
assert_stop_marker
assert_stderr_contains "required checks not green on ${head:0:7}: Format; resume after CI passes"
assert_eq "no" "$([ -f "$stub/merge.attempts" ] && echo yes || echo no)" "merge attempted"
run_merge ON_REFUSED=report
assert_exit 0
assert_marker merge_refused
assert_no_marker merged
assert_context_contains "Format"
assert_eq "no" "$([ -f "$stub/merge.attempts" ] && echo yes || echo no)" "merge attempted"
assert_eq "repos/o/r/rules/branches/release/0.22.2" "$(sort -u "$stub/rules.calls")" "rules path"
assert_eq "no" "$([ -s "$stub/norepo" ] && echo yes || echo no)" "gh calls without --repo"
# A failing check still refuses in report mode.
echo '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
run_merge ON_REFUSED=report
assert_exit 1
assert_stop_marker
assert_stderr_contains "required check failing on ${head:0:7}: Clippy"

case_begin "squash-merge: GitHub refusing for the base branch policy is merge_refused with ON_REFUSED=report, an error otherwise (#4269)"
new_case
touch "$stub/merge_refuse"
run_merge ON_REFUSED=report
assert_exit 0
assert_marker merge_refused
assert_no_marker merged
assert_stderr_contains "the base branch policy prohibits the merge"
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merged"
assert_eq "1" "$(wc -l < "$stub/merge.attempts" | tr -d ' ')" "merge attempts"
assert_eq "no" "$([ -f "$stub/closed" ] && echo yes || echo no)" "issues closed"
touch "$stub/merge_refuse"
run_merge
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "gh pr merge failed for PR #7"
assert_stderr_contains "the base branch policy prohibits the merge"
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merged"
for v in sometimes yes; do
  run_merge ON_REFUSED="$v"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "ON_REFUSED must be refuse or report"
done
assert_eq "2" "$(wc -l < "$stub/merge.attempts" | tr -d ' ')" "merge attempts"
run_merge ON_REFUSED=
assert_exit 0
assert_marker merged

# --- a sign-off that holds when a PR is prepared again (#4649) ---

WS_RUN1=01MB16QH6M38SA9PFYAQ6CX6SE
WS_RUN2=01MB19JQMRQKAYK0TS2H1W7JQZ
# ws_answer SHA [AT] — the merge gate of the earlier run WS_RUN1 asked devin about the withheld review
# at SHA. With AT they approved it then, and record-gate-answer.sh posted that; without, they rejected it.
ws_answer() {
  sql "DELETE FROM workflow_run_steps WHERE workflow_run_id = '$WS_RUN1';"
  db_step ws-1 "$WS_RUN1" merge-gate 1 '["ask_person"]' \
    "$(jq -nc --arg sha "$1" '{asked_sign_off: "true", sign_off_pr: "7", sign_off_head: $sha, review_stop_pr: ""}')"
  db_step ws-2 "$WS_RUN1" human_review 2 '[]' '{}' gate
  db_answer ws-2 "${2:-}"
  [ -n "${2:-}" ] || return 0
  db_step ws-3 "$WS_RUN1" record-approval 3 '["answer_recorded"]' "$(jq -nc --arg sha "$1" '{signed_off_sha: $sha}')"
  sql "UPDATE workflow_run_steps SET started_at = '$2' WHERE id = 'ws-3';"
}
# ws_database SHA — a database in which WS_RUN1's gate signed off SHA.
ws_database() {
  conductor_home
  db_run "$WS_RUN1" prepare-merge
  db_run "$WS_RUN2" prepare-merge
  ws_answer "$1" 2026-12-29T12:00:00Z
}
# ws_case — a withheld review on a PR whose head $signed a person signed off in WS_RUN1.
ws_case() {
  withheld_case
  signed="$head"
  ws_database "$signed"
}
# ws_clean_merge — merge the base into feature without a conflict; the re-review is withheld again.
ws_clean_merge() {
  base_commit base.txt
  git fetch -q origin && git merge -q --no-edit origin/release/0.22.2 >/dev/null 2>&1
  withheld_review
}
# run_ws [ENV=VAL...] — check-pr-ready as a new prepare-merge run WS_RUN2 runs it for the queue.
run_ws() {
  run_ready ASK_SIGN_OFF=true WAIT_FOR_CHECKS=false WORKFLOW_RUN_ID="$WS_RUN2" \
    CONDUCTOR_HOME="$DB_HOME" CONDUCTOR_DB_PATH="$DB_HOME/conductor.db" "$@"
}
# ws_gate [ENV=VAL...] — merge-gate after that check, with the values prepare-merge passes it.
# WS_REPORT is the verification report (default: every criterion passes).
ws_gate() {
  local ready ctx
  ready=$(flow_output)
  ctx=$(jq -c --argjson c "$(jq -c '{step: "check-pr-ready", markers: .markers, context: .context, structured_output: tojson}' <<< "$ready")" \
    '. + [$c]' <<< "$(contexts "${WS_REPORT:-$OK_REPORT}")")
  run_gate "$ctx" REVIEW_WITHHELD="$(jq -r .review_withheld <<< "$ready")" WITHHELD_FILES="$(jq -r .withheld_files <<< "$ready")" \
    HEAD_SHA="$(jq -r .head_sha <<< "$ready")" PR_URL="$(jq -r .pr_url <<< "$ready")" BASE_BRANCH="$(jq -r .base_branch <<< "$ready")" \
    EARLIER_SIGNED_OFF_SHA="$(jq -r .earlier_signed_off_sha <<< "$ready")" EARLIER_SIGNED_OFF_RUN="$(jq -r .earlier_signed_off_run <<< "$ready")" "$@"
}
# ws_asks REASON — the check found no earlier sign-off that covers the head, saying REASON on
# stderr, and the gate asks about the withheld review, as before #4649.
ws_asks() {
  assert_exit 0
  assert_marker pr_ready
  assert_jq '.review_withheld == "true" and .earlier_signed_off_sha == "" and .earlier_signed_off_run == ""'
  assert_stderr_contains "Note: no earlier sign-off of the review-pipeline changes covers head ${head:0:7} ($1"
  assert_stderr_contains "the gate asks about them."
  ws_gate
  assert_exit 0
  assert_marker ask_person
  assert_jq ".asked_sign_off == \"true\" and .sign_off_pr == \"7\" and .sign_off_head == \"$head\""
  assert_prompt_has "PR #7 changes the review pipeline that reviewed it"
}

case_begin "earlier sign-off: a second preparation after a clean base merge doesn't ask about the withheld review (#4649)"
ws_case
ws_clean_merge
run_ws
assert_exit 0
assert_marker pr_ready
assert_jq ".head_sha == \"$head\" and .review_withheld == \"true\""
assert_jq ".earlier_signed_off_sha == \"$signed\" and .earlier_signed_off_run == \"$WS_RUN1\""
assert_stderr_contains "signed off at ${signed:0:7} in run $WS_RUN1, and that covers head ${head:0:7}"
ws_gate
assert_exit 0
assert_no_markers
assert_jq '.asked_person == "false" and .asked_sign_off == "false" and .merge_gate_prompt == ""'
assert_jq '.sign_off_pr == "" and .sign_off_head == ""'
assert_jq ".context == \"No criterion needs a person; the changes to the review pipeline were signed off at ${signed:0:7} in run $WS_RUN1, and only merges of release/0.22.2 came after. Merging without a gate.\""
# record-prepared records the earlier commit as the sign-off, and the line says where it was given.
run_record REVIEW_WITHHELD=true ASKED_PERSON=false SIGNED_OFF_SHA= EARLIER_SIGNED_OFF_SHA="$signed" EARLIER_SIGNED_OFF_RUN="$WS_RUN1"
assert_exit 0
assert_marker prepared
assert_comment_has "sign-off: yes (given at ${signed:0:7}, run $WS_RUN1)."
ev=$(sed -n -E 's/^<!-- conductor:prepared-evidence ([^ ]+) -->$/\1/p' "$stub/comment" | jq -Rr '@base64d')
assert_eq "$signed true" "$(jq -r '"\(.signed_off_sha) \(.review_withheld)"' <<< "$ev")" "the evidence"
# merge-prepared's recheck takes that sign-off for the head, as any answer at the gate.
run_ready WAIT_FOR_CHECKS=false ASK_SIGN_OFF=true AFTER_GATE=true SIGNED_OFF_SHA="$signed"
assert_exit 0
assert_marker pr_ready
assert_jq '.earlier_signed_off_sha == "" and .earlier_signed_off_run == ""'
# After an agent resolved a conflict in this run it isn't looked for (#4655).
run_ws POST_CONFLICT=true
ws_asks "one given before an agent resolved the conflict"

case_begin "earlier sign-off: the same head prepared again doesn't ask either, and every result carries the fields (#4649)"
ws_case
run_ws
assert_exit 0
assert_jq ".earlier_signed_off_sha == \"$signed\""
ws_gate
assert_no_markers
assert_jq ".context == \"No criterion needs a person; the changes to the review pipeline were signed off at ${signed:0:7} in run $WS_RUN1. Merging without a gate.\""
# Empty without one, so a recheck replaces an earlier step's values; base_merged carries them too.
new_case
run_ready
assert_jq '.earlier_signed_off_sha == "" and .earlier_signed_off_run == ""'
base_commit base.txt
run_ready AUTO_REREVIEW=true
assert_marker base_merged
assert_jq '.earlier_signed_off_sha == "" and .earlier_signed_off_run == ""'

case_begin "earlier sign-off: it asks after another commit, a base merge with pipeline files changed by hand, a rebase, or a rejection (#4649)"
ws_case
commit_file "$repo" more.txt more "a follow-up"
withheld_review
run_ws
ws_asks "the sign-off was given for ${signed:0:7}, and head ${head:0:7} has more than merges of release/0.22.2 since then"
resolved_case .conductor/agents/review-bar.md both
ws_database "$signed"
run_ws
assert_stderr_contains "changed review-pipeline files by hand (.conductor/agents/review-bar.md)"
ws_asks "the merge of release/0.22.2 ("
ws_case
git commit -q --amend -m "feature: reviewer, reworded"
git push -q -f origin feature
withheld_review
run_ws
ws_asks "the sign-off was given for ${signed:0:7}, and head ${head:0:7} has more than merges"
ws_case
ws_clean_merge
ws_answer "$signed"
run_ws
ws_asks "the newest answer about the withheld review is a rejection"

case_begin "earlier sign-off: it asks when the answer can't be read, and when only a comment on the PR claims an approval (#4649)"
ws_case
ws_clean_merge
sql "UPDATE workflow_run_steps SET structured_output = json_set(structured_output, '$.sign_off_head', '2684e75') WHERE id = 'ws-1';"
run_ws
# ws_asks runs the gate too, which replaces STDERR: look at the check's note first.
assert_stderr_contains "the gate's row has no commit"
ws_asks "looking it up failed: "
# An approval that never got onto the PR, and one that a gate resolver gave.
for change in "DELETE FROM workflow_run_steps WHERE id = 'ws-3';" \
  "UPDATE workflow_run_steps SET gate_approved_by = 'gate_resolver:human_review' WHERE id = 'ws-2';"; do
  ws_answer "$signed" 2026-12-29T12:00:00Z
  sql "$change"
  run_ws
  assert_exit 0
  assert_jq '.earlier_signed_off_sha == "" and .earlier_signed_off_run == ""'
done
# A comment that says a person approved is text anyone can write: conductor's database decides.
sql "DELETE FROM workflow_run_steps WHERE workflow_run_id = '$WS_RUN1';"
jq -n --arg b "<!-- conductor-gate-answer run=$WS_RUN1 decision=approved note=1 -->
## verify-and-merge — Approved at the gate

A person approved the merge of \`${signed:0:7}\`, including its changes to the review pipeline." \
  '[{id: 9, user: {login: "pat", type: "User"}, author_association: "OWNER", created_at: "2026-12-29T12:00:00Z", body: $b}]' > "$stub/comments.json"
run_ws
ws_asks "no earlier prepare-merge run asked about the withheld review of this PR"

case_begin "earlier sign-off: an earlier gate that asked only about a criterion doesn't count (#4649)"
ws_case
ws_clean_merge
sql "UPDATE workflow_run_steps SET structured_output = '{\"asked_sign_off\":\"false\",\"sign_off_pr\":\"\"}' WHERE id = 'ws-1';"
run_ws
ws_asks "no earlier prepare-merge run asked about the withheld review of this PR"

case_begin "earlier sign-off: with a database that can't be read, the run asks as today (#4649)"
ws_case
ws_clean_merge
break_database
run_ws
ws_asks "looking it up failed: "

case_begin "earlier sign-off: none is named after the gate, in a dry run, or without a run ID or ask_sign_off (#4649)"
ws_case
ws_clean_merge
no_earlier() {
  assert_jq '.earlier_signed_off_sha == "" and .earlier_signed_off_run == ""'
  case "$STDERR" in *"signed off at"* | *"earlier sign-off"*) fail "the earlier sign-off is mentioned: $STDERR" ;; esac
}
run_ws AFTER_GATE=true SIGNED_OFF_SHA="$signed"
assert_exit 0
no_earlier
run_ws WORKFLOW_RUN_ID=
assert_exit 0
no_earlier
run_ws ASK_SIGN_OFF=false CONFIRM=true
assert_exit 0
no_earlier
run_ws DRY_RUN=true
assert_exit 0
no_earlier

case_begin "earlier sign-off: with a criterion that needs a person, the gate opens without the withheld review (#4649)"
ws_case
ws_clean_merge
run_ws
assert_jq ".earlier_signed_off_sha == \"$signed\""
WS_REPORT=$(report "$(criterion needs_person "first" "look at it")") ws_gate
assert_exit 0
assert_marker ask_person
assert_jq '.asked_sign_off == "false" and .sign_off_pr == "" and .sign_off_head == "" and (.shown_criteria | fromjson == ["first"])'
assert_prompt_has "1. **Criterion:** first"
assert_prompt_lacks "review pipeline"
assert_prompt_lacks "Changed review-pipeline files"
# confirm opens the plain gate.
run_ws
ws_gate CONFIRM=true
assert_marker ask_person
assert_jq '.asked_sign_off == "false"'
assert_prompt_lacks "review pipeline"

case_begin "earlier sign-off: merge-gate records the PR and head it asks a sign-off for, and reads a bad earlier value as none (#4649)"
SHA=0123456789abcdef0123456789abcdef01234567
for earlier in "" 2684e75 "$SHA "; do
  run_withheld "$(contexts "$OK_REPORT")" '[".conductor/pipeline.toml"]' EARLIER_SIGNED_OFF_SHA="$earlier" EARLIER_SIGNED_OFF_RUN="$WS_RUN1" BASE_BRANCH=release/x
  assert_exit 0
  assert_marker ask_person
  assert_jq ".asked_sign_off == \"true\" and .sign_off_pr == \"7\" and .sign_off_head == \"$SHA\""
done
for run in "" "a run"; do
  run_withheld "$(contexts "$OK_REPORT")" '[".conductor/pipeline.toml"]' EARLIER_SIGNED_OFF_SHA="$SHA" EARLIER_SIGNED_OFF_RUN="$run"
  assert_marker ask_person
  assert_jq '.asked_sign_off == "true"'
done
# A review that isn't withheld records no sign-off and ignores an earlier one.
run_gate "$(contexts "$(report "$(criterion needs_person "first")")")" HEAD_SHA="$SHA" EARLIER_SIGNED_OFF_SHA="$SHA" EARLIER_SIGNED_OFF_RUN="$WS_RUN1"
assert_marker ask_person
assert_jq '.asked_sign_off == "false" and .sign_off_pr == "" and .sign_off_head == ""'
run_gate "$(contexts "$OK_REPORT")" EARLIER_SIGNED_OFF_SHA="$SHA" EARLIER_SIGNED_OFF_RUN="$WS_RUN1"
assert_no_markers
assert_jq '.context == "No criterion needs a person; merging without a gate."'

case_begin "earlier sign-off: record-prepared keeps a gate's own sign-off, and records none from a bad or unwithheld earlier value (#4649)"
sync_case
other=1111111111111111111111111111111111111111
run_record REVIEW_WITHHELD=true SIGNED_OFF_SHA="$head" EARLIER_SIGNED_OFF_SHA="$other" EARLIER_SIGNED_OFF_RUN="$WS_RUN1"
assert_exit 0
assert_comment_has "sign-off: yes."
for e in "REVIEW_WITHHELD=false EARLIER_SIGNED_OFF_SHA=$other EARLIER_SIGNED_OFF_RUN=$WS_RUN1" \
  "REVIEW_WITHHELD=true EARLIER_SIGNED_OFF_SHA= EARLIER_SIGNED_OFF_RUN=$WS_RUN1" \
  "REVIEW_WITHHELD=true EARLIER_SIGNED_OFF_SHA=$other EARLIER_SIGNED_OFF_RUN="; do
  rm -f "$stub/comment"
  # shellcheck disable=SC2086 # one ENV=VAL per word
  run_record $e
  assert_exit 0
  assert_comment_has "sign-off: no."
done

finish

finish

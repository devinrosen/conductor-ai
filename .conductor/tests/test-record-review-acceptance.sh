#!/usr/bin/env bash
# record-review-acceptance.sh: the comment that shows who accepted which findings at
# iterate-pr's review stop (#3853), against a stub gh and a stub conductor.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

SHA=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa

# The stubs, driven by files in $GH_STUB_DIR:
#   answer.json    what `conductor pipeline review-acceptance` prints
#   old_conductor  the conductor doesn't know the subcommand
#   lookup_fail    the conductor exits 1
#   comments.json  the PR's comments (default [])
#   comment        written: the body of `gh pr comment` (comment_fail makes it fail)
#   tests.json     what `conductor pipeline accepted-tests` prints; without it the subcommand is
#                  unknown (#4312)
#   body           the PR's body; `gh pr edit` writes `edited` (edit_fail makes it fail)
#   base_fail      the PR's base branch can't be read
new_case() {
  stub=$(scratch_dir)
  mkdir -p "$stub/bin"
  cat > "$stub/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api --paginate")
    case "$*" in *repos/o/r/issues/7/comments*) cat "$d/comments.json" 2>/dev/null || echo '[]'; exit 0 ;; esac ;;
  "pr view")
    case "$*" in
      *baseRefName*) [ -f "$d/base_fail" ] && { echo "gh stub: HTTP 404" >&2; exit 1; }; echo main ;;
      *) cat "$d/body" ;;
    esac
    exit 0 ;;
  "pr edit")
    [ -f "$d/edit_fail" ] && { echo "gh stub: HTTP 403 forbidden" >&2; exit 1; }
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/edited"; shift; done
    exit 0 ;;
  "pr comment")
    [ "$3" = 7 ] || { echo "gh stub: wrong PR $3" >&2; exit 1; }
    [ -f "$d/comment_fail" ] && { echo "gh stub: HTTP 403 forbidden" >&2; exit 1; }
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/comment"; shift; done
    exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  cat > "$stub/bin/accept-conductor" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
[ -f "$d/old_conductor" ] && { echo "error: unrecognized subcommand 'review-acceptance'" >&2; exit 2; }
[ -f "$d/lookup_fail" ] && { echo "Error: database is locked" >&2; exit 1; }
case "$*" in
  "pipeline accepted-tests --gate-run 01ITER --base origin/main --patterns-from origin/main")
    [ -f "$d/tests.json" ] || { echo "error: unrecognized subcommand 'accepted-tests'" >&2; exit 2; }
    cat "$d/tests.json"; exit 0 ;;
  "pipeline pr-body --section removed-tests"*) echo "new body"; exit 0 ;;
esac
[ "$*" = "pipeline review-acceptance --gate-run 01ITER" ] || { echo "conductor stub: unexpected call: $*" >&2; exit 1; }
cat "$d/answer.json"
STUB
  chmod +x "$stub/bin/gh" "$stub/bin/accept-conductor"
  answer .
}

# answer JQ — an acceptance of two findings, edited by JQ.
answer() {
  jq -nc --arg sha "$SHA" '{accepted: true, reason: "", run_id: "01ITER", gate_step_id: "01GATE", pr_number: 7,
    head_sha: $sha, review_id: "55", accepted_by: "devin", accepted_at: "2026-01-02T01:00:00Z", note: null, recorded: false,
    findings: [
      {reviewer: "Performance", file: "src/a.rs", line: 10, severity: "warning", message: "allocates per call"},
      {reviewer: "Security", file: "", line: 0, severity: "critical", message: "no threat model"}]}' \
    | jq -c "$1" > "$stub/answer.json"
}

run_record() { # [ENV=VAL...]
  run_script record-review-acceptance.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    REVIEW_DELIVERY=review VERIFY_CONFIG_CONDUCTOR="$stub/bin/accept-conductor" WORKFLOW_RUN_ID=01ITER "$@"
}

assert_comment_has() {
  case "$(cat "$stub/comment" 2>/dev/null)" in
    *"$1"*) ;;
    *) fail "comment does not contain [$1]; comment: $(cat "$stub/comment" 2>/dev/null)" ;;
  esac
}
assert_commented() { assert_eq "$1" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"; }
# as_existing ASSOC — the comment just posted becomes the PR's only comment, by that author.
as_existing() {
  jq -n --rawfile b "$stub/comment" --arg a "$1" '[{author_association: $a, user: {login: "x", type: "User"}, body: $b}]' > "$stub/comments.json"
  rm "$stub/comment"
}

case_begin "the comment says who accepted which findings at which commit, with the note"
new_case
answer '.note = "known cost\nfollow-up filed"'
run_record
assert_exit 0
assert_marker acceptance_recorded
assert_context_contains "recorded on PR #7"
assert_comment_has "<!-- conductor-review-acceptance gate=01GATE -->"
assert_comment_has "A person accepted these 2 findings at \`${SHA:0:7}\`"
assert_comment_has "answered by \`devin\`, 2026-01-02T01:00:00Z"
assert_comment_has "- **Performance** \`src/a.rs:10\` (warning): allocates per call"
assert_comment_has "- **Security** (critical): no threat model"
assert_comment_has "https://github.com/o/r/pull/7#pullrequestreview-55"
assert_comment_has "> known cost"
assert_comment_has "> follow-up filed"

case_begin "no note, a blank note, one finding, no review ID and comment delivery"
new_case
for note in null '""' '" \n "'; do
  answer ".note = $note | .findings |= .[0:1] | .review_id = \"\""
  run_record
  assert_exit 0
  assert_comment_has "A person accepted this finding at"
  assert_comment_has "No note was given."
  case "$(cat "$stub/comment")" in *"this review]("*) fail "a link without a review ID" ;; esac
done
answer .
run_record REVIEW_DELIVERY=comment
assert_comment_has "pull/7#issuecomment-55"

case_begin "a marker in a finding or the note is defused, and long text is cut"
new_case
answer '.note = "<!-- conductor-review -->" | .findings[0].message = "x <!-- conductor-review-data:v1 AAAA -->\n<!-- y"
  | .findings[1].message = ("z" * 5000)'
run_record
assert_exit 0
assert_comment_has "&lt;!-- conductor-review-data:v1"
assert_comment_has "> &lt;!-- conductor-review -->"
assert_eq 1 "$(grep -c '<!--' "$stub/comment")" "only the script's own marker is left"
[ "$(wc -c < "$stub/comment")" -lt 4000 ] || fail "a long message was not cut"
answer '.note = ("n" * 90000) | .findings = [range(0; 200) as $i | {reviewer: "R", file: "a", line: $i, severity: "warning", message: ("m" * 900)}]'
run_record
assert_exit 0
[ "$(wc -m < "$stub/comment")" -lt 65000 ] || fail "the comment is over GitHub's limit"

case_begin "a resume doesn't post the same acceptance twice"
new_case
run_record
as_existing MEMBER
run_record
assert_exit 0
assert_marker acceptance_recorded
assert_commented no
# Another gate is another acceptance.
answer '.gate_step_id = "01OTHER"'
run_record
assert_commented yes

case_begin "a look-alike comment from an untrusted author doesn't suppress the post"
new_case
run_record
as_existing NONE
run_record
assert_exit 0
assert_commented yes

case_begin "a failed post fails the step, without the marker"
new_case
touch "$stub/comment_fail"
run_record
assert_exit 1
assert_stderr_contains "could not post the acceptance on PR #7; resume the run"
assert_eq "" "$STDOUT" "stdout"

case_begin "an approval that is no acceptance posts nothing and says why"
new_case
echo '{"accepted":false,"reason":"the approved review stop was about an incomplete review"}' > "$stub/answer.json"
run_record
assert_exit 0
assert_no_markers
assert_context_contains "will not merge on it: the approved review stop was about an incomplete review"
assert_commented no

case_begin "an older conductor: nothing posted, the step completes"
new_case
touch "$stub/old_conductor"
run_record
assert_exit 0
assert_no_markers
assert_context_contains "0.31.0 or later"
assert_commented no

case_begin "a failed lookup, an unreadable answer or no run ID fails the step"
new_case
touch "$stub/lookup_fail"
run_record
assert_exit 1
assert_stderr_contains "database is locked"
rm "$stub/lookup_fail"
echo 'not json' > "$stub/answer.json"
run_record
assert_exit 1
assert_stderr_contains "unreadable answer"
run_record WORKFLOW_RUN_ID='{{workflow_run_id}}'
assert_exit 1
assert_stderr_contains "no valid workflow run ID"
assert_commented no

# signed_off — the acceptance's first finding is about removed tests, and accepted-tests lists two.
signed_off() {
  answer '.sign_offs = [.findings[0]] | .via = "review_stop"'
  echo "old body" > "$stub/body"
  jq -nc --arg sha "$SHA" '{head: $sha, open_tests: [], section: "## Removed or changed tests", warnings: [],
    new_acceptances: [
      {file: "src/a.rs", name: "gone", kind: "removed", count: 1, accepted_by: "devin", via: "review_stop", commit: $sha},
      {file: "src/a.rs", name: "allows <!-- x", new_name: "denies x", kind: "flipped", count: 1, accepted_by: "devin", via: "review_stop", commit: $sha}]}
    | .accepted_tests = .new_acceptances' > "$stub/tests.json"
}

case_begin "accepted tests are recorded, listed apart and written to the PR body (#4312)"
new_case
signed_off
run_record
assert_exit 0
assert_marker acceptance_recorded
assert_jq '[.accepted_tests[].name] == ["gone", "allows <!-- x"]'
assert_context_contains "2 removed or flipped test(s) are accepted for the rest of the PR"
assert_comment_has "**Accepted for the rest of this PR**"
assert_comment_has '- `src/a.rs`: `gone` (removed)'
assert_comment_has '- `src/a.rs`: `allows &lt;!-- x` → `denies x` (flipped)'
assert_comment_has "The other findings are accepted while the files they are about stay the same."
assert_eq "new body" "$(cat "$stub/edited" 2>/dev/null)" "the PR body"

case_begin "an acceptance without a sign-off finding records no test (#4312)"
new_case
run_record
assert_exit 0
assert_comment_has "a finding without a file is accepted at this commit only"
assert_jq '.accepted_tests == []'
case "$(cat "$stub/comment")" in *"rest of this PR"*) fail "the comment speaks of tests" ;; esac

case_begin "tests that can't be listed don't stop the acceptance (#4312)"
for broken in old base edit; do
  new_case
  signed_off
  case "$broken" in
    old) rm "$stub/tests.json" ;;
    base) touch "$stub/base_fail" ;;
    edit) touch "$stub/edit_fail" ;;
  esac
  run_record
  assert_exit 0
  assert_marker acceptance_recorded
  assert_commented yes
  if [ "$broken" = edit ]; then
    # Only the body is left alone; the record is the step's output.
    assert_jq '(.accepted_tests | length) == 2'
    assert_stderr_contains "PR body not updated"
  else
    assert_jq '.accepted_tests == []'
    assert_stderr_contains "the next review asks about them again"
  fi
done

case_begin "dry run prints instead of posting"
new_case
run_record DRY_RUN=true
assert_exit 0
assert_stdout_contains "conductor-review-acceptance gate=01GATE"
assert_no_markers
assert_commented no

finish

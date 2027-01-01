#!/usr/bin/env bash
# post-verification.sh and acceptance-fix.sh end to end against the stub gh of
# lib-verify-and-merge.sh: the verification comment, a recipe that refuses the PR (#4077), the one
# fix after a failed verification (#3876), a path-triggered suite that failed after a base merge
# (#3980), a check that failed before verify-acceptance (#4364), the report from prior_contexts
# (#4187), a fix for a rejected gate's note (#4251), and an unclear fix on the only failure that
# goes to the person gate (#4171), with merge-gate.sh and record-gate-answer.sh on that path.
#
# Scripts: .conductor/scripts/post-verification.sh, .conductor/scripts/acceptance-fix.sh,
# .conductor/scripts/merge-gate.sh, .conductor/scripts/record-gate-answer.sh,
# .conductor/scripts/squash-merge.sh.
# Split from test-verify-and-merge.sh (#4696); the stub gh and the helpers these files share are in
# lib-verify-and-merge.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

# --- post-verification.sh ---

run_post() { # PRIOR [ENV=VAL...]
  local prior="$1"
  shift
  run_script post-verification.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 HEAD_SHA="$head" PRIOR_OUTPUT="$prior" "$@"
}

case_begin "post-verification: verified posts the report and emits verified"
new_case
run_post "$OK_REPORT"
assert_exit 0
assert_marker verified
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
assert_eq "yes" "$(grep -q 'conductor-verification' "$stub/comment" && grep -q '01ABC' "$stub/comment" && echo yes || echo no)" "marker and run id in the comment"
assert_eq "yes" "$(grep -q 'ran a\\|b line two' "$stub/comment" && echo yes || echo no)" "evidence on one line, pipe escaped"

case_begin "post-verification: the device suites left to the base branch are named with N and the commit (#4492)"
new_case
run_post "$OK_REPORT" DEVICE_ON_BASE_NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
assert_exit 0
assert_marker verified
grep -qF "**Device suites:** the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab." "$stub/comment" || fail "the report lacks the device note: $(cat "$stub/comment")"
grep -qF "### Checks before the verification" "$stub/comment" || fail "the note isn't under the checks: $(cat "$stub/comment")"
new_case
run_post "$OK_REPORT" DEVICE_ON_BASE_NOTE=
assert_exit 0
grep -qF "Device suites" "$stub/comment" && fail "an empty note was shown: $(cat "$stub/comment")"

case_begin "post-verification: a check read from CI renders its https link"
new_case
run_post '{"verified":true,"issues":[1],"criteria":[{"criterion":"it works","status":"pass","evidence":"CI"}],"checks":[{"command":"ci-check-result.sh abc Pipeline","result":"pass","excerpt":"result=pass","link":"https://github.com/o/r/actions/runs/1/job/2"}],"summary":"ok"}'
assert_exit 0
assert_eq "yes" "$(grep -F '<a href="https://github.com/o/r/actions/runs/1/job/2">CI run</a></summary>' "$stub/comment" >/dev/null && echo yes || echo no)" "CI link in the summary"

case_begin "post-verification: a link with a quote or a non-https scheme is not rendered"
new_case
run_post '{"verified":true,"issues":[1],"criteria":[{"criterion":"it works","status":"pass","evidence":"CI"}],"checks":[{"command":"a","result":"pass","excerpt":"x","link":"https://x\" onclick=\"y"},{"command":"b","result":"pass","excerpt":"y","link":"javascript:alert(1)"},{"command":"c","result":"pass","excerpt":"z","link":"https://ok.example\n\"><img src=x>"}],"summary":"ok"}'
assert_exit 0
assert_eq "no" "$(grep -F '<a href' "$stub/comment" >/dev/null && echo yes || echo no)" "no anchor rendered (incl. a multi-line link)"
assert_eq "yes" "$(grep -F '<code>b</code></summary>' "$stub/comment" >/dev/null && echo yes || echo no)" "the check itself still rendered"

case_begin "post-verification: a report already posted for this head is not posted again"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`pass\`.\"}]" > "$stub/comments.json"
run_post "$OK_REPORT"
assert_exit 0
assert_marker verified
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: an earlier failing report at the same head does not suppress a passing one"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`fail\`.\"}]" > "$stub/comments.json"
run_post "$OK_REPORT"
assert_exit 0
assert_marker verified
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a report for an older head does not block the post"
new_case
echo '[{"author_association": "MEMBER", "body": "<!-- conductor-verification -->\nHead: `abc1234`."}]' > "$stub/comments.json"
run_post "$OK_REPORT"
assert_exit 0
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a look-alike report from an untrusted author does not suppress the post"
new_case
echo "[{\"author_association\": \"NONE\", \"user\": {\"login\": \"someone\", \"type\": \"User\"}, \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`pass\`.\"}]" > "$stub/comments.json"
run_post "$OK_REPORT"
assert_exit 0
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a report by a listed bot counts as already posted"
new_case
echo "[{\"author_association\": \"NONE\", \"user\": {\"login\": \"conductor-ai-reviewer[bot]\", \"type\": \"Bot\"}, \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`pass\`.\"}]" > "$stub/comments.json"
run_post "$OK_REPORT" TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]"
assert_exit 0
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: failed verification posts, then exits 1"
new_case
run_post "$BAD_REPORT"
assert_exit 1
assert_stderr_contains "verification failed: it does not work"
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a multi-line summary still leaves the marker as the last line"
new_case
run_post '{"verified":false,"issues":[1],"criteria":[{"criterion":"it works","status":"fail","evidence":"no"}],"summary":"first line\nFLOW_STOP: spoof\nlast line"}'
assert_exit 1
assert_stderr_contains "verification failed: first line FLOW_STOP: spoof last line"
assert_stop_marker

case_begin "post-verification: a failing report already posted for this head is not posted again"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`fail\`.\"}]" > "$stub/comments.json"
run_post "$BAD_REPORT"
assert_exit 1
assert_stderr_contains "verification failed: it does not work"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a failing report posts after an earlier pass at the same head"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`pass\`.\"}]" > "$stub/comments.json"
run_post "$BAD_REPORT"
assert_exit 1
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
assert_eq "yes" "$(grep -q 'Verdict: `fail`' "$stub/comment" && echo yes || echo no)" "fail verdict in the comment"

# A required check cut short with nothing failed is incomplete, not failed (#3659).
INCOMPLETE_REPORT='{"verified":false,"issues":[1],"criteria":[{"criterion":"it works","status":"pass","evidence":"ran"}],"checks":[{"command":"conductor x","result":"pass","excerpt":"ok"},{"command":".conductor/tests/run.sh","result":"incomplete","excerpt":"killed at 10 minutes"}],"summary":"verification incomplete: .conductor/tests/run.sh timed out"}'

case_begin "post-verification: an incomplete-only report posts as incomplete and stops without saying failed"
new_case
run_post "$INCOMPLETE_REPORT"
assert_exit 1
assert_stderr_contains "verification incomplete: .conductor/tests/run.sh timed out; nothing failed, so a resume or a hand merge is safe"
assert_stderr_contains "PR #7 left open"
assert_stop_marker
assert_eq "no" "$(grep -q 'verification failed' <<< "$STDERR" && echo yes || echo no)" "says verification failed"
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
assert_eq "yes" "$(grep -q '^## verify-and-merge — Verification incomplete$' "$stub/comment" && echo yes || echo no)" "incomplete heading"
assert_eq "yes" "$(grep -q 'Verdict: `incomplete`' "$stub/comment" && echo yes || echo no)" "incomplete verdict in the comment"

case_begin "post-verification: an incomplete check plus a failed check is still failed"
new_case
run_post "$(echo "$INCOMPLETE_REPORT" | jq -c '.checks[0].result = "fail" | .summary = "x broke"')"
assert_exit 1
assert_stderr_contains "verification failed: x broke"
assert_stop_marker
assert_eq "yes" "$(grep -q '^## verify-and-merge — Verification failed$' "$stub/comment" && grep -q 'Verdict: `fail`' "$stub/comment" && echo yes || echo no)" "failed heading and verdict"

case_begin "post-verification: an incomplete check plus a failed criterion is still failed"
new_case
run_post "$(echo "$INCOMPLETE_REPORT" | jq -c '.criteria[0].status = "FAIL" | .summary = "it does not work"')"
assert_exit 1
assert_stderr_contains "verification failed: it does not work"
assert_eq "yes" "$(grep -q 'Verdict: `fail`' "$stub/comment" && echo yes || echo no)" "fail verdict in the comment"

case_begin "post-verification: not verified with no incomplete check and nothing failed is still failed"
new_case
run_post '{"verified":false,"issues":[1],"criteria":[{"criterion":"it works","status":"pass","evidence":"ran"}],"checks":[{"command":"conductor x","result":"pass","excerpt":"ok"}],"summary":"could not run the smoke"}'
assert_exit 1
assert_stderr_contains "verification failed: could not run the smoke"
assert_eq "yes" "$(grep -q 'Verdict: `fail`' "$stub/comment" && echo yes || echo no)" "fail verdict in the comment"

case_begin "post-verification: an incomplete report already posted for this head is not posted again"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`incomplete\`.\"}]" > "$stub/comments.json"
run_post "$INCOMPLETE_REPORT"
assert_exit 1
assert_stderr_contains "verification incomplete:"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: an earlier incomplete report at the same head does not suppress a passing one"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`incomplete\`.\"}]" > "$stub/comments.json"
run_post "$OK_REPORT"
assert_exit 0
assert_marker verified
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: an earlier incomplete report at the same head does not suppress a failing one"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`incomplete\`.\"}]" > "$stub/comments.json"
run_post "$BAD_REPORT"
assert_exit 1
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
assert_eq "yes" "$(grep -q 'Verdict: `fail`' "$stub/comment" && echo yes || echo no)" "fail verdict in the comment"

case_begin "post-verification: a deferred criterion with verified true posts it as deferred and emits verified"
new_case
run_post '{"verified":true,"issues":[1],"criteria":[{"criterion":"prints no failure warnings","status":"deferred","evidence":"PR Decisions defers it to runkon/runkon#209"},{"criterion":"it works","status":"pass","evidence":"ran"}],"summary":"ok"}'
assert_exit 0
assert_marker verified
assert_eq "yes" "$(grep -q '| prints no failure warnings | deferred |' "$stub/comment" && echo yes || echo no)" "deferred row in the comment"

case_begin "post-verification: verified true with a fail criterion is an error, not a refusal"
new_case
run_post '{"verified":true,"issues":[1],"criteria":[{"criterion":"it works","status":"fail","evidence":"no"}],"summary":"ok"}'
assert_exit 1
assert_stderr_contains "status fail"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: verified true with a non-object criterion is refused without posting"
new_case
run_post '{"verified":true,"issues":[1],"criteria":["it works",{"criterion":"x","status":"pass","evidence":"ran"}],"summary":"ok"}'
assert_exit 1
assert_stderr_contains "unreadable"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: unreadable report exits 1 without posting"
new_case
run_post "not json"
assert_exit 1
assert_stderr_contains "unreadable"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a report without criteria is unreadable"
new_case
run_post '{"verified":true}'
assert_exit 1
assert_stderr_contains "unreadable"

case_begin "post-verification: a dirty tree is an error, not a refusal"
new_case
echo x > "$repo/stray.txt"
echo x > "$repo/README.md-E"
run_post "$OK_REPORT"
assert_exit 1
assert_stderr_contains "left changes in the worktree"
assert_stderr_contains '`stray.txt` (untracked)'
assert_stderr_contains '`README.md-E` (untracked; likely a `sed -i` backup of `README.md`: delete it)'
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a moved head is refused"
new_case
commit_file "$repo" more.txt more "more"
run_post "$OK_REPORT"
assert_exit 1
assert_stderr_contains "head moved"

case_begin "post-verification: dry run prints instead of posting"
new_case
run_post "$OK_REPORT" DRY_RUN=true
assert_exit 0
assert_stdout_contains "conductor-verification"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: an after_merge criterion is reported for after the merge"
new_case
run_post "$(report "$(criterion pass)" "$(criterion after_merge "the file is on main")")"
assert_exit 0
assert_marker verified
assert_comment_has '| the file is on main | after the merge |'
assert_comment_has '1 criterion can only be checked after the merge.'
assert_comment_lacks 'before the merge'
assert_comment_has 'Verdict: `pass`'

case_begin "post-verification: a needs_person criterion is reported and still verified"
new_case
run_post "$(report "$(criterion needs_person "it fits on a phone")" "$(criterion pass)")"
assert_exit 0
assert_marker verified
assert_comment_has '| it fits on a phone | needs a person |'
assert_comment_has '1 criterion needs a person to check it before the merge.'
assert_comment_lacks 'after the merge'

case_begin "post-verification: not_verifiable and an unknown status count as needing a person"
new_case
run_post "$(report "$(criterion not_verifiable)" "$(criterion someday)" "$(criterion After_Merge)")"
assert_exit 0
assert_comment_has '| criterion not_verifiable | needs a person |'
assert_comment_has '| criterion someday | needs a person |'
assert_comment_has '2 criteria need a person to check them before the merge.'
assert_comment_has '| criterion After_Merge | after the merge |'

case_begin "post-verification: a mix of every status with a failure posts and refuses"
new_case
run_post "$(report "$(criterion pass)" "$(criterion fail)" "$(criterion deferred)" "$(criterion after_merge)" "$(criterion needs_person)" | jq -c '.verified = false | .summary = "one failed"')"
assert_exit 1
assert_stderr_contains "verification failed: one failed"
assert_stop_marker
assert_comment_has 'Verdict: `fail`'
for row in 'pass | pass' 'fail | fail' 'deferred | deferred' 'after_merge | after the merge' 'needs_person | needs a person'; do
  assert_comment_has "| criterion $row |"
done

case_begin "post-verification: verified true with a Fail criterion in another case is an error"
new_case
run_post "$(report "$(criterion Fail)" "$(criterion needs_person)")"
assert_exit 1
assert_stderr_contains "status fail"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

# The second check, after a conflicting base merge, knows what the person was shown (#3855).
case_begin "post-verification: after a base merge, criteria the person was shown don't refuse"
new_case
run_post "$(report "$(criterion needs_person "Open it on a \`phone\`.")" "$(criterion pass)")" SHOWN_CRITERIA='["open it on a  phone"]'
assert_exit 0
assert_marker verified

case_begin "post-verification: after a base merge, a criterion that was not shown posts, then refuses"
new_case
run_post "$(report "$(criterion needs_person "first")" "$(criterion needs_person "second")")" SHOWN_CRITERIA='["first"]'
assert_exit 1
assert_stop_marker
assert_stderr_contains "1 of the criteria that need a person"
assert_comment_has '| second | needs a person |'

case_begin "post-verification: after a base merge with nobody asked, any needs_person criterion refuses"
new_case
run_post "$(report "$(criterion needs_person "first")")" SHOWN_CRITERIA='[]'
assert_exit 1
assert_stop_marker
assert_stderr_contains "had not been shown at human_review"

case_begin "post-verification: shown criteria that can't be read are an error, without a post"
for shown in '' '"first"'; do
  new_case
  run_post "$OK_REPORT" SHOWN_CRITERIA="$shown"
  assert_exit 1
  assert_no_stop_marker
  assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
done

# --- post-verification.sh: a recipe that refuses the PR (#4077) ---

REFUSED_REPORT='{"verified":false,"issues":[1],"criteria":[],"checks":[],"refused":{"reason":"QA merges release PRs\nafter TestFlight"},"summary":"release PR: verify-and-merge does not merge these"}'
# assert_refused_stop: the last stderr line stops the run as refused, with the reason on one line.
assert_refused_stop() {
  local last
  last=$(printf '%s\n' "$STDERR" | awk 'NF { l = $0 } END { print l }')
  assert_eq "FLOW_STOP: refused: QA merges release PRs after TestFlight" "$last" "last stderr line"
}

case_begin "post-verification: a refused report posts a Refused report and stops as refused, with no fix even with AUTO_FIX (#4077)"
new_case
run_post "$REFUSED_REPORT" AUTO_FIX=true
assert_exit 1
assert_refused_stop
assert_eq "" "$(flow_output)" "flow output"
assert_comment_has '## verify-and-merge — Refused'
assert_comment_has 'Verdict: `refused`'
assert_comment_has 'Refused: QA merges release PRs after TestFlight'
assert_comment_has 'release PR: verify-and-merge does not merge these'
assert_comment_lacks '### Acceptance criteria'
assert_comment_lacks 'The run tries one fix'
assert_comment_lacks 'Verification failed'

case_begin "post-verification: a refused report after a fix stops as refused, without the second-verification line (#4077)"
new_case
run_post "$REFUSED_REPORT" AFTER_FIX=true
assert_exit 1
assert_refused_stop
assert_eq "no" "$(grep -q 'after one fix attempt' <<< "$STDERR" && echo yes || echo no)" "says after one fix attempt"
assert_comment_has 'Verdict: `refused`'
assert_comment_lacks 'This is the second verification'

case_begin "post-verification: a refused report in a dry run prints the report and stops as refused (#4077)"
new_case
run_post "$REFUSED_REPORT" DRY_RUN=true
assert_exit 1
assert_refused_stop
assert_stdout_contains "## verify-and-merge — Refused"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a refused report already posted for this head is not posted again (#4077)"
new_case
echo "[{\"author_association\": \"MEMBER\", \"body\": \"<!-- conductor-verification -->\\n## x\\n\\nHead: \`${head:0:7}\`. Verdict: \`refused\`.\"}]" > "$stub/comments.json"
run_post "$REFUSED_REPORT"
assert_exit 1
assert_refused_stop
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a refusal with verified true, a blank reason or a string fails without a marker (#4077)"
for report in \
  "$(echo "$REFUSED_REPORT" | jq -c '.verified = true')" \
  "$(echo "$REFUSED_REPORT" | jq -c '.refused.reason = ""')" \
  "$(echo "$REFUSED_REPORT" | jq -c '.refused.reason = " \n "')" \
  "$(echo "$REFUSED_REPORT" | jq -c '.refused = {}')" \
  "$(echo "$REFUSED_REPORT" | jq -c '.refused = "QA merges it"')"; do
  new_case
  run_post "$report" AUTO_FIX=true
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "verify-and-merge: "
  assert_eq "" "$(flow_output)" "flow output"
  assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
done

case_begin "post-verification: a report with refused null is an ordinary failure (#4077)"
new_case
run_post "$(echo "$BAD_REPORT" | jq -c '.refused = null')"
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification failed: it does not work"
assert_comment_has 'Verdict: `fail`'

# --- post-verification.sh: one fix after a failed verification (#3876) ---

FIX_LINE='The run tries one fix; a second report follows.'
case_begin "post-verification: a failure with AUTO_FIX=true posts, emits try_fix and the failed report, and exits 0 (#3876)"
new_case
run_post "$BAD_REPORT" AUTO_FIX=true
assert_exit 0
assert_marker try_fix
assert_no_marker verified
assert_jq '.first_verification | fromjson | .failed_criteria == [{"criterion": "it works", "evidence": "no"}] and .failed_checks == [] and .defects == [] and .summary == "it does not work"'
assert_jq ".first_verification | fromjson | .head == \"$head\""
assert_comment_has 'Verdict: `fail`'
assert_comment_has "$FIX_LINE"

case_begin "post-verification: a failure on a full disk posts the report and stops without a fix, even with AUTO_FIX=true (#4449)"
for report in \
  '{"verified":false,"issues":[1],"criteria":[{"criterion":"it works","status":"fail","evidence":"cargo test: No space left on device"}],"summary":"the build broke"}' \
  '{"verified":false,"issues":[1],"criteria":[],"checks":[{"command":"cargo nextest","result":"fail","excerpt":"error: could not write (os error 28)"}],"summary":"a check failed"}'; do
  new_case
  run_post "$report" AUTO_FIX=true
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "the disk is full (No space left on device) during verification"
  assert_stderr_contains "no fix was tried: free disk space, then resume the run from the step that ran the checks"
  assert_eq "" "$(flow_output)" "flow output"
  assert_comment_has 'Verdict: `fail`'
  assert_comment_lacks "$FIX_LINE"
done

case_begin "post-verification: a report whose failed text can't be read says so and tries no fix (#4449)"
new_case
run_post '{"verified":false,"issues":[1],"criteria":[{"criterion":"it works","status":"fail","evidence":"broke"}],"checks":"not a list","summary":"x"}' AUTO_FIX=true
assert_stderr_contains "could not read the failed text for the full-disk check; no fix is tried"
assert_eq "" "$(flow_output)" "flow output"

case_begin "post-verification: a full disk named only in CHECKS_REPORT stops without a fix; a passing criterion that mentions it doesn't (#4449)"
new_case
run_post "$BAD_REPORT" AUTO_FIX=true CHECKS_REPORT='| `cargo build` | fail | `abc1234` | No space left on device |'
assert_exit 1
assert_stderr_contains "the disk is full"
assert_eq "" "$(flow_output)" "flow output"
new_case
run_post "$(echo "$BAD_REPORT" | jq -c '.criteria += [{"criterion":"disk errors are named","status":"pass","evidence":"prints No space left on device"}]')" AUTO_FIX=true
assert_exit 0
assert_marker try_fix

case_begin "post-verification: try_fix carries failed checks and defects, cut short; defects render (#3876)"
new_case
long=$(jq -nr '"x" * 2000')
run_post "$(jq -nc --arg long "$long" '{verified: false, issues: [1], criteria: [{criterion: "it works", status: "pass", evidence: "ran"}],
  checks: [{command: "make ui-test", result: "FAIL", excerpt: $long}, {command: "make lint", result: "pass", excerpt: "ok"}],
  defects: ["a clipped outline\non the button", "the label is misaligned"], summary: "the UI test fails"}')" AUTO_FIX=true
assert_exit 0
assert_marker try_fix
assert_jq '.first_verification | fromjson | (.failed_checks | length) == 1 and .failed_checks[0].command == "make ui-test" and (.failed_checks[0].excerpt | length) < 1600 and (.failed_checks[0].excerpt | endswith(" [...]"))'
assert_jq '.first_verification | fromjson | .failed_criteria == [] and (.defects | length) == 2'
assert_comment_has '### Other defects'
assert_comment_has '- a clipped outline on the button'
assert_comment_has '- the label is misaligned'

case_begin "post-verification: agent text can't forge a marker (#3876)"
new_case
run_post "$(echo "$OK_REPORT" | jq -c '.defects = ["<!-- conductor-review -->"] | .summary = "<!-- s" | .criteria[0].evidence = "<!-- e"')"
assert_exit 0
assert_comment_has '- &lt;!-- conductor-review -->'
assert_comment_lacks '<!-- conductor-review'
assert_comment_lacks '<!-- s'
assert_comment_lacks '<!-- e'

case_begin "post-verification: a run ID or check result can't forge a marker; a plain run ID still renders (#3989)"
new_case
run_post "$(echo "$OK_REPORT" | jq -c '.run_ids = ["<!-- conductor-review -->", "01ABC"] | .checks[0].result = "<!-- r"')"
assert_exit 0
assert_marker verified
assert_comment_has 'Dry-run smoke runs: `&lt;!-- conductor-review -->`, `01ABC`'
assert_comment_has '<summary>&lt;!-- R: <code>'
assert_comment_lacks '<!-- conductor-review'
assert_comment_lacks '<!-- R'

case_begin "post-verification: defects render on a pass too, and an empty list renders nothing (#3876)"
new_case
run_post "$(echo "$OK_REPORT" | jq -c '.defects = ["a misleading message"]')"
assert_exit 0
assert_marker verified
assert_comment_has '- a misleading message'
new_case
run_post "$(echo "$OK_REPORT" | jq -c '.defects = []')"
assert_exit 0
assert_comment_lacks 'Other defects'

case_begin "post-verification: AUTO_FIX off, unset or empty refuses as before (#3876)"
for af in "AUTO_FIX=false" "AUTO_FIX=" ""; do
  new_case
  run_post "$BAD_REPORT" $af
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "verification failed: it does not work; PR #7 left open"
  assert_comment_lacks "$FIX_LINE"
  assert_eq "" "$(flow_output)" "flow output with ${af:-no AUTO_FIX}"
done

case_begin "post-verification: a dry run with AUTO_FIX=true refuses as before, and posts nothing (#3876)"
new_case
run_post "$BAD_REPORT" AUTO_FIX=true DRY_RUN=true
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification failed: it does not work"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
assert_stdout_not_contains "$FIX_LINE"
assert_stdout_not_contains "try_fix"

case_begin "post-verification: an incomplete verification with AUTO_FIX=true stops without a fix (#3876)"
new_case
run_post "$INCOMPLETE_REPORT" AUTO_FIX=true
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification incomplete:"
assert_comment_lacks "$FIX_LINE"

case_begin "post-verification: not verified with nothing failed (no recipe) refuses, with AUTO_FIX=true (#3876)"
new_case
run_post '{"verified":false,"issues":[],"criteria":[],"checks":[],"summary":"no .conductor/verify-recipe.md"}' AUTO_FIX=true
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification failed: no .conductor/verify-recipe.md"
assert_comment_lacks "$FIX_LINE"

case_begin "post-verification: after a conflicting base merge (SHOWN_CRITERIA) a failure never tries a fix (#3876)"
new_case
run_post "$BAD_REPORT" AUTO_FIX=true SHOWN_CRITERIA='[]'
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification failed: it does not work"
assert_comment_lacks "$FIX_LINE"

case_begin "post-verification: AFTER_FIX=true, a second failure stops with both reports on the PR (#3876)"
new_case
# The first report, at the head before the fix.
echo '[{"author_association": "MEMBER", "body": "<!-- conductor-verification -->\n## x\n\nHead: `abc1234`. Verdict: `fail`."}]' > "$stub/comments.json"
run_post "$BAD_REPORT" AFTER_FIX=true AUTO_FIX=true
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification failed after one fix attempt: it does not work; both reports are on PR #7, left open"
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "second report posted"
assert_comment_has 'This is the second verification, after one fix attempt'
assert_comment_lacks "$FIX_LINE"
refusal_names_no_message

# --- post-verification.sh: a path-triggered suite that failed after a base merge (#3980) ---
SUITE_REPORT_JSON='{"verified":false,"suite_failure":true,"issues":[],"criteria":[],"checks":[{"command":"test_when: ./ui-test.sh","result":"fail","tests":"AppUITests.CardTests testCardHeight","excerpt":"exited 65\nCommand: ./ui-test.sh\nFailing tests: AppUITests.CardTests testCardHeight"}],"summary":"A path-triggered test suite failed on abc1234 after the merge of main, so the acceptance criteria weren'"'"'t checked: test_when: ./ui-test.sh exited 65.","defects":[]}'
SUITE_LINE="A path-triggered test suite failed on this head after the base merge"

case_begin "post-verification: a suite report with AUTO_FIX=true posts it and tries one fix with the failed check (#3980)"
new_case
run_post "$OK_REPORT" SUITE_REPORT="$SUITE_REPORT_JSON" AUTO_FIX=true
assert_exit 0
assert_marker try_fix
assert_jq '.first_verification | fromjson | .failed_criteria == [] and (.failed_checks | length) == 1 and .failed_checks[0].command == "test_when: ./ui-test.sh"'
assert_context_contains "A path-triggered suite failed on ${head:0:7} after the base merge: test_when: ./ui-test.sh (failing tests: AppUITests.CardTests testCardHeight)"
assert_comment_has "$SUITE_LINE"
assert_comment_has "$FIX_LINE"
assert_comment_lacks "### Acceptance criteria"

case_begin "post-verification: a suite report with AUTO_FIX=false stops naming the tests (#3980)"
new_case
run_post "$OK_REPORT" SUITE_REPORT="$SUITE_REPORT_JSON" AUTO_FIX=false
assert_exit 1
assert_stop_marker
assert_stderr_contains "a path-triggered suite failed on ${head:0:7} after the base merge: test_when: ./ui-test.sh (failing tests: AppUITests.CardTests testCardHeight); the acceptance criteria weren't checked; PR #7 left open"
assert_comment_has "$SUITE_LINE"
assert_comment_lacks "$FIX_LINE"

case_begin "post-verification: a suite report with AFTER_FIX=true stops after one fix attempt (#3980)"
new_case
run_post "$OK_REPORT" SUITE_REPORT="$SUITE_REPORT_JSON" AFTER_FIX=true AUTO_FIX=true
assert_exit 1
assert_stop_marker
assert_stderr_contains "after the base merge after one fix attempt: test_when: ./ui-test.sh"
assert_comment_lacks "$FIX_LINE"

case_begin "post-verification: a suite report after a conflicting base merge (SHOWN_CRITERIA) stops (#3980)"
new_case
run_post "$OK_REPORT" SUITE_REPORT="$SUITE_REPORT_JSON" AUTO_FIX=true SHOWN_CRITERIA='[]'
assert_exit 1
assert_stop_marker
assert_stderr_contains "a path-triggered suite failed on ${head:0:7}"
assert_comment_lacks "$FIX_LINE"

case_begin "post-verification: an empty SUITE_REPORT reads PRIOR_OUTPUT as before (#3980)"
for v in ""; do
  new_case
  run_post "$OK_REPORT" SUITE_REPORT="$v"
  assert_exit 0
  assert_marker verified
  assert_comment_lacks "$SUITE_LINE"
done

case_begin "post-verification: a suite report whose test output holds {{ is still the report (#3980)"
new_case
braces='expected {{x}}'
run_post "$OK_REPORT" SUITE_REPORT="${SUITE_REPORT_JSON/exited 65/$braces}" AUTO_FIX=false
assert_exit 1
assert_stop_marker
assert_stderr_contains "a path-triggered suite failed on ${head:0:7}"
assert_comment_has "$SUITE_LINE"
assert_comment_has "expected {{x}}"

case_begin "post-verification: an unreadable SUITE_REPORT fails with no stop marker (#3980)"
new_case
run_post "$OK_REPORT" SUITE_REPORT='{"verified":true}'
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "the path-triggered suite report is unreadable"

# --- post-verification.sh: a check that failed before verify-acceptance (#4364) ---
CHECKS_JSON=$(jq -c '.source = "acceptance-checks" | .checks[0].command = "cargo nextest -p core" | .checks[0].tests = "core m::one"
  | .summary = "A check failed on abc1234, so the acceptance criteria weren\u0027t checked: cargo nextest -p core."' <<< "$SUITE_REPORT_JSON")
CHECK_LINE="A check failed on this head, so verify-acceptance didn't run"
TABLE='| Check | Result | Commit | Why |
| --- | --- | --- | --- |
| `cargo fmt` | passed | `abc1234` | verify passed it on this commit |'

case_begin "post-verification: a failed check is worded as a check, not as a suite of the base merge (#4364)"
new_case
run_post "$OK_REPORT" SUITE_REPORT="$CHECKS_JSON" CHECKS_REPORT="$TABLE" AUTO_FIX=true
assert_exit 0
assert_marker try_fix
assert_context_contains "A check failed on ${head:0:7}: cargo nextest -p core (failing tests: core m::one)"
assert_comment_has "$CHECK_LINE"
assert_comment_lacks "$SUITE_LINE"
assert_comment_has "### Checks before the verification"
assert_comment_has '| `cargo fmt` | passed | `abc1234` | verify passed it on this commit |'
for v in AUTO_FIX=false AFTER_FIX=true; do
  new_case
  run_post "$OK_REPORT" SUITE_REPORT="$CHECKS_JSON" "$v"
  assert_exit 1
  assert_stop_marker
  after=""
  [ "$v" = AUTO_FIX=false ] || after=" after one fix attempt"
  assert_stderr_contains "a check failed on ${head:0:7}${after}: cargo nextest -p core (failing tests: core m::one); the acceptance criteria weren't checked; PR #7 left open"
done

case_begin "post-verification: a report says which criteria rest on a test that was read, and a test's gap (#4365)"
new_case
run_post "$(report "$(criterion pass "read" "a::tests::holds asserts the state" | jq -c '.proven_by = "test_read"')" \
  "$(criterion pass "ran" "ran it" | jq -c '.proven_by = "own_check" | .test_gap = "a::tests::mocked passes | but stubs\nthe queue <!-- x"')" \
  "$(criterion after_merge "later" "look at main" | jq -c '.proven_by = "none"')")"
assert_exit 0
assert_marker verified
assert_comment_has "| Criterion | Status | Proven by | Evidence |"
assert_comment_has "| --- | --- | --- | --- |"
assert_comment_has "| read | pass | a test it read | a::tests::holds asserts the state |"
assert_comment_has '| ran | pass | its own check | ran it **Test gap:** a::tests::mocked passes \| but stubs the queue &lt;!-- x |'
assert_comment_has "| later | after the merge | — | look at main |"

case_begin "post-verification: a report without proven_by has the table it always had (#4365)"
new_case
run_post "$(report "$(criterion pass)")"
assert_exit 0
assert_comment_has "| Criterion | Status | Evidence |"
assert_comment_has "| criterion pass | pass | evidence pass |"
grep -qxF "| --- | --- | --- |" "$stub/comment" || fail "the table's columns: $(cat "$stub/comment")"
assert_comment_lacks "Proven by"

case_begin "post-verification: a passing report shows both tables, and none for empty values (#4364)"
new_case
run_post "$OK_REPORT" CHECKS_REPORT="$TABLE" DEVICE_REPORT="device table <!-- forged -->"
assert_exit 0
assert_marker verified
assert_comment_has "### Checks before the verification"
assert_comment_has "device table &lt;!-- forged -->"
new_case
run_post "$OK_REPORT" CHECKS_REPORT="" DEVICE_REPORT=
assert_exit 0
assert_comment_lacks "### Checks before the verification"

# --- post-verification.sh: the report from prior_contexts (#4187) ---
# The pending-check wait and its recheck run after verify-acceptance, so prior_output is the
# recheck's FLOW_OUTPUT, not the report.
RECHECK_OUT='{"markers":["pr_ready"],"context":"PR #7 is ready","pr_number":"7","head_sha":"0123456789abcdef0123456789abcdef01234567"}'
# va_contexts REPORT... — prior_contexts with a verify-acceptance entry per report, then the
# wait and the recheck.
va_contexts() {
  printf '%s\n' "$@" | jq -sc --arg recheck "$RECHECK_OUT" '
    [ {step: "check-pr-ready", iteration: 0, context: "pending", markers: ["checks_pending"], structured_output: "{\"markers\":[\"checks_pending\"]}"} ]
    + [ .[] | {step: "verify-acceptance", iteration: 0, context: "VERIFIED", markers: [], structured_output: tojson} ]
    + [ {step: "wait-for-pending-checks", iteration: 0, context: "green", markers: ["checks_green"], structured_output: "{\"markers\":[\"checks_green\"]}"},
        {step: "recheck-after-checks", iteration: 0, context: "ready", markers: ["pr_ready"], structured_output: $recheck} ]'
}

case_begin "post-verification: the recheck's output as PRIOR_OUTPUT is no report on its own (#4187)"
new_case
run_post "$RECHECK_OUT"
assert_exit 1
assert_stderr_contains "verification report unreadable"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: a verified report in PRIOR_CONTEXTS is used, not the recheck's output (#4187)"
new_case
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$(va_contexts "$OK_REPORT")"
assert_exit 0
assert_marker verified
assert_comment_has "01ABC"

case_begin "post-verification: a failed criterion in PRIOR_CONTEXTS refuses (#4187)"
new_case
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$(va_contexts "$BAD_REPORT")" AUTO_FIX=false
assert_exit 1
assert_stop_marker
assert_stderr_contains "verification failed: it does not work"
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: the last verify-acceptance entry wins (#4187)"
new_case
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$(va_contexts "$BAD_REPORT" "$OK_REPORT")"
assert_exit 0
assert_marker verified
new_case
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$(va_contexts "$OK_REPORT" "$BAD_REPORT")" AUTO_FIX=false
assert_exit 1
assert_stderr_contains "verification failed: it does not work"

case_begin "post-verification: the criterion checks wait after verify-acceptance is the report: the waited check is pass with its link (#4521)"
new_case
WAIT_LINK=https://github.com/o/r/actions/runs/9/job/99
NEEDS_CHECK_REPORT='{"verified":true,"issues":[1],"criteria":[{"criterion":"CI passes","status":"needs_check","check":"Pipeline Scripts","proven_by":"none","evidence":"Open the PR checks and see Pipeline Scripts pass."}],"checks":[],"run_ids":[],"summary":"ok"}'
WAITED_REPORT=$(jq -c --arg l "$WAIT_LINK" '.criteria[0] += {status: "pass", proven_by: "own_check", evidence: "`Pipeline Scripts` passed on `0123456`: \($l)."}
  | .checks += [{command: "ci-check-result.sh 0123456 Pipeline Scripts", result: "pass", excerpt: "result=pass", link: $l}]
  | .markers = ["verified"]' <<< "$NEEDS_CHECK_REPORT")
ctx=$(va_contexts "$NEEDS_CHECK_REPORT" | jq -c --arg w "$WAITED_REPORT" '
  (map(.step) | index("verify-acceptance")) as $i
  | .[:$i + 1] + [{step: "wait-for-criterion-checks", iteration: 0, context: "waited", markers: ["verified"], structured_output: $w}] + .[$i + 1:]')
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$ctx"
assert_exit 0
assert_marker verified
assert_comment_has "$WAIT_LINK"
assert_comment_has '| CI passes | pass |'
grep -qF "needs a person" "$stub/comment" && fail "the waited criterion is shown as needing a person: $(cat "$stub/comment")"
# A dry-run wait wrote no report: verify-acceptance's is used, and its needs_check needs a person.
new_case
ctx=$(va_contexts "$NEEDS_CHECK_REPORT" | jq -c '
  (map(.step) | index("verify-acceptance")) as $i
  | .[:$i + 1] + [{step: "wait-for-criterion-checks", iteration: 0, context: "dry", markers: [], structured_output: "{\"markers\":[],\"context\":\"[dry run]\"}"}] + .[$i + 1:]')
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$ctx"
assert_exit 0
assert_comment_has "needs a person"

case_begin "post-verification: a structured_output that is an object is read too (#4187)"
new_case
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$(va_contexts "$OK_REPORT" | jq -c 'map(if .step == "verify-acceptance" then .structured_output |= fromjson else . end)')"
assert_exit 0
assert_marker verified

case_begin "post-verification: an unreadable verify-acceptance entry fails, without a post (#4187)"
new_case
run_post "$OK_REPORT" PRIOR_CONTEXTS="$(va_contexts "$OK_REPORT" | jq -c 'map(if .step == "verify-acceptance" then .structured_output = "not json" else . end)')"
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "verification report unreadable"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "post-verification: no verify-acceptance entry and a failed suite: the suite report is used (#4187)"
new_case
run_post "$RECHECK_OUT" PRIOR_CONTEXTS="$(va_contexts)" SUITE_REPORT="$SUITE_REPORT_JSON" AUTO_FIX=false
assert_exit 1
assert_stop_marker
assert_stderr_contains "a path-triggered suite failed on ${head:0:7}"
assert_comment_has "$SUITE_LINE"

case_begin "post-verification: no usable PRIOR_CONTEXTS keeps PRIOR_OUTPUT (#4187)"
for v in "" 'not json' '{"step":"verify-acceptance"}' "$(va_contexts)"; do
  new_case
  run_post "$OK_REPORT" PRIOR_CONTEXTS="$v"
  assert_exit 0
  assert_marker verified
done

case_begin "post-verification: AFTER_FIX=true, a pass emits verified; incomplete keeps its own refusal (#3876)"
new_case
run_post "$OK_REPORT" AFTER_FIX=true
assert_exit 0
assert_marker verified
new_case
run_post "$INCOMPLETE_REPORT" AFTER_FIX=true
assert_exit 1
assert_stderr_contains "verification incomplete:"

case_begin "post-verification: a bad AUTO_FIX or AFTER_FIX is an error, without a post (#3876)"
for e in AUTO_FIX=yes AFTER_FIX=1; do
  new_case
  run_post "$BAD_REPORT" "$e"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "must be true, false or empty"
  assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
done

# --- acceptance-fix.sh: the one fix after a failed verification (#3876) ---

run_fix() { # STAGE [ENV=VAL...]
  local stage="$1"
  shift
  run_script acceptance-fix.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 GIT_PUSH_RETRY_DELAYS= \
    STAGE="$stage" HEAD_SHA="$head" PR_NUMBER=7 "$@"
}
FIXED_OUT='{"fixed":true,"fixes":[{"criterion":"it works","change":"a.txt: keep the button | off the title"}],"test_changes":[{"file":"ui.test","why":"it assumed the old card height"}],"summary":"Moved the button."}'
# fix_commit [PATH] — what the agent does: one commit on top of the verified head.
fix_commit() { commit_file "$repo" "${1:-a.txt}" fixed "fix: the button"; }
# assert_fix_refused — stopped, nothing pushed, the checkout back on $head and clean.
assert_fix_refused() {
  assert_refused
  assert_nothing_merged
  assert_eq "" "$(git status --porcelain)" "clean tree"
  assert_stderr_contains "nothing was pushed, PR #7 left open"
}

case_begin "acceptance-fix check: a declined fix stops, resets and pushes nothing, for each reason (#3876)"
for reason in needs_person decision not_in_pr unclear; do
  sync_case
  fix_commit # committed anyway: still dropped
  run_fix check PRIOR_OUTPUT="{\"fixed\":false,\"reason\":\"$reason\",\"fixes\":[],\"test_changes\":[],\"summary\":\"the test fails at random\"}"
  assert_fix_refused
  assert_stderr_contains "verification failed; the fixing agent made no fix ($reason): the test fails at random"
done

case_begin "acceptance-fix check: an unreadable report stops and resets (#3876)"
sync_case
fix_commit
run_fix check PRIOR_OUTPUT=
assert_fix_refused
assert_stderr_contains "could not be read"

case_begin "acceptance-fix check: a fix with no commit stops (#3876)"
sync_case
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "reported a fix but made no commit"

case_begin "acceptance-fix check: uncommitted changes stop, and the checkout is cleaned (#3876)"
sync_case
fix_commit
echo x > left.txt
echo y >> shared.txt
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "the fix left uncommitted changes"
# Named, so the list was taken before refuse cleaned the checkout (#4142).
assert_stderr_contains '`left.txt` (untracked)'
assert_stderr_contains '`shared.txt`'
[ ! -e left.txt ] || fail "an untracked file is left"

case_begin "acceptance-fix check: a merge commit stops (#3876)"
sync_case
git checkout -q -b side main && commit_file "$repo" side.txt side "side work" && git checkout -q feature
fix_commit
git merge -q --no-edit side >/dev/null
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "the fix includes a merge commit"

case_begin "acceptance-fix check: a review-pipeline file stops; a person must fix it (#3876)"
sync_case
fix_commit
commit_file "$repo" .conductor/scripts/submit-review.sh "echo x" "fix: the review"
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "the fix changes pipeline or CI files (.conductor/scripts/submit-review.sh); a person must fix it"

case_begin "acceptance-fix check: a file that verifies or merges the PR stops, also one changed back (#3876)"
for f in .conductor/verify-recipe.md .conductor/agents/verify-acceptance.md .conductor/schemas/verify-acceptance.yaml \
  .conductor/scripts/post-verification.sh .conductor/scripts/lib-criteria.sh .conductor/scripts/merge-gate.sh \
  .conductor/scripts/acceptance-fix.sh .conductor/workflows/verify-and-merge.wf .conductor/workflows/prepare-merge.wf \
  .conductor/workflows/merge-prepared.wf .conductor/scripts/record-prepared.sh .conductor/verify.toml \
  .conductor/scripts/lib-path.sh .conductor/scripts/lib-pr-checks.sh .conductor/scripts/lib-ci-rerun.sh .github/workflows/ci.yml; do
  sync_case
  commit_file "$repo" "$f" weaker "fix: $f"
  run_fix check PRIOR_OUTPUT="$FIXED_OUT"
  assert_fix_refused
  assert_stderr_contains "the fix changes pipeline or CI files ($f)"
done
sync_case
commit_file "$repo" .conductor/verify-recipe.md weaker "fix: weaken"
commit_file "$repo" .conductor/verify-recipe.md recipe "fix: restore"
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "(.conductor/verify-recipe.md)"

case_begin "acceptance-fix check: an uncommitted or untracked pipeline file stops and is removed (#3876)"
sync_case
fix_commit
mkdir -p .conductor/scripts
echo 'exit 0' > .conductor/scripts/lib-gh-retry.sh
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "pipeline or CI files (.conductor/scripts/lib-gh-retry.sh)"

case_begin "acceptance-fix check: a rewritten head stops, and says the checkout was not restored (#3876)"
sync_case
echo amended >> shared.txt
git commit -qam "fix: amended" --amend
amended=$(git rev-parse HEAD)
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_refused
assert_stderr_contains "nothing was pushed, PR #7 left open"
assert_eq "$amended" "$(git rev-parse HEAD)" "the checkout is left as it is"
assert_stderr_contains "does not descend from ${head:0:7}"
assert_stderr_contains "the checkout could not be restored to ${head:0:7}"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "acceptance-fix check: an unfinished merge stops and is aborted (#3876)"
sync_case
git checkout -q -b side && commit_file "$repo" a.txt theirs "side work" && git checkout -q feature
fix_commit
git merge -q --no-edit side >/dev/null 2>&1 && fail "the merge did not conflict"
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "the fix left a merge unfinished"
assert_eq "$head" "$(git rev-parse HEAD)" "restored head"
[ ! -f "$(git rev-parse --git-path MERGE_HEAD)" ] || fail "the merge is still in progress"

case_begin "acceptance-fix check: a good fix emits fix_report and pushes nothing (#3876)"
sync_case
fix_commit
fixed=$(git rev-parse HEAD)
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_exit 0
assert_no_markers
assert_jq '.fix_report | fromjson | .fixes[0].criterion == "it works" and .test_changes[0].why == "it assumed the old card height" and .summary == "Moved the button."'
assert_eq "$fixed" "$(git rev-parse HEAD)" "the fix is kept"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "acceptance-fix check: a good fix records fix_head and fix_commits, for a retry that continues it (#4766)"
sync_case
fix_commit
first=$(git rev-parse HEAD)
commit_file "$repo" b.txt more "fix: the second part"
fixed=$(git rev-parse HEAD)
run_fix check PRIOR_OUTPUT="$FIXED_OUT"
assert_exit 0
assert_jq ".fix_head == \"$fixed\""
assert_jq ".fix_commits | fromjson == [{sha: \"$first\", subject: \"fix: the button\"}, {sha: \"$fixed\", subject: \"fix: the second part\"}]"

case_begin "acceptance-fix push: pushes, comments with each fix and test reason, and emits the heads; once (#3876)"
sync_case
fix_commit
commit_file "$repo" b.txt more "fix: a fix-verify commit"
run_fix push FIX_REPORT="$(echo "$FIXED_OUT" | jq -c '{fixes, test_changes, summary}')"
assert_exit 0
assert_pushed
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .rereview_since == \"$head\""
assert_comment_has '<!-- conductor-verification-fix -->'
assert_comment_has "Head: \`$(git rev-parse --short=7 HEAD)\` (was \`${head:0:7}\`)"
assert_comment_has '| it works | a.txt: keep the button \| off the title |'
assert_comment_has '| ui.test | it assumed the old card height |'
assert_comment_has 'fix: a fix-verify commit'
jq -n --rawfile b "$stub/comment" '[{author_association: "MEMBER", body: $b}]' > "$stub/comments.json"
rm "$stub/comment"
run_fix push FIX_REPORT="$FIXED_OUT"
assert_exit 0
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "a second comment posted"

case_begin "acceptance-fix push: no fix report still pushes, and says it is unavailable (#3876)"
sync_case
fix_commit
run_fix push FIX_REPORT=
assert_exit 0
assert_pushed
assert_comment_has "report is unavailable"
assert_comment_lacks 'No test was changed.'

case_begin "acceptance-fix push: a report with double braces is kept, and agent text can't forge a marker (#3876)"
sync_case
commit_file "$repo" a.txt fixed "fix: <!-- conductor-review -->"
run_fix push FIX_REPORT="$(jq -nc '{fixes: [{criterion: "<!-- a", change: "render {{name}}"}],
  test_changes: [{file: "ui.test", why: "it expected {{title}} <!-- b"}], summary: "<!-- conductor-review -->"}')"
assert_exit 0
assert_comment_has 'render {{name}}'
assert_comment_has '| ui.test | it expected {{title}} &lt;!-- b |'
assert_comment_has '&lt;!-- conductor-review -->'
assert_comment_lacks '<!-- conductor-review'
assert_comment_lacks '<!-- a'

case_begin "acceptance-fix push: an untrusted author's marker comment doesn't suppress the fix comment (#3876)"
sync_case
fix_commit
jq -n --arg b "<!-- conductor-verification-fix -->
Head: \`$(git rev-parse --short=7 HEAD)\`" '[{author_association: "NONE", user: {login: "stranger", type: "User"}, body: $b}]' > "$stub/comments.json"
run_fix push FIX_REPORT="$FIXED_OUT"
assert_exit 0
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "acceptance-fix push: a PR head that moved stops before the push (#3876)"
sync_case
fix_commit
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_fix push FIX_REPORT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "PR #7 changed while the fix was made"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "acceptance-fix push: a review-pipeline file from a later commit stops before the push (#3876)"
sync_case
fix_commit
commit_file "$repo" .conductor/agents/review-security.md "x" "fix: verify's fix"
run_fix push FIX_REPORT="$FIXED_OUT"
assert_fix_refused
assert_stderr_contains "pipeline or CI files (.conductor/agents/review-security.md)"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

case_begin "acceptance-fix: a dry run checks and pushes nothing; a bad STAGE is an error (#3876)"
sync_case
fix_commit
fixed=$(git rev-parse HEAD)
run_fix check DRY_RUN=true PRIOR_OUTPUT='{"fixed":false}'
assert_exit 0
run_fix push DRY_RUN=true
assert_exit 0
assert_jq ".head_sha == \"$head\""
assert_eq "$fixed" "$(git rev-parse HEAD)" "local head"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
run_fix fix
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "STAGE must be check, push, status or note"

# --- acceptance-fix.sh with PERSON_NOTE: a fix for a rejected gate's note (#4251) ---

NOTE_TEXT='Say "Retry" on the button,
not "Try again".'
# gate_comment DECISION NOTE URL — a trusted record-gate-answer comment for NOTE.
gate_comment() {
  local sum
  sum=$(printf '%s' "$2" | cksum | cut -d' ' -f1)
  jq -nc --arg b "<!-- conductor-gate-answer run=01RUN decision=$1 note=$sum -->
## verify-and-merge — Rejected at the gate" --arg url "$3" \
    '{author_association: "MEMBER", html_url: $url, body: $b}'
}

case_begin "acceptance-fix note: the marker only for a real note (#4251)"
run_fix note PERSON_NOTE="$NOTE_TEXT"
assert_exit 0
assert_marker fix_from_note
for none in "" "   "; do
  run_fix note PERSON_NOTE="$none"
  assert_exit 0
  assert_no_markers
done
# It reads only the note: no PR or head is needed.
run_script acceptance-fix.sh STAGE=note PERSON_NOTE="$NOTE_TEXT"
assert_exit 0
assert_marker fix_from_note

case_begin "acceptance-fix check with a note: every decline stops with the reason, resets and pushes nothing (#4251)"
for reason in needs_person decision not_in_pr unclear; do
  sync_case
  fix_commit # committed anyway: still dropped
  # A one-failure report: with a note, unclear doesn't go to a person either.
  run_fix check PERSON_NOTE="$NOTE_TEXT" \
    FIRST_VERIFICATION='{"failed_criteria":[{"criterion":"it works","evidence":"no"}],"failed_checks":[],"incomplete_checks":0}' \
    PRIOR_OUTPUT="{\"fixed\":false,\"reason\":\"$reason\",\"fixes\":[],\"test_changes\":[],\"summary\":\"the note asks for a new design\"}"
  assert_fix_refused
  assert_stderr_contains "the fixing agent made no fix for the person's note at human_review ($reason): the note asks for a new design"
  [ ! -f "$stub/comment" ] || fail "a declined fix commented"
done
# A good fix for a note passes the check as any fix does.
sync_case
fix_commit
run_fix check PERSON_NOTE="$NOTE_TEXT" PRIOR_OUTPUT="$FIXED_OUT"
assert_exit 0
assert_no_markers

case_begin "acceptance-fix push with a note: links the gate's comment, quotes the note; once (#4251)"
sync_case
fix_commit
url_old="https://github.com/o/r/pull/7#issuecomment-1"
url="https://github.com/o/r/pull/7#issuecomment-2"
url_other="https://github.com/o/r/pull/7#issuecomment-3"
# The rejection with this note, then a later one with another note, and an untrusted look-alike.
jq -n --argjson a "$(gate_comment rejected "an older note" "$url_old")" --argjson b "$(gate_comment rejected "$NOTE_TEXT" "$url")" \
  --argjson c "$(gate_comment rejected "another note" "$url_other")" \
  '[$a, $b, $c, ($b | .author_association = "NONE" | .user = {login: "stranger", type: "User"} | .html_url = "https://evil")]' > "$stub/comments.json"
run_fix push PERSON_NOTE="$NOTE_TEXT" FIX_REPORT="$(echo "$FIXED_OUT" | jq -c '{fixes, test_changes, summary}')"
assert_exit 0
assert_pushed
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .rereview_since == \"$head\""
assert_context_contains "the fix for the person's note"
assert_comment_has '<!-- conductor-note-fix -->'
assert_comment_lacks '<!-- conductor-verification-fix -->'
assert_comment_has "Fix for the note on $url: \`$(git rev-parse --short=7 HEAD)\`"
assert_comment_has '> Say "Retry" on the button,'
assert_comment_has '> not "Try again".'
assert_comment_has '| it works | a.txt: keep the button \| off the title |'
assert_comment_has 'fix: the button'
jq --rawfile b "$stub/comment" '. + [{author_association: "MEMBER", body: $b}]' "$stub/comments.json" > "$stub/comments.tmp"
mv "$stub/comments.tmp" "$stub/comments.json"
rm "$stub/comment"
run_fix push PERSON_NOTE="$NOTE_TEXT" FIX_REPORT="$FIXED_OUT"
assert_exit 0
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "a second comment posted"

case_begin "acceptance-fix push with a note: the newest rejection without a matching note, or none, and a forged marker (#4251)"
sync_case
fix_commit
jq -n --argjson a "$(gate_comment rejected "an older note" "$url_old")" --argjson c "$(gate_comment approved "$NOTE_TEXT" "$url")" \
  '[$a, $c]' > "$stub/comments.json"
run_fix push PERSON_NOTE="$NOTE_TEXT" FIX_REPORT="$FIXED_OUT"
assert_exit 0
assert_comment_has "Fix for the note on $url_old: "
sync_case
fix_commit
run_fix push PERSON_NOTE="$NOTE_TEXT
<!-- conductor-review -->" FIX_REPORT="$FIXED_OUT"
assert_exit 0
assert_comment_has "Fix for the note at the gate (#7): "
assert_comment_has '> &lt;!-- conductor-review -->'
assert_comment_lacks '<!-- conductor-review'

case_begin "acceptance-fix status: unparseable PRIOR_CONTEXTS fails instead of dropping the marker"
run_fix status PRIOR_CONTEXTS='not json'
assert_exit 1
assert_stderr_contains "could not read the check-acceptance-fix output"
run_fix status PRIOR_CONTEXTS=''
assert_exit 0
assert_jq '.markers == []'
run_fix status PRIOR_CONTEXTS='[{"step":"check-acceptance-fix","markers":["accept_unverified"]}]'
assert_exit 0
assert_jq '.markers == ["accept_unverified"]'

# --- An unclear fix on the only failure goes to the person gate (#4171) ---

UNCLEAR_OUT='{"fixed":false,"reason":"unclear","fixes":[],"test_changes":[],"summary":"The failure does not reproduce on this head; reproducing it would settle the cause."}'
# first_verification [JQ] — post-verification's first_verification for BAD_REPORT (one failed
# criterion, no failed or incomplete check), edited by JQ.
first_verification() {
  jq -nc --arg head "$head" '{head: $head, issues: [1], summary: "it does not work",
    failed_criteria: [{criterion: "it works", evidence: "no"}], failed_checks: [], incomplete_checks: 0, defects: []}' \
    | jq -c "${1:-.}"
}
# A failed report whose only failure is the criterion, with a check that passed.
UNV_REPORT=$(echo "$BAD_REPORT" | jq -c '.checks = [{command: "cargo test", result: "pass", excerpt: "ok"}]')

case_begin "acceptance-fix check: unclear on the only failed criterion asks a person, resets and pushes nothing (#4171)"
for reason in unclear " Unclear "; do
  sync_case
  fix_commit # committed anyway: still dropped
  run_fix check PRIOR_OUTPUT="$(echo "$UNCLEAR_OUT" | jq -c --arg r "$reason" '.reason = $r')" FIRST_VERIFICATION="$(first_verification)"
  assert_exit 0
  assert_no_stop_marker
  assert_marker accept_unverified
  assert_jq '.fix_report == ""'
  assert_jq '.unverified_criterion | fromjson | .criterion == "it works" and .evidence == "no" and (.reason | startswith("The failure does not reproduce"))'
  assert_context_contains "a person is asked at human_review"
  assert_nothing_merged
  assert_eq "" "$(git status --porcelain)" "clean tree"
done

case_begin "acceptance-fix check: unclear with another report, or none, refuses as before (#4171)"
for fv in "$(first_verification '.failed_criteria += [{criterion: "second", evidence: "no"}]')" \
  "$(first_verification '.failed_checks = [{command: "cargo test", excerpt: "1 failed"}]')" \
  "$(first_verification '.incomplete_checks = 1')" \
  "$(first_verification 'del(.incomplete_checks)')" \
  "$(first_verification '.incomplete_checks = "0"')" \
  "$(first_verification '.failed_criteria = []')" \
  "not json" ""; do
  sync_case
  fix_commit
  run_fix check PRIOR_OUTPUT="$UNCLEAR_OUT" FIRST_VERIFICATION="$fv"
  assert_fix_refused
  assert_stderr_contains "verification failed; the fixing agent made no fix (unclear): The failure does not reproduce"
  assert_eq "" "$(flow_output)" "flow output"
done
sync_case
run_fix check PRIOR_OUTPUT="$UNCLEAR_OUT"
assert_fix_refused
assert_stderr_contains "the fixing agent made no fix (unclear)"

case_begin "acceptance-fix check: the other reasons, and no reason, still refuse with a one-failure report (#4171)"
for reason in needs_person decision not_in_pr; do
  sync_case
  fix_commit
  run_fix check PRIOR_OUTPUT="$(echo "$UNCLEAR_OUT" | jq -c --arg r "$reason" '.reason = $r')" FIRST_VERIFICATION="$(first_verification)"
  assert_fix_refused
  assert_stderr_contains "the fixing agent made no fix ($reason)"
  assert_eq "" "$(flow_output)" "flow output"
done
sync_case
run_fix check PRIOR_OUTPUT="$(echo "$UNCLEAR_OUT" | jq -c 'del(.reason)')" FIRST_VERIFICATION="$(first_verification)"
assert_fix_refused
assert_eq "" "$(flow_output)" "flow output"

case_begin "acceptance-fix check: unclear refuses when the checkout can't be restored (#4171)"
sync_case
echo amended >> shared.txt
git commit -qam "fix: amended" --amend
amended=$(git rev-parse HEAD)
run_fix check PRIOR_OUTPUT="$UNCLEAR_OUT" FIRST_VERIFICATION="$(first_verification)"
assert_refused
assert_stderr_contains "the fixing agent made no fix (unclear)"
assert_stderr_contains "the checkout could not be restored to ${head:0:7}"
assert_eq "$amended" "$(git rev-parse HEAD)" "the checkout is left as it is"
assert_eq "" "$(flow_output)" "flow output"

case_begin "post-verification: try_fix's first_verification counts the incomplete checks (#4171)"
new_case
run_post "$(echo "$BAD_REPORT" | jq -c '.checks = [{command: "a", result: "pass", excerpt: "ok"}, {command: "b", result: "Incomplete", excerpt: "cut"}]')" AUTO_FIX=true
assert_exit 0
assert_marker try_fix
assert_jq '.first_verification | fromjson | .incomplete_checks == 1'
new_case
run_post "$BAD_REPORT" AUTO_FIX=true
assert_exit 0
assert_jq '.first_verification | fromjson | .incomplete_checks == 0'

CARRY_LINE='1 criterion accepted unverified at human_review carries over.'
case_begin "post-verification: after a conflicting base merge, a criterion accepted unverified carries over (#4171)"
new_case
run_post "$UNV_REPORT" SHOWN_CRITERIA='["It works."]' ACCEPTED_UNVERIFIED='["It works."]'
assert_exit 0
assert_no_stop_marker
assert_marker verified
assert_comment_has "$CARRY_LINE"
assert_comment_has 'Verdict: `fail`'
# A criterion that needs a person and wasn't shown still refuses.
new_case
run_post "$(echo "$UNV_REPORT" | jq -c --argjson np "$(criterion needs_person "on a phone")" '.criteria += [$np]')" \
  SHOWN_CRITERIA='["it works"]' ACCEPTED_UNVERIFIED='["it works"]'
assert_exit 1
assert_stop_marker
assert_stderr_contains "had not been shown at human_review"

case_begin "post-verification: any other failure after the base merge still refuses (#4171)"
for r in "$(echo "$UNV_REPORT" | jq -c --argjson c "$(criterion fail "second")" '.criteria += [$c]')" \
  "$(echo "$UNV_REPORT" | jq -c '.checks[0].result = "fail"')" \
  "$(echo "$UNV_REPORT" | jq -c '.checks += [{command: "b", result: "incomplete", excerpt: "cut"}]')" \
  "$(echo "$UNV_REPORT" | jq -c '.criteria[0].criterion = "it works on a phone"')"; do
  new_case
  run_post "$r" SHOWN_CRITERIA='["it works"]' ACCEPTED_UNVERIFIED='["it works"]'
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "verification failed: it does not work; PR #7 left open"
  assert_comment_lacks "accepted unverified"
done
new_case
run_post "$OK_REPORT" SUITE_REPORT="$SUITE_REPORT_JSON" SHOWN_CRITERIA='[]' ACCEPTED_UNVERIFIED='["it works"]'
assert_exit 1
assert_stop_marker
assert_stderr_contains "a path-triggered suite failed"
# Without SHOWN_CRITERIA (the first check), or with nothing accepted, it refuses as before.
refused_as_before() { # [ENV=VAL...]
  new_case
  run_post "$UNV_REPORT" "$@"
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "verification failed: it does not work; PR #7 left open"
  assert_comment_lacks "accepted unverified"
}
refused_as_before ACCEPTED_UNVERIFIED='["it works"]'
refused_as_before SHOWN_CRITERIA='[]' ACCEPTED_UNVERIFIED=
refused_as_before SHOWN_CRITERIA='[]' ACCEPTED_UNVERIFIED='[]'
refused_as_before SHOWN_CRITERIA='[]'

case_begin "post-verification: an unreadable ACCEPTED_UNVERIFIED is an error, with nothing posted (#4171)"
for v in "not json" '{"a":1}' '[1]' '"it works"'; do
  new_case
  run_post "$UNV_REPORT" SHOWN_CRITERIA='[]' ACCEPTED_UNVERIFIED="$v"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "could not read the criteria accepted unverified at human_review; nothing was merged"
  assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
done

# unverified_contexts REPORT [JQ] — prior_contexts on the path where the fix agent declined
# unclear: verify-acceptance with REPORT, post-verification's try_fix, the agent, then
# check-acceptance-fix's accept_unverified for "It works." (a crit_key match for "it works")
# and the child workflow's own entry, edited by JQ.
unverified_contexts() {
  local fix
  fix=$(jq -nc '{markers: ["accept_unverified"], context: "c", fix_report: "",
    unverified_criterion: ({criterion: "It works.", evidence: "cut short", reason: "the failure does not reproduce"} | tojson)}')
  jq -nc --arg r "$1" --arg fix "$fix" --arg agent "$UNCLEAR_OUT" '
    [ {step: "check-pr-ready", iteration: 0, context: "ready", markers: ["pr_ready"], structured_output: null},
      {step: "verify-acceptance", iteration: 0, context: "FAILED", markers: [], structured_output: $r},
      {step: "post-verification", iteration: 0, context: "posted", markers: ["try_fix"], structured_output: null},
      {step: "fix-acceptance", iteration: 0, context: "no fix", markers: ["no_fix"], structured_output: $agent},
      {step: "check-acceptance-fix", iteration: 0, context: "c", markers: ["accept_unverified"], structured_output: $fix},
      {step: "fix-failed-verification", iteration: 0, context: "c", markers: [], structured_output: null} ]' \
    | jq -c "${2:-.}"
}

case_begin "merge-gate: an unverified criterion the fix agent couldn't show asks, with the evidence and the reason (#4171)"
run_gate "$(unverified_contexts "$UNV_REPORT")"
assert_exit 0
assert_marker ask_person
assert_jq '.asked_person == "true" and .asked_sign_off == "false"'
assert_jq '(.accepted_unverified | fromjson) == ["it works"] and (.shown_criteria | fromjson) == ["it works"]'
assert_prompt_has "PR #7 passed its checks, but the fixing agent couldn't show whether this criterion holds:"
assert_prompt_has "**Criterion:** it works"
assert_prompt_has "**Verifier's evidence:** no"
assert_prompt_has "**Why the fix agent stopped:** the failure does not reproduce"
assert_prompt_has "**Approve** accepts it unverified, which is recorded on the PR, and squash-merges."
assert_prompt_has "**Reject** to leave the PR open"
assert_prompt_lacks "Decisions"
assert_context_contains "1 criterion could not be shown either way"
# The same with confirm: the criterion's prompt, not the plain one.
run_gate "$(unverified_contexts "$UNV_REPORT")" CONFIRM=true
assert_exit 0
assert_prompt_has "**Criterion:** it works"
# No checks at all is no failed check.
run_gate "$(unverified_contexts "$BAD_REPORT")"
assert_exit 0
assert_marker ask_person

case_begin "merge-gate: the unverified criterion and one that needs a person share one prompt (#4171)"
run_gate "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c --argjson np "$(criterion needs_person "on a phone" "open it")" '.criteria += [$np]')")"
assert_exit 0
assert_marker ask_person
assert_prompt_has "**Why the fix agent stopped:**"
assert_prompt_has "1 acceptance criterion needs a person to check before the merge:"
assert_prompt_has "1. **Criterion:** on a phone"
assert_jq '(.shown_criteria | fromjson) == ["on a phone", "it works"] and (.accepted_unverified | fromjson) == ["it works"]'
assert_eq "1" "$(gate_prompt | grep -c '^\*\*Approve\*\* to squash-merge')" "closing lines"
assert_context_contains "1 criterion could not be shown either way, and 1 criterion needs a check"

case_begin "merge-gate: an unverified report of any other shape fails as before (#4171)"
for ctx in "$(unverified_contexts "$UNV_REPORT" 'del(.[4])')" \
  "$(unverified_contexts "$UNV_REPORT" '. + [.[1]]')" \
  "$(unverified_contexts "$UNV_REPORT" '.[4].markers = []')" \
  "$(unverified_contexts "$UNV_REPORT" '.[4].structured_output = "{\"markers\":[\"accept_unverified\"],\"unverified_criterion\":\"not json\"}"')" \
  "$(unverified_contexts "$UNV_REPORT" '.[4].structured_output = null')" \
  "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c '.criteria[0].criterion = "something else"')")" \
  "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c --argjson c "$(criterion fail "second")" '.criteria += [$c]')")" \
  "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c '.checks[0].result = "fail"')")" \
  "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c '.checks[0].result = "incomplete"')")" \
  "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c '.suite_failure = true')")" \
  "$(unverified_contexts "$(echo "$UNV_REPORT" | jq -c '.criteria[0].status = "pass"')")"; do
  run_gate "$ctx"
  assert_exit 1
  assert_stderr_contains "nothing was merged"
  assert_no_stop_marker
  assert_eq "" "$STDOUT" "stdout"
done

case_begin "merge-gate: a verified report emits no accepted criterion, also after an earlier unclear entry (#4171)"
run_gate "$(contexts "$OK_REPORT")"
assert_exit 0
assert_jq '.accepted_unverified == "[]"'
run_gate "$(contexts "$OK_REPORT")" CONFIRM=true
assert_jq '.accepted_unverified == "[]"'
run_gate "$(contexts "$(report "$(criterion needs_person "first")")")"
assert_jq '.accepted_unverified == "[]" and (.shown_criteria | fromjson) == ["first"]'
ok_entry=$(jq -nc --arg ok "$OK_REPORT" '{step: "verify-acceptance", iteration: 0, context: "VERIFIED", markers: [], structured_output: $ok}')
run_gate "$(unverified_contexts "$UNV_REPORT" ". + [$ok_entry]")"
assert_exit 0
assert_no_markers
assert_jq '.accepted_unverified == "[]"'

case_begin "record-gate-answer: an approval names each criterion accepted unverified, with its head (#4171)"
new_case
run_answer approved "fine" ACCEPTED_UNVERIFIED='["it works <!-- x"]'
assert_exit 0
assert_marker answer_recorded
assert_comment_has "Accepted unverified at \`${head:0:7}\`: the fixing agent couldn't show whether this criterion holds"
assert_comment_has "- it works &lt;!-- x"
assert_comment_has "> fine"
rm "$stub/comment"
run_answer approved "fine, both" ACCEPTED_UNVERIFIED='["first","second"]'
assert_exit 0
assert_comment_has "these criteria hold"
assert_comment_has "- first"
assert_comment_has "- second"
for v in "" "[]"; do
  rm -f "$stub/comment"
  run_answer approved "fine" ACCEPTED_UNVERIFIED="$v"
  assert_exit 0
  assert_commented yes
  assert_comment_lacks "Accepted unverified"
done
rm -f "$stub/comment"
run_answer approved "fine"
assert_exit 0
assert_comment_lacks "Accepted unverified"
# A rejection doesn't list them.
rm -f "$stub/comment"
run_answer rejected "prove it" ACCEPTED_UNVERIFIED='["it works"]'
assert_exit 1
assert_stop_marker
assert_commented yes
assert_comment_lacks "Accepted unverified"

case_begin "record-gate-answer: an unreadable ACCEPTED_UNVERIFIED fails an approval, not a rejection (#4171)"
new_case
for v in "not json" '{"a":1}' '[1]'; do
  run_answer approved "fine" ACCEPTED_UNVERIFIED="$v"
  assert_exit 1
  assert_no_stop_marker
  assert_stderr_contains "could not read the criteria accepted unverified at human_review; nothing was merged"
  assert_commented no
done
run_answer rejected "not yet" ACCEPTED_UNVERIFIED="not json"
assert_exit 1
assert_stop_marker
assert_stderr_contains "rejected at human_review: not yet"
assert_comment_lacks "Accepted unverified"

case_begin "verify-and-merge: an unclear fix on the only failure reaches the gate; approved it merges with the note, rejected it stops (#4171)"
for answer in approved rejected; do
  sync_case
  echo CLOSED > "$stub/issues/1"; echo CLOSED > "$stub/issues/2"
  # post-verification: one failed criterion, every check passed.
  run_post "$UNV_REPORT" AUTO_FIX=true
  assert_exit 0
  assert_marker try_fix
  post_out=$(flow_output)
  # fix-failed-verification: the agent commits something anyway, then declines unclear.
  fix_commit
  run_fix check PRIOR_OUTPUT="$UNCLEAR_OUT" FIRST_VERIFICATION="$(jq -r '.first_verification' <<< "$post_out")"
  assert_exit 0
  assert_no_stop_marker
  assert_marker accept_unverified
  assert_nothing_merged
  fix_out=$(flow_output)
  # merge-gate, with the run's prior_contexts so far.
  ctx=$(jq -nc --arg r "$UNV_REPORT" --arg post "$post_out" --arg agent "$UNCLEAR_OUT" --arg fix "$fix_out" '
    [ {step: "check-pr-ready", iteration: 0, context: "ready", markers: ["pr_ready"], structured_output: null},
      {step: "verify-acceptance", iteration: 0, context: "FAILED", markers: [], structured_output: $r},
      ($post | fromjson | {step: "post-verification", iteration: 0, context, markers, structured_output: $post}),
      {step: "fix-acceptance", iteration: 0, context: "no fix", markers: ["no_fix"], structured_output: $agent},
      ($fix | fromjson | {step: "check-acceptance-fix", iteration: 0, context, markers, structured_output: $fix}),
      ($fix | fromjson | {step: "fix-failed-verification", iteration: 0, context, markers: [], structured_output: null}) ]')
  run_gate "$ctx" HEAD_SHA="$head"
  assert_exit 0
  assert_no_stop_marker
  assert_marker ask_person
  assert_prompt_has "**Criterion:** it works"
  assert_prompt_has "**Why the fix agent stopped:** The failure does not reproduce on this head"
  assert_prompt_lacks "Decisions"
  gate_out=$(flow_output)
  # human_review, then record-gate-answer and squash-merge.
  rm -f "$stub/comment"
  if [ "$answer" = approved ]; then
    run_answer approved "" ACCEPTED_UNVERIFIED="$(jq -r '.accepted_unverified' <<< "$gate_out")" ASKED_SIGN_OFF="$(jq -r '.asked_sign_off' <<< "$gate_out")"
    assert_exit 0
    assert_marker answer_recorded
    assert_comment_has "Accepted unverified at \`${head:0:7}\`"
    assert_comment_has "- it works"
    run_merge
    assert_exit 0
    assert_marker merged
    assert_eq "yes" "$(grep -q -- "--match-head-commit $head" "$stub/merge" && echo yes || echo no)" "merged at the verified head"
  else
    run_answer rejected "prove it first" ACCEPTED_UNVERIFIED="$(jq -r '.accepted_unverified' <<< "$gate_out")" ASKED_SIGN_OFF="$(jq -r '.asked_sign_off' <<< "$gate_out")"
    assert_refused
    assert_stderr_contains "rejected at human_review: prove it first"
    assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merged"
  fi
done

case_begin "no stop reason, gate text or fix brief suggests a hand-written ## Decisions section (#4171)"
for s in acceptance-fix.sh post-verification.sh merge-gate.sh record-gate-answer.sh; do
  if grep -q 'Decisions' "$SCRIPTS/$s"; then fail "$s mentions Decisions"; fi
done
brief="$REPO_ROOT/.conductor/agents/fix-acceptance.md"
grep -qF 'Never suggest writing, editing or deferring anything under a `## Decisions` section' "$brief" \
  || fail "the fix-acceptance brief doesn't say never to suggest a ## Decisions section"
grep -qF 'never advise writing or editing a `## Decisions` section' "$REPO_ROOT/.conductor/agents/verify-acceptance.md" \
  || fail "the verify-acceptance brief doesn't say never to advise a ## Decisions section"

finish

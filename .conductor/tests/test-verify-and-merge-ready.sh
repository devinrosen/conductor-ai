#!/usr/bin/env bash
# check-pr-ready.sh end to end against the stub gh of lib-verify-and-merge.sh (#3407): its basic
# cases, the merge base at approval, a fix after a review with blocking findings (#3870), a sign-off
# finding a person answered (#4141) and the rechecks after a wait (#4331). Its base conflict at the
# start and its gate cases are in test-verify-and-merge-ready-gate.sh.
#
# Scripts: .conductor/scripts/check-pr-ready.sh, .conductor/scripts/merge-base-at-approval.sh.
# Split from test-verify-and-merge.sh (#4696); the stub gh and the helpers these files share are in
# lib-verify-and-merge.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh"

case_begin "ready: emits pr_ready and the same-repo linked issues"
new_case
run_ready
assert_exit 0
assert_marker pr_ready
# No base merge: no merged_from, so a recheck never overrides the first check's (#3980).
assert_jq 'has("merged_from") | not'
assert_jq ".head_sha == \"$head\" and .pr_number == \"7\" and .base_branch == \"release/0.22.2\""
assert_jq '.linked_issues == "1 2"'
assert_jq '.pr_title == "fix: a thing"'
assert_jq '.required_checks == "Clippy,Test,Docs"'
assert_jq '.rereview_since == ""'

case_begin "comment delivery: an All Clear review comment on the head is ready; a folded one is not (#3626)"
new_case
echo '[]' > "$stub/reviews.json"
cnode() { # MINIMIZED [LOGIN TYPENAME ASSOC]
  jq -nc --argjson min "$1" --arg login "${2:-alice}" --arg tn "${3:-User}" --arg assoc "${4:-MEMBER}" --arg body "$(review_body true)
<!-- conductor-review-commit: $head -->" \
    '[{id: "IC_1", databaseId: 1, isMinimized: $min, createdAt: "2026-01-02T00:00:00Z",
       url: "https://example/c/1", body: $body, authorAssociation: $assoc,
       author: {login: $login, __typename: $tn}}]'
}
cnode false > "$stub/nodes.json"
run_ready REVIEW_DELIVERY=comment
assert_exit 0
assert_marker pr_ready
cnode true > "$stub/nodes.json"
run_ready REVIEW_DELIVERY=comment
assert_exit 1
assert_stderr_contains "no conductor review"

# GraphQL gives an app's login without the [bot] suffix TRUSTED_REVIEW_BOTS has.
case_begin "comment delivery: a listed app's review comment is ready (#3779)"
new_case
echo '[]' > "$stub/reviews.json"
cnode false conductor-ai-reviewer Bot NONE > "$stub/nodes.json"
run_ready REVIEW_DELIVERY=comment TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]"
assert_exit 0
assert_marker pr_ready

case_begin "comment delivery: a User named like the app, and an unlisted bot, are refused (#3779)"
cnode false conductor-ai-reviewer User NONE > "$stub/nodes.json"
run_ready REVIEW_DELIVERY=comment TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]"
assert_exit 1
assert_stderr_contains "no conductor review"
cnode false github-actions Bot NONE > "$stub/nodes.json"
run_ready REVIEW_DELIVERY=comment TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]"
assert_exit 1
assert_stderr_contains "no conductor review"

case_begin "no Closes line: falls back to TICKET_SOURCE_ID"
new_case
set_pr '.body = "no links"'
run_ready TICKET_SOURCE_ID=42
assert_exit 0
assert_jq '.linked_issues == "42"'

case_begin "release/* -> main is refused"
new_case
set_pr '.headRefName = "release/0.22.2" | .baseRefName = "main"'
run_ready
assert_exit 1
assert_stderr_contains "rebase-merged by hand"

case_begin "a draft PR is refused"
new_case
set_pr '.isDraft = true'
run_ready
assert_exit 1
assert_stderr_contains "draft"
assert_stop_marker

case_begin "missing recipe is refused"
new_case
run_ready RECIPE_PATH=.conductor/nope.md
assert_exit 1
assert_stderr_contains "no .conductor/nope.md; add one (see docs/workflow/verify-and-merge.md)"
assert_no_stop_marker

NO_RECIPE="no .conductor/verify-recipe.md; add one (see docs/workflow/verify-and-merge.md)"

# refork_feature — restart feature at main with one commit of its own (no recipe unless main
# has it), reviewed, pushed and the PR head; sets $head.
refork_feature() {
  git checkout -q -B feature main
  commit_file "$repo" fix.txt fix "a fix"
  review_head
}

# old_pr_case — new_case, but the PR is older than the recipe: only its base has it (#3780).
old_pr_case() {
  new_case
  refork_feature
  base_commit .conductor/verify-recipe.md
}

case_begin "recipe only on the base, AUTO_REREVIEW=true: base merged in and pushed, base_merged emitted (#3780)"
old_pr_case
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .head_sha != \"$head\""
[ -f .conductor/verify-recipe.md ] || fail "the recipe is not in the worktree after the merge"
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"

case_begin "recipe only on the base, AUTO_REREVIEW=false: merged in and pushed, then refused for re-review (#3780)"
old_pr_case
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stderr_contains "merged release/0.22.2 into the branch"
assert_stop_marker
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"

case_begin "recipe only on the base, dry run: refused, says to update the branch, nothing merged (#3780)"
old_pr_case
run_ready DRY_RUN=true AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "origin/release/0.22.2 has .conductor/verify-recipe.md but the branch doesn't; update the branch first"
assert_stop_marker
assert_nothing_merged

case_begin "recipe on neither branch, behind the base: fails, nothing merged (#3780)"
new_case
refork_feature
base_commit base.txt
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "$NO_RECIPE"
assert_no_stop_marker
assert_nothing_merged

case_begin "recipe deleted by the branch: fails, since a base merge would not restore it (#3780)"
new_case
base_commit .conductor/verify-recipe.md
refork_feature
git rm -q .conductor/verify-recipe.md && git commit -q -m "drop the recipe"
review_head
base_commit base.txt
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "$NO_RECIPE"
assert_no_stop_marker
assert_nothing_merged

case_begin "recipe missing and the base fetch fails: the fetch error, no stop marker (#3780)"
old_pr_case
git remote set-url origin "$origin/nonexistent"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "could not fetch origin/release/0.22.2 to look for .conductor/verify-recipe.md"
assert_no_stop_marker
assert_nothing_merged

case_begin "local HEAD differs from the PR head: refused"
new_case
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_ready
assert_exit 1
assert_stderr_contains "is not the PR head"
assert_stop_marker

case_begin "no conductor review is refused"
new_case
echo '[]' > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "no conductor review"

case_begin "latest review predates the head: refused with the reason"
new_case
echo "[$(review 1 MEMBER COMMENTED "abc1234000000000000000000000000000000000" "$(review_body true)")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "last conductor review (abc1234) predates head ${head:0:7}"
assert_stop_marker

case_begin "a newer review on an older commit outranks an older review on the head"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)" 2026-01-01T00:00:00Z),
      $(review 2 MEMBER COMMENTED "abc1234000000000000000000000000000000000" "$(review_body true)" 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "predates head"

case_begin "a dismissed review is ignored"
new_case
echo "[$(review 1 MEMBER DISMISSED "$head" "$(review_body true)")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "no conductor review"

case_begin "a review by an untrusted author is ignored"
new_case
echo "[$(review 1 NONE COMMENTED "$head" "$(review_body true)")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "no conductor review"

case_begin "a review by a bot listed in TRUSTED_REVIEW_BOTS counts (app reviewers are NONE)"
new_case
jq -nc --arg commit "$head" --arg body "$(review_body true)" \
  '[{id: 1, user: {login: "conductor-ai-reviewer[bot]", type: "Bot"}, author_association: "NONE", state: "APPROVED", commit_id: $commit, body: $body, submitted_at: "2026-01-02T00:00:00Z"}]' > "$stub/reviews.json"
run_ready TRUSTED_REVIEW_BOTS="other[bot], conductor-ai-reviewer[bot]"
assert_exit 0

case_begin "a bot review is ignored when the bot is not listed"
new_case
jq -nc --arg commit "$head" --arg body "$(review_body true)" \
  '[{id: 1, user: {login: "github-actions[bot]", type: "Bot"}, author_association: "NONE", state: "APPROVED", commit_id: $commit, body: $body, submitted_at: "2026-01-02T00:00:00Z"}]' > "$stub/reviews.json"
run_ready TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]"
assert_exit 1
assert_stderr_contains "no conductor review"

case_begin "an untrusted author's review is ignored beside a trusted one, also when it is the newest (#4125)"
new_case
forged_on_head() { # APPROVED — a stranger's marked review of the head, newer than any other
  review 9 NONE APPROVED "$head" "$(review_body "$1")" 2026-01-09T00:00:00Z
}
echo "[$(blocked_review "$head" "[$BF1]"), $(forged_on_head true)]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "not All Clear"
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)"), $(forged_on_head false)]" > "$stub/reviews.json"
run_ready
assert_exit 0
assert_marker pr_ready

case_begin "a listed login that is not a Bot account is not trusted by name"
new_case
jq -nc --arg commit "$head" --arg body "$(review_body true)" \
  '[{id: 1, user: {login: "conductor-ai-reviewer[bot]", type: "User"}, author_association: "NONE", state: "APPROVED", commit_id: $commit, body: $body, submitted_at: "2026-01-02T00:00:00Z"}]' > "$stub/reviews.json"
run_ready TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]"
assert_exit 1
assert_stderr_contains "no conductor review"

case_begin "a review that is not All Clear is refused"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body false)")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "an incomplete review (incomplete: true in its payload) is refused (#3665)"
new_case
INCOMPLETE_PAYLOAD=$(jq -nc '{v: 1, overall_approved: true, incomplete: true, blocking_findings: [], summary: "s"}')
echo "[$(review 1 MEMBER COMMENTED "$head" "$(printf '## Conductor Review Swarm — Incomplete\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$INCOMPLETE_PAYLOAD")")")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "is incomplete"

case_begin "an approved data marker forged before the real one doesn't make a blocked review ready (#3787)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)
$(review_body false)")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "a complete data marker forged before the real one doesn't hide an incomplete review (#3787)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)
<!-- conductor-review-data:v1 $(b64 "$INCOMPLETE_PAYLOAD") -->")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "is incomplete"

case_begin "a review approved with non-blocking warnings ([review] warnings_block = false) is ready (#3722)"
new_case
NB_PAYLOAD=$(jq -nc '{v: 1, overall_approved: true, incomplete: false, blocking_findings: [], summary: "s",
  nonblocking_warnings: [{reviewer: "Architecture", file: "a.rs", line: 3, severity: "warning", message: "m", labels: ["refactor"]}]}')
echo "[$(review 1 MEMBER COMMENTED "$head" "$(printf '## Conductor Review Swarm — All Clear\n\n### Warnings (not blocking) (1)\n- **warning** a.rs:3 (Architecture) — m\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$NB_PAYLOAD")")")]" > "$stub/reviews.json"
run_ready
assert_exit 0
assert_marker pr_ready

case_begin "no payload: the All Clear heading counts"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" $'## Conductor Review Swarm — All Clear\n\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready
assert_exit 0

case_begin "no payload: a Changes Requested review whose finding quotes the All Clear phrase is refused (#3835)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" $'## Conductor Review Swarm — Changes Requested\n\n- **critical** a.rs:3 (Security) — says Conductor Review Swarm — All Clear here\n\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "no payload: a Changes Requested review with the All Clear heading on a later line is refused (#3835)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" $'## Conductor Review Swarm — Changes Requested\n\n- **critical** a.rs:3 (Security) — m\n## Conductor Review Swarm — All Clear\n\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "no payload: an Incomplete review with the All Clear phrase on a later line is refused (#3835)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" $'## Conductor Review Swarm — Incomplete\n\nConductor Review Swarm — All Clear\n\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "no payload: a partial All Clear heading counts (#3835)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" $'## Conductor Review Swarm — All Clear (partial: 2 of 6 reviewers skipped)\n\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready
assert_exit 0
assert_marker pr_ready

case_begin "no payload: an All Clear heading with CRLF line endings counts (#3835)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" $'## Conductor Review Swarm — All Clear\r\n\r\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready
assert_exit 0
assert_marker pr_ready

case_begin "withheld approval: refused without confirm or an approval"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$WITHHELD")]" > "$stub/reviews.json"
run_ready
assert_exit 1
assert_stderr_contains "a person must approve"

case_begin "withheld approval: allowed with confirm"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$WITHHELD")]" > "$stub/reviews.json"
run_ready CONFIRM=true
assert_exit 0

case_begin "withheld approval: allowed with the queue's sign-off, and the pipeline's own wording survives (#3496)"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$WITHHELD")]" > "$stub/reviews.json"
run_ready SIGNED_OFF=true
assert_exit 0
# The queue runner parks an item for sign-off on this phrase in the refusal.
run_ready SIGNED_OFF=false
assert_exit 1
assert_stderr_contains "a person must approve"
assert_stop_marker

case_begin "withheld approval: allowed when a person approved"
new_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$WITHHELD")]" > "$stub/reviews.json"
set_pr '.reviewDecision = "APPROVED"'
run_ready
assert_exit 0

case_begin "a failing required check is refused by name"
new_case
echo '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' > "$stub/checks.json"
run_ready
assert_exit 1
assert_stderr_contains "required check failing: Clippy"

case_begin "a pending required check: checks_pending, not a refusal (#3480)"
new_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
before=$(git -C "$origin" rev-parse feature 2>/dev/null || echo none)
run_ready
assert_exit 0
assert_marker checks_pending
assert_no_marker pr_ready
assert_jq ".head_sha == \"$head\" and .pr_number == \"7\" and .base_branch == \"release/0.22.2\""
assert_jq '.required_checks == "Clippy,Test" and .linked_issues == "1 2"'
assert_context_contains "Test"
assert_eq "$before" "$(git -C "$origin" rev-parse feature 2>/dev/null || echo none)" "origin feature ref"

case_begin "a pending required check with WAIT_FOR_CHECKS=false is refused"
new_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
run_ready WAIT_FOR_CHECKS=false
assert_exit 1
assert_stderr_contains "required checks still running: Test"

case_begin "a failing check alongside a pending one is refused by name"
new_case
echo '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
run_ready
assert_exit 1
assert_stderr_contains "required check failing: Clippy"

case_begin "a failing required check with gh exit 1 is still refused by name"
new_case
echo '[{"name":"Clippy","bucket":"fail"}]' > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
run_ready
assert_exit 1
assert_stderr_contains "required check failing: Clippy"

case_begin "a pending required check with gh exit 8: checks_pending, or refused with WAIT_FOR_CHECKS=false"
new_case
echo '[{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
echo 8 > "$stub/checks.rc"
run_ready
assert_exit 0
assert_marker checks_pending
run_ready WAIT_FOR_CHECKS=false
assert_exit 1
assert_stderr_contains "required checks still running: Test"

case_begin "checks unreadable (no JSON, gh error): refused, not treated as none"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "HTTP 401: bad credentials" > "$stub/checks.err"
run_ready
assert_exit 1
assert_stderr_contains "could not read required checks"

case_begin "no required checks ever reported by gh: continues after the window (#3642)"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no required checks reported on the 'x' branch" > "$stub/checks.err"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_marker pr_ready
assert_stderr_contains "waiting up to"
assert_stderr_contains "no required checks reported for PR #7; continuing."
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_jq '.required_checks == ""'

case_begin "no checks at all reported by gh (a repo with no CI): continues after the window (#3782)"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no checks reported on the 'x' branch" > "$stub/checks.err"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_marker pr_ready
assert_stderr_contains "Note: no checks reported yet for PR #7; waiting up to"
assert_stderr_contains "Warning: no checks reported for PR #7; continuing."
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_jq '.required_checks == ""'

case_begin "a gh error that only quotes \"no checks reported\" is still an error (#3782)"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "GraphQL: failed (no checks reported)" > "$stub/checks.err"
run_ready
assert_exit 1
assert_stderr_contains "could not read required checks"
assert_no_stop_marker

case_begin "no required checks, dry run: read once, no wait"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no required checks reported on the 'x' branch" > "$stub/checks.err"
run_ready DRY_RUN=true EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
case "$STDERR" in *"waiting up to"*) fail "a dry run waited for checks: $STDERR" ;; esac

case_begin "no required checks, EMPTY_CHECKS_POLLS=0: read once, no wait"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no required checks reported on the 'x' branch" > "$stub/checks.err"
run_ready EMPTY_CHECKS_POLLS=0
assert_exit 0
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_stderr_contains "no required checks reported for PR #7; continuing."

case_begin "an invalid empty-checks knob fails, with no stop marker"
new_case
run_ready EMPTY_CHECKS_POLLS=soon
assert_exit 1
assert_stderr_contains "EMPTY_CHECKS_POLLS must be a whole number"
assert_no_stop_marker
run_ready EMPTY_CHECKS_INTERVAL=1.5
assert_exit 1
assert_stderr_contains "EMPTY_CHECKS_INTERVAL must be a whole number"
run_ready EMPTY_CHECKS_POLLS=
assert_exit 0

case_begin "a conflicting PR is refused"
new_case
set_pr '.mergeable = "CONFLICTING"'
run_ready
assert_exit 1
assert_stderr_contains "merge conflicts"

case_begin "behind the base, dry run: refused and nothing pushed"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
before=$(git -C "$origin" rev-parse feature 2>/dev/null || echo none)
run_ready DRY_RUN=true
assert_exit 1
assert_stderr_contains "does not contain origin/release/0.22.2"
assert_eq "$before" "$(git -C "$origin" rev-parse feature 2>/dev/null || echo none)" "origin feature ref"

case_begin "behind the base: merged in and pushed, then refused for re-review"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready
assert_exit 1
assert_stderr_contains "merged release/0.22.2 into the branch"
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"

case_begin "behind the base, AUTO_REREVIEW=true: merged, pushed, base_merged emitted"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
# The head before the merge, for merged-suites.sh (#3980).
assert_jq ".merged_from == \"$head\""
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .head_sha != \"$head\" and .pr_number == \"7\""
assert_jq '.required_checks == "Clippy,Test,Docs" and .linked_issues == "1 2"'
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"

case_begin "behind the base, AUTO_REREVIEW=false: refused as before"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stderr_contains "merged release/0.22.2 into the branch"

case_begin "a later run on a reviewed head that holds a base merge still emits merged_from (#3980)"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_marker base_merged
merged=$(git rev-parse HEAD)
# The merged head is reviewed, then a suite fails and stops the run; this is the next run.
jq -c --arg h "$merged" '.headRefOid = $h' "$stub/pr.json" > "$stub/pr.tmp" && mv "$stub/pr.tmp" "$stub/pr.json"
jq -c --arg h "$merged" '.[].commit_id = $h' "$stub/reviews.json" > "$stub/reviews.tmp" && mv "$stub/reviews.tmp" "$stub/reviews.json"
run_ready
assert_exit 0
assert_marker pr_ready
assert_jq ".merged_from == \"$head\""
# A second base merge keeps the head before the first one.
git checkout -q main && commit_file "$repo" base2.txt newest "newest base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_marker base_merged
assert_jq ".merged_from == \"$head\""

case_begin "AUTO_REREVIEW or CONFIRM empty: refused up front (#3454)"
new_case
run_ready AUTO_REREVIEW=
assert_exit 1
assert_stderr_contains "AUTO_REREVIEW must be true or false"
run_ready CONFIRM=
assert_exit 1
assert_stderr_contains "CONFIRM must be true or false"

case_begin "SIGNED_OFF empty: refused up front (#3496)"
new_case
run_ready SIGNED_OFF=
assert_exit 1
assert_stderr_contains "SIGNED_OFF must be true or false"

case_begin "WAIT_FOR_CHECKS empty: refused up front (#3480)"
new_case
run_ready WAIT_FOR_CHECKS=
assert_exit 1
assert_stderr_contains "WAIT_FOR_CHECKS must be true or false"

case_begin "pending checks and behind the base, AUTO_REREVIEW=true: base_merged wins over checks_pending"
new_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_no_marker checks_pending

case_begin "pending checks and a stale review still refuse (predates head)"
new_case
git commit -q --allow-empty -m "unreviewed" && git push -q origin feature
set_pr ".headRefOid = \"$(git rev-parse HEAD)\""
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
run_ready
assert_exit 1
assert_stderr_contains "predates head"

case_begin "AUTO_REREVIEW=true: a draft, a failing check and a stale review still refuse first"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
set_pr '.isDraft = true'
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "draft"
set_pr '.isDraft = false'
echo '[{"name":"Clippy","bucket":"fail"}]' > "$stub/checks.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "required check failing: Clippy"
echo '[{"name":"Clippy","bucket":"pass"}]' > "$stub/checks.json"
echo "[$(review 1 MEMBER COMMENTED "abc1234000000000000000000000000000000000" "$(review_body true)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "is not in this checkout"
assert_eq "$head" "$(git rev-parse HEAD)" "base not merged"

# merged_head_case — new_case, then an earlier run's work: the base moves, is merged into
# feature and pushed. The review stays on $head, the commit before that merge (#3452).
merged_head_case() {
  new_case
  git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
  git fetch -q origin && git merge -q --no-edit origin/release/0.22.2 >/dev/null 2>&1
  git push -q origin feature
  merged=$(git rev-parse HEAD)
  set_pr ".headRefOid = \"$merged\""
}

case_begin "earlier base merge, AUTO_REREVIEW=true: base_merged for the current head, nothing merged or pushed"
merged_head_case
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
# The last reviewed commit, for merged-suites.sh (#3980).
assert_jq ".merged_from == \"$head\""
assert_jq ".head_sha == \"$merged\" and .head_sha != \"$head\" and .pr_number == \"7\""
assert_jq '.required_checks == "Clippy,Test,Docs" and .linked_issues == "1 2"'
assert_eq "$merged" "$(git rev-parse HEAD)" "local head unchanged"

case_begin "a base merge made at approval: check-pr-ready pushes nothing and the review counts for the merged head"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
# ci-at-approval's own step (#4417), on the reviewed commit.
run_script merge-base-at-approval.sh FEATURE_BASE_BRANCH=release/0.22.2 HEAD_SHA="$head" DRY_RUN=false
assert_exit 0
assert_marker base_merged
merged=$(git rev-parse HEAD)
[ "$merged" != "$head" ] || fail "merge-base-at-approval made no merge"
pushed=$(git -C "$origin" rev-parse refs/heads/feature)
assert_eq "$merged" "$pushed" "origin's feature after the approval's merge"
set_pr ".headRefOid = \"$merged\""
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_no_marker needs_rereview
assert_jq ".head_sha == \"$merged\" and .merged_from == \"$head\""
assert_eq "$pushed" "$(git -C "$origin" rev-parse refs/heads/feature)" "origin's feature after check-pr-ready"
assert_eq "$merged" "$(git rev-parse HEAD)" "local head"

case_begin "earlier base merge, AUTO_REREVIEW=false: still predates head"
merged_head_case
run_ready
assert_exit 1
assert_stderr_contains "predates head"
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stderr_contains "predates head"

case_begin "earlier base merge with checks still running: base_merged when auto, predates head otherwise"
merged_head_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_jq ".head_sha == \"$merged\" and .required_checks == \"Clippy,Test\""
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stderr_contains "predates head"

case_begin "earlier base merge with a failing check: refused"
merged_head_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' > "$stub/checks.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "required check failing: Test"

case_begin "earlier base merge plus a non-merge commit: needs_rereview since the reviewed commit (#3610)"
merged_head_case
commit_file "$repo" extra.txt more "an extra commit" && git push -q origin feature
extra=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$extra\""
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_jq ".head_sha == \"$extra\" and .rereview_since == \"$head\" and .rereview_scope == \"incremental\""
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stderr_contains "last conductor review (${head:0:7}) predates head $(git rev-parse --short=7 HEAD)"

case_begin "a merge of a branch that is not the base: needs_rereview"
new_case
git checkout -q -b side main && commit_file "$repo" side.txt side "side work" && git checkout -q feature
git merge -q --no-ff --no-edit side >/dev/null 2>&1
git push -q origin feature
set_pr ".headRefOid = \"$(git rev-parse HEAD)\""
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_jq ".rereview_since == \"$head\""

case_begin "one non-merge commit after an All Clear review: needs_rereview, nothing pushed (#3610)"
new_commit_case
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker pr_ready
assert_no_marker checks_pending
assert_no_marker base_merged
assert_jq ".head_sha == \"$fix\" and .rereview_since == \"$head\" and .pr_number == \"7\""
assert_jq '.required_checks == "Clippy,Test,Docs" and .linked_issues == "1 2"'
assert_eq "$fix" "$(git rev-parse HEAD)" "local head unchanged"
assert_eq "$fix" "$(git -C "$origin" rev-parse feature)" "nothing pushed"
run_ready
assert_exit 1
assert_stderr_contains "predates head"

case_begin "one non-merge commit with checks still running: needs_rereview, not checks_pending"
new_commit_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker checks_pending

# recheck-after-checks runs after verify-acceptance (#4187): a push during the wait refuses
# there, so the report for the old head is never posted or used.
case_begin "recheck-after-checks: a non-merge commit pushed during the wait refuses (#4187)"
new_commit_case
run_ready AUTO_REREVIEW=false WAIT_FOR_CHECKS=false EMPTY_CHECKS_POLLS=0
assert_exit 1
assert_stop_marker
assert_stderr_contains "predates head ${fix:0:7}"
assert_eq "" "$STDOUT" "a refusal emits no markers"

case_begin "one non-merge commit with a failing check: refused"
new_commit_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' > "$stub/checks.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "required check failing: Test"

# --- a fix after a review with blocking findings (#3870) ---

case_begin "a fix after a review with blocking findings: needs_rereview, nothing pushed (#3870)"
new_commit_case
echo "[$(blocked_review "$head" "[$BF1,$BF2]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker base_merged
assert_no_marker pr_ready
assert_jq ".head_sha == \"$fix\" and .rereview_since == \"$head\""
assert_context_contains "which had blocking findings"
assert_eq "$fix" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

case_begin "a fix after a review with blocking findings, auto_rereview=false: refused as before"
new_commit_case
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stderr_contains "predates head"
assert_eq "$fix" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

case_begin "a review with blocking findings on the head itself: refused, listing reviewer file:line"
new_case
echo "[$(blocked_review "$head" "[$BF1,$BF2,$BF3,$BF4]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "not All Clear"
assert_stderr_contains "blocking: review-architecture src/a.rs:10, review-security src/b.rs:3, review-test-coverage tests/c.sh, +1 more"
refusal_names_no_message

case_begin "a review with blocking findings, then only a base merge: refused, no review"
merged_head_case
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "not All Clear"
assert_stderr_contains "blocking: review-architecture src/a.rs:10"
assert_stderr_contains "differs from it only by plain merges of release/0.22.2"
assert_stderr_contains "push the fix in a commit of its own, or accept the findings at iterate-pr's review stop"
refusal_names_no_message
assert_eq "$merged" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

# hand_merge_case [FILE] — merged_head_case whose merge was amended by hand to add FILE
# (default extra.txt), pushed; the review on $head has a blocking finding. Sets $now.
hand_merge_case() {
  merged_head_case
  mkdir -p "$(dirname "${1:-extra.txt}")"
  echo "slipped in" > "${1:-extra.txt}" && git add -A && git commit -q --amend --no-edit
  git push -q -f origin feature
  now=$(git rev-parse HEAD)
  set_pr ".headRefOid = \"$now\""
  echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
}

case_begin "a review with blocking findings, then a base merge with something added by hand: re-reviewed with the rereview_after_conflict scope (#4487)"
hand_merge_case
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker pr_ready
assert_no_marker base_merged
assert_jq ".rereview_since == \"$head\" and .rereview_scope == \"resolution\" and .head_sha == \"$now\""
assert_context_contains "which had blocking findings"
assert_stderr_contains "was changed by hand"
run_ready AUTO_REREVIEW=true REVIEW_REREVIEW_AFTER_CONFLICT=full
assert_jq '.markers == ["needs_rereview"] and .rereview_scope == "full"'
assert_eq "$now" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

case_begin "a review with blocking findings, then a conflict with the base resolved by hand: re-reviewed (#4487)"
new_case
commit_file "$repo" both.txt ours "our side"
head=$(git rev-parse HEAD)
git push -q origin feature
git checkout -q main && commit_file "$repo" both.txt theirs "their side" && git push -q origin main:release/0.22.2 && git checkout -q feature
git fetch -q origin && git merge -q --no-edit origin/release/0.22.2 >/dev/null 2>&1
echo resolved > both.txt && git add both.txt && git commit -q --no-edit
git push -q origin feature
now=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$now\""
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker base_merged
assert_jq ".rereview_since == \"$head\" and .rereview_scope == \"resolution\" and .head_sha == \"$now\""
assert_eq "$now" "$(git rev-parse HEAD)" "head unchanged"
assert_eq "$now" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

case_begin "a review with blocking findings, then a pipeline file changed by hand in a base merge: the sign-off rule applies (#4487)"
hand_merge_case .conductor/agents/review-foo.md
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stop_marker
assert_stderr_contains "review pipeline changed in commits after the last review (.conductor/agents/review-foo.md)"
run_ready AUTO_REREVIEW=true CONFIRM=true
assert_exit 0
assert_marker needs_rereview
assert_jq ".rereview_since == \"$head\" and .rereview_scope == \"resolution\""

case_begin "a review with blocking findings, then a base merge changed by hand, AUTO_REREVIEW=false: refused (#4487)"
hand_merge_case
run_ready AUTO_REREVIEW=false
assert_exit 1
assert_stop_marker
assert_stderr_contains "predates head"
assert_eq "$now" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

case_begin "a fix after blocking findings a re-review can't check: refused"
new_commit_case
# A finding with no file (a reviewer that failed): the carry-over skips it.
echo "[$(blocked_review "$head" "[$BF1,$BF_NOFILE]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "not All Clear"
assert_stderr_contains "one with no file"
assert_stderr_contains "review-performance (no file)"
refusal_names_no_message
# A body without a data payload: nothing to carry.
echo "[$(review 1 MEMBER CHANGES_REQUESTED "$head" $'## Conductor Review Swarm — Changes Requested\n\nfindings\n\n<!-- conductor-review -->')]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "can't be read"
# A payload that says not All Clear but lists no blocking finding.
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body false)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "lists no blocking findings"
assert_eq "$fix" "$(git -C "$origin" rev-parse feature)" "nothing pushed"

case_begin "a fix after an incomplete review with blocking findings: refused as incomplete"
new_commit_case
echo "[$(blocked_review "$head" "[$BF1]" '{"incomplete": true}')]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "is incomplete"

case_begin "a fix after blocking findings that touches a review-pipeline file needs a person"
new_commit_case .conductor/agents/review-foo.md
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"
assert_stderr_contains ".conductor/agents/review-foo.md"
run_ready AUTO_REREVIEW=true CONFIRM=true
assert_exit 0
assert_marker needs_rereview
assert_jq ".rereview_since == \"$head\""

# The list of pipeline files is capped at five names by a reader that reads to the end: one that
# stopped early could end the check with exit 141 when the names fill more than a pipe (#4543).
case_begin "a fix after blocking findings that changes 230 KB of review-pipeline file names: approved, 20 runs exit 0; unapproved, the refusal names five (#4543)"
new_case
long_name=$(awk 'BEGIN { for (i = 0; i < 200; i++) printf "x" }')
mkdir -p .conductor/agents
for ((i = 0; i < 1000; i++)); do
  echo "agent $i" > ".conductor/agents/review-$(printf '%04d' "$i")-${long_name}.md"
done
git add -A && git commit -q -m "many reviewers" && git push -q origin feature
fix=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$fix\""
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
names_bytes=$(git diff-tree --no-commit-id --name-only -r "$fix" | wc -c | tr -d ' ')
assert_eq "yes" "$([ "$names_bytes" -ge 204800 ] && echo yes || echo no)" "names of at least 200 KB (got $names_bytes bytes)"
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stop_marker
five=""
for ((i = 0; i < 5; i++)); do
  five="${five}${five:+, }.conductor/agents/review-$(printf '%04d' "$i")-${long_name}.md"
done
assert_stderr_contains "review pipeline changed in commits after the last review (${five}); a person must approve"
set_pr '.reviewDecision = "APPROVED"'
good_runs=0
for ((i = 0; i < 20; i++)); do
  run_ready AUTO_REREVIEW=true
  [ "$EXIT" -eq 0 ] && good_runs=$((good_runs + 1))
done
assert_eq "20" "$good_runs" "runs of 20 that exit 0"
assert_marker needs_rereview
assert_jq ".rereview_since == \"$head\" and .head_sha == \"$fix\""

case_begin "the recheck after a blocking review: still blocking refuses with its findings, All Clear is pr_ready"
new_commit_case
CARRIED=$(jq -c '.message = "Still open from the previous review: neither fixed nor answered."' <<< "$BF1")
echo "[$(blocked_review "$head" "[$BF1]"), $(blocked_review "$fix" "[$CARRIED]" "" 2 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready WAIT_FOR_CHECKS=false
assert_exit 1
assert_stderr_contains "not All Clear"
assert_stderr_contains "blocking: review-architecture src/a.rs:10"
refusal_names_no_message
echo "[$(blocked_review "$head" "[$BF1]"), $(review 2 MEMBER COMMENTED "$fix" "$(review_body true)" 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready WAIT_FOR_CHECKS=false
assert_exit 0
assert_marker pr_ready
assert_jq ".head_sha == \"$fix\" and .rereview_since == \"\""

case_begin "a fix after blocking findings with the branch behind the base: base_merged wins"
new_commit_case
echo "[$(blocked_review "$head" "[$BF1]")]" > "$stub/reviews.json"
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_no_marker needs_rereview
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .head_sha != \"$fix\""

# --- a sign-off finding a person answered (#4141) ---

# inline_comment LOGIN TYPE ASSOC AT PATH BODY [ID] — one inline review comment, for inline.json.
inline_comment() {
  jq -nc --arg login "$1" --arg type "$2" --arg assoc "$3" --arg at "$4" --arg path "$5" --arg body "$6" --argjson id "${7:-201}" \
    '{id: $id, html_url: "https://github.com/o/r/pull/7#discussion_r\($id)", user: {login: $login, type: $type},
      author_association: $assoc, created_at: $at, path: $path, line: 12, body: $body}'
}

case_begin "a sign-off finding a person answered by basename: needs_rereview, a full review (#4141)"
sign_off_case
echo "[$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swift was replaced on purpose by the new flow tests.")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker pr_ready
assert_no_marker checks_pending
assert_jq ".head_sha == \"$head\" and .rereview_since == \"\" and .rereview_scope == \"full\""
assert_context_contains "sign-off findings"
assert_context_contains "pat replied"
assert_jq '.context | contains("a person must approve") | not'
assert_eq "$head" "$(git rev-parse HEAD)" "head unchanged"
# The recheck after the re-review: All Clear on the same head merges.
echo "[$(blocked_review "$head" "[$BF_SO]"), $(review 2 MEMBER COMMENTED "$head" "$(review_body true)" 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready WAIT_FOR_CHECKS=false
assert_exit 0
assert_marker pr_ready
assert_jq ".head_sha == \"$head\" and .rereview_since == \"\""
# A re-review that raises it again refuses: the reply predates it, so no second round.
echo "[$(blocked_review "$head" "[$BF_SO]"), $(blocked_review "$head" "[$BF_SO]" "" 2 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
so_refused "a reply before the newest review"

case_begin "a sign-off finding answered by full path or by an inline comment: needs_rereview"
sign_off_case
echo "[$(pr_comment pat User MEMBER "$SO_AFTER" "OK to drop Tests/UI/LoginUITests.swift")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_jq '.rereview_since == ""'
echo '[]' > "$stub/comments.json"
echo "[$(inline_comment sam User COLLABORATOR "$SO_AFTER" Tests/UI/LoginUITests.swift "replaced on purpose")]" > "$stub/inline.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_context_contains "sam replied"

# The review() helper posts as login bot: with no reviewer App, that is the person's own login.
case_begin "a sign-off finding answered under the reviewer's login (no reviewer App): needs_rereview (#4164)"
sign_off_case
echo "[$(pr_comment bot User MEMBER "$SO_AFTER" "LoginUITests.swift was replaced on purpose")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_jq '.rereview_scope == "full"'
assert_context_contains "bot replied"

case_begin "a sign-off finding with a reply that doesn't count: refused as before"
sign_off_case
for c in \
  "bot|$(pr_comment 'app[bot]' Bot MEMBER "$SO_AFTER" "LoginUITests.swift is fine")" \
  "bot login|$(pr_comment 'helper[bot]' User MEMBER "$SO_AFTER" "LoginUITests.swift is fine")" \
  "pushback|$(pr_comment pat User OWNER "$SO_AFTER" "[Pushback on Test Coverage — LoginUITests.swift] replaced on purpose")" \
  "clarify|$(pr_comment pat User OWNER "$SO_AFTER" "[Clarify on Test Coverage — LoginUITests.swift] why?")" \
  "conductor marker|$(pr_comment pat User OWNER "$SO_AFTER" $'<!-- conductor-review-acceptance -->\nLoginUITests.swift')" \
  "untrusted|$(pr_comment stranger User NONE "$SO_AFTER" "LoginUITests.swift is fine")" \
  "before the review|$(pr_comment pat User OWNER 2026-01-01T00:00:00Z "LoginUITests.swift is fine")" \
  "another file|$(pr_comment pat User OWNER "$SO_AFTER" "SignupUITests.swift is fine")" \
  "prefixed basename|$(pr_comment pat User OWNER "$SO_AFTER" "xLoginUITests.swift is fine")" \
  "suffixed basename|$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swiftx is fine")"; do
  echo "[${c#*|}]" > "$stub/comments.json"
  run_ready AUTO_REREVIEW=true
  so_refused "${c%%|*}"
done
echo '[]' > "$stub/comments.json"
echo "[$(inline_comment sam User COLLABORATOR "$SO_AFTER" Tests/UI/SignupUITests.swift "replaced on purpose")]" > "$stub/inline.json"
run_ready AUTO_REREVIEW=true
so_refused "an inline comment on another file"

case_begin "a bot listed in TRUSTED_REVIEW_BOTS can't answer a sign-off finding"
sign_off_case
echo "[$(pr_comment 'app[bot]' Bot NONE "$SO_AFTER" "LoginUITests.swift is fine")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true TRUSTED_REVIEW_BOTS='app[bot]'
so_refused "a listed bot"

case_begin "a sign-off finding whose replies can't be read: refused, saying why on stderr"
sign_off_case
: > "$stub/comments_fail"
run_ready AUTO_REREVIEW=true
so_refused "comments not readable"
assert_stderr_contains "HTTP 502 comments"
assert_stderr_contains "could not read the PR comments on PR #7"
assert_stderr_contains "could not read the inline comments on PR #7"
rm "$stub/comments_fail"
# fetch-pr-replies.sh itself failing, or giving no reply list.
so_scripts=$(mktemp -d "$TEST_TMP/so-scripts.XXXXXX")
cp "$SCRIPTS"/*.sh "$SCRIPTS"/*.py "$so_scripts/"
real_scripts=$SCRIPTS
SCRIPTS=$so_scripts
printf 'echo "boom from replies" >&2\nexit 3\n' > "$so_scripts/fetch-pr-replies.sh"
run_ready AUTO_REREVIEW=true
so_refused "fetch-pr-replies fails"
assert_stderr_contains "could not read the replies on PR #7 (fetch-pr-replies.sh exited 3: boom from replies"
echo 'echo nothing' > "$so_scripts/fetch-pr-replies.sh"
run_ready AUTO_REREVIEW=true
so_refused "fetch-pr-replies prints no FLOW_OUTPUT"
assert_stderr_contains "returned no reply list"
SCRIPTS=$real_scripts

case_begin "two sign-off findings: a reply must name each file"
sign_off_case "[$BF_SO,$BF_SO2]"
echo "[$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swift was replaced on purpose")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true
so_refused "one of two files"
echo "[$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swift was replaced on purpose"),
       $(pr_comment kim User MEMBER "$SO_AFTER" "and SignupUITests.swift too" 102)]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_context_contains "kim, pat replied"

case_begin "a sign-off finding with another blocking finding: refused as before, listing both"
sign_off_case "[$BF_SO,$BF2]"
echo "[$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swift was replaced on purpose")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=true
so_refused "a mixed review"
assert_stderr_contains "$SO_BLOCKING, review-security src/b.rs:3"

case_begin "a sign-off finding a person answered: auto_rereview=false or a dry run refuses"
sign_off_case
echo "[$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swift was replaced on purpose")]" > "$stub/comments.json"
run_ready AUTO_REREVIEW=false
so_refused "auto_rereview=false"
run_ready AUTO_REREVIEW=true DRY_RUN=true
so_refused "a dry run"

case_begin "a sign-off finding a person answered, with a check still running: needs_rereview, not checks_pending"
sign_off_case
echo "[$(pr_comment pat User OWNER "$SO_AFTER" "LoginUITests.swift was replaced on purpose")]" > "$stub/comments.json"
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview
assert_no_marker checks_pending
run_ready AUTO_REREVIEW=true WAIT_FOR_CHECKS=false
assert_exit 0
assert_marker needs_rereview

case_begin "one non-merge commit on a rebased history: refused, not an ancestor"
new_commit_case
git checkout -q -b old "$head~1" && commit_file "$repo" old.txt old "old line" && old=$(git rev-parse HEAD) && git checkout -q feature
echo "[$(review 1 MEMBER COMMENTED "$old" "$(review_body true)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "not an ancestor"

case_begin "one non-merge commit and the branch behind the base: base_merged wins"
new_commit_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_no_marker needs_rereview
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .head_sha != \"$fix\""
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"

case_begin "the recheck: a review on the new head is pr_ready, a blocking one refuses"
new_commit_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)"), $(review 2 MEMBER COMMENTED "$fix" "$(review_body true)" 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready WAIT_FOR_CHECKS=false
assert_exit 0
assert_marker pr_ready
assert_jq ".head_sha == \"$fix\" and .rereview_since == \"\""
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body true)"), $(review 2 MEMBER COMMENTED "$fix" "$(review_body false)" 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready WAIT_FOR_CHECKS=false
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "sign-off rule: a new review-pipeline file commit needs a person, sign_off is not enough (#3610)"
new_commit_case .conductor/agents/review-foo.md
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"
assert_stderr_contains ".conductor/agents/review-foo.md"
assert_eq "$fix" "$(git -C "$origin" rev-parse feature)" "nothing pushed"
run_ready AUTO_REREVIEW=true CONFIRM=true
assert_exit 0
assert_marker needs_rereview
set_pr '.reviewDecision = "APPROVED"'
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker needs_rereview

case_begin "sign-off rule: lib-review-pipeline.sh itself counts as a pipeline file"
new_commit_case .conductor/scripts/lib-review-pipeline.sh
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"

case_begin "sign-off rule: lib-findings.sh counts as a pipeline file (submit-review.sh reads it)"
new_commit_case .conductor/scripts/lib-findings.sh
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"

case_begin "sign-off rule: hook-reviewers.wf counts as a pipeline file (it adds the repo's reviewers, #4075)"
new_commit_case .conductor/workflows/hook-reviewers.wf
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"

case_begin "sign-off rule: a review-pipeline script in another language (submit-review.py) counts (#4127)"
new_commit_case .conductor/scripts/submit-review.py
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"
assert_stderr_contains ".conductor/scripts/submit-review.py"

case_begin "sign-off rule: a backup of a review-pipeline script (submit-review.sh.bak) does not count"
new_commit_case .conductor/scripts/submit-review.sh.bak
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 0
assert_marker needs_rereview

case_begin "sign-off rule: a pipeline file that only a base merge brought in does not count (#3610)"
new_case
git checkout -q main && commit_file "$repo" .conductor/agents/review-foo.md base "base pipeline change" && git push -q origin main:release/0.22.2 && git checkout -q feature
git fetch -q origin && git merge -q --no-edit origin/release/0.22.2 >/dev/null 2>&1
commit_file "$repo" fix.txt fix "a follow-up fix" && git push -q origin feature
fix=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$fix\""
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 0
assert_marker needs_rereview

case_begin "sign-off rule: a commit that changes verify.toml's [review] table needs a person (#4082)"
new_commit_case
commit_file "$repo" .conductor/verify.toml $'[review]\ncode_extensions = ["rs"]\n' "review table" && git push -q origin feature
fix=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$fix\""
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains "a person must approve"
assert_stderr_contains ".conductor/verify.toml"

case_begin "sign-off rule: a commit that changes only verify.toml's [path_tests] keeps the sign-off (#4082)"
new_commit_case
commit_file "$repo" .conductor/verify.toml $'[path_tests]\n"docs/" = { cli = "binary(cli_tests)" }\n' "path tests" && git push -q origin feature
fix=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$fix\""
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 0
assert_marker needs_rereview

case_begin "sign-off rule: a verify.toml that doesn't parse counts as changed (#4082)"
new_commit_case
commit_file "$repo" .conductor/verify.toml $'[review\n' "broken" && git push -q origin feature
fix=$(git rev-parse HEAD)
set_pr ".headRefOid = \"$fix\""
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 1
assert_stderr_contains ".conductor/verify.toml"

case_begin "sign-off rule: a new non-pipeline commit keeps the sign-off, and the recheck passes on a withheld review"
new_commit_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$WITHHELD")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true SIGNED_OFF=true
assert_exit 0
assert_marker needs_rereview
echo "[$(review 1 MEMBER COMMENTED "$head" "$WITHHELD"), $(review 2 MEMBER COMMENTED "$fix" "$WITHHELD" 2026-01-03T00:00:00Z)]" > "$stub/reviews.json"
run_ready WAIT_FOR_CHECKS=false SIGNED_OFF=true
assert_exit 0
assert_marker pr_ready

case_begin "earlier base merge, then the base moved again: merged and pushed, base_merged emitted"
merged_head_case
git checkout -q main && commit_file "$repo" base2.txt newer2 "newer base again" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready AUTO_REREVIEW=true
assert_exit 0
assert_marker base_merged
assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .head_sha != \"$head\" and .head_sha != \"$merged\""
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "pushed head"

case_begin "earlier base merge, old review not All Clear: refused"
merged_head_case
echo "[$(review 1 MEMBER COMMENTED "$head" "$(review_body false)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "not All Clear"

case_begin "review commit is not an ancestor of the head (rebased branch): predates head"
merged_head_case
git checkout -q -b old "$head~1" && commit_file "$repo" old.txt old "old line" && old=$(git rev-parse HEAD) && git checkout -q feature
echo "[$(review 1 MEMBER COMMENTED "$old" "$(review_body true)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "predates head"
assert_stderr_contains "not an ancestor"

case_begin "review commit missing from the checkout: refused with its own message, not predates head"
merged_head_case
echo "[$(review 1 MEMBER COMMENTED "0123456789012345678901234567890123456789" "$(review_body true)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "is not in this checkout"

case_begin "review without a commit id: refused with its own message, not predates head"
merged_head_case
echo "[$(review 1 MEMBER COMMENTED "" "$(review_body true)")]" > "$stub/reviews.json"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "has no commit id"

case_begin "git rev-list fails after the ancestor check: refused with its own message, not predates head"
merged_head_case
real_git=$(command -v git)
printf '#!/bin/sh\ncase "$*" in *"rev-list --first-parent"*) echo "fatal: bad object" >&2; exit 128;; esac\nexec %s "$@"\n' "$real_git" > "$stub/bin/git"
chmod +x "$stub/bin/git"
run_ready AUTO_REREVIEW=true
rm -f "$stub/bin/git"
assert_exit 1
assert_stderr_contains "could not list commits"
assert_no_stop_marker
assert_stderr_contains "bad object"

case_begin "earlier base merge, base fetch fails: refused with the fetch error, not predates head"
merged_head_case
git remote set-url origin "$stub/no-such-remote"
run_ready AUTO_REREVIEW=true
assert_exit 1
assert_stderr_contains "could not fetch origin/release/0.22.2"
assert_no_stop_marker
git remote set-url origin "$origin"

case_begin "DEFER_BASE=true: a moved base is left to sync-base (#3855)"
new_case
review_head
base_commit base.txt
run_ready DEFER_BASE=true
assert_exit 0
assert_marker pr_ready
assert_jq ".base_deferred == \"true\" and .head_sha == \"$head\""
assert_nothing_merged

case_begin "DEFER_BASE=true: a conflicting base is left to sync-base, an unmoved one isn't deferred (#3855)"
new_case
review_head
base_commit .conductor/verify-recipe.md
set_pr '.mergeable = "CONFLICTING"'
run_ready DEFER_BASE=true
assert_exit 0
assert_jq '.base_deferred == "true"'
assert_nothing_merged
new_case
for v in true false; do
  run_ready DEFER_BASE="$v"
  assert_exit 0
  assert_jq '.base_deferred == "false"'
done

case_begin "DEFER_BASE: off refuses as before, and another value is an error (#3855)"
new_case
base_commit base.txt
run_ready DEFER_BASE=false
assert_exit 1
assert_stop_marker
assert_stderr_contains "merged release/0.22.2 into the branch"
run_ready DEFER_BASE=maybe
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "DEFER_BASE must be true or false"

# --- the rechecks after a wait leave a moved base to merge-prepared (#4331) ---

# assert_recheck_refused REASON — a refusal for REASON that emits, merges and pushes nothing.
assert_recheck_refused() {
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "$1"
  assert_eq "" "$STDOUT" "a refusal emits no markers"
  assert_nothing_merged
}

for step in recheck-after-checks recheck-after-rereview; do
  case_begin "$step: a base that moved cleanly is left to merge-prepared (#4331)"
  new_case
  review_head
  base_commit base.txt
  run_recheck "$step"
  assert_exit 0
  assert_marker pr_ready
  assert_no_marker base_merged
  assert_jq ".base_deferred == \"true\" and .head_sha == \"$head\""
  assert_nothing_merged

  case_begin "$step: a base that conflicts is left to merge-prepared (#4331)"
  new_case
  review_head
  base_commit .conductor/verify-recipe.md
  set_pr '.mergeable = "CONFLICTING"'
  run_recheck "$step"
  assert_exit 0
  assert_marker pr_ready
  assert_no_marker base_conflicts
  assert_jq ".base_deferred == \"true\" and .head_sha == \"$head\""
  assert_nothing_merged

  # Deferring the base must not hide what is wrong with the PR itself.
  for base in unmoved moved; do
    case_begin "$step: a head that moved refuses, base $base (#4331)"
    new_commit_case
    head="$fix"
    [ "$base" = unmoved ] || base_commit base.txt
    run_recheck "$step"
    assert_recheck_refused "predates head ${fix:0:7}"

    case_begin "$step: a missing review refuses, base $base (#4331)"
    new_case
    review_head
    echo '[]' > "$stub/reviews.json"
    [ "$base" = unmoved ] || base_commit base.txt
    run_recheck "$step"
    assert_recheck_refused "no conductor review"

    case_begin "$step: a failing required check refuses, base $base (#4331)"
    new_case
    review_head
    echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' > "$stub/checks.json"
    [ "$base" = unmoved ] || base_commit base.txt
    run_recheck "$step"
    assert_recheck_refused "required check failing: Test"
  done
done

case_begin "prepare-merge: every check-pr-ready after the first has DEFER_BASE (#4331)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  # "NAME yes|no" for each script step that runs check-pr-ready, whatever its name is.
  rechecks=$(awk '
    /^ *script [a-z0-9-]+ *\{/ { name = $2; ready = 0; defer = "no"; next }
    /^ *\/\// { next }
    name != "" && /^ *run *= *"\.conductor\/scripts\/check-pr-ready(\.sh)?"/ { ready = 1 }
    name != "" && /DEFER_BASE = "true"/ { defer = "yes" }
    name != "" && /^ *\}$/ { if (ready && name != "check-pr-ready") print name, defer; name = "" }' "$wf")
  [ -n "$rechecks" ] || fail "$wf: found no check-pr-ready recheck"
  while read -r name defer; do
    [ "$defer" != no ] || fail "$wf: $name lacks DEFER_BASE = \"true\""
  done <<< "$rechecks"
done

case_begin "behind the base with a conflict: merge aborted, refused"
new_case
git checkout -q main && commit_file "$repo" .conductor/verify-recipe.md other "conflicting base" && git push -q origin main:release/0.22.2 && git checkout -q feature
run_ready
assert_exit 1
assert_stderr_contains "conflicts with release/0.22.2"
assert_eq "" "$(git status --porcelain)" "clean tree after the aborted merge"

case_begin "behind the base, merge fails without a conflict: git's message is kept"
new_case
git checkout -q main && commit_file "$repo" base.txt newer "newer base" && git push -q origin main:release/0.22.2 && git checkout -q feature
mkdir -p "$repo/.git/hooks" && printf '#!/bin/sh\necho "pre-merge hook said no" >&2\nexit 1\n' > "$repo/.git/hooks/pre-merge-commit" && chmod +x "$repo/.git/hooks/pre-merge-commit"
git -C "$repo" config core.hooksPath "$repo/.git/hooks"
run_ready
assert_exit 1
assert_stderr_contains "merging origin/release/0.22.2 failed"
assert_stderr_contains "pre-merge hook said no"
assert_eq "" "$(git status --porcelain)" "clean tree after the aborted merge"

finish

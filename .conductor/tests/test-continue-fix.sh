#!/usr/bin/env bash
# continue-fix.sh cases (#4766): a fix after a failed verification that a run committed and didn't
# push is continued only while the checkout is still exactly that fix on top of the PR head.
# Anything else stops with the local commits named, and the checkout is left as it is.
#
# Scripts: .conductor/scripts/continue-fix.sh
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# fresh — a repo whose PR head ($head) has one fix commit on top ($fix); cd's into it.
fresh() {
  repo=$(scratch_repo)
  commit_file "$repo" base.txt "base" "base"
  commit_file "$repo" a.txt "a" "feature"
  head=$(git -C "$repo" rev-parse HEAD)
  commit_file "$repo" a.txt "fixed" "fix: the failed criterion"
  fix=$(git -C "$repo" rev-parse HEAD)
  cd "$repo" || die "cd failed"
}

# recorded [FIX_HEAD] — the CONTINUE_FIX input the queue writes for the fix.
recorded() {
  jq -nc --arg head "$head" --arg fix "${1:-$fix}" '{
    run_id: "01FIX", head_sha: $head, fix_head: $fix, pr_number: "7", base_branch: "main",
    linked_issues: "3", first_verification: "{\"failed_criteria\":[]}", person_note: "",
    fix_report: "{\"fixes\":[],\"test_changes\":[],\"summary\":\"s\"}",
    fix_commits: ([{sha: $fix, subject: "fix: the failed criterion"}] | tojson)}'
}

run_continue() { run_script continue-fix.sh "$@"; }

# assert_refused_as_is — stopped, with the commit named, and the checkout untouched.
assert_refused_as_is() { # EXPECTED_HEAD
  assert_exit_nonzero
  assert_stderr_contains "FLOW_STOP: not merged: the fix that run 01FIX committed can't be continued"
  assert_stderr_contains "is not the PR head (${head:0:7})"
  assert_stderr_contains "${fix:0:7} fix: the failed criterion"
  assert_stderr_contains "\`git reset --hard $head\`"
  assert_eq "$1" "$(git rev-parse HEAD)" "the checkout's head"
}

case_begin "continue-fix: without an input it emits no marker"
fresh
for input in "" "  "; do
  run_continue CONTINUE_FIX="$input"
  assert_exit 0
  assert_no_markers
done

case_begin "continue-fix: the recorded fix on top of the PR head emits both markers and the recorded values"
fresh
run_continue CONTINUE_FIX="$(recorded)"
assert_exit 0
assert_marker continue_fix
assert_marker continued
assert_jq ".fix_head == \"$fix\" and .continue_head_sha == \"$head\" and .continue_pr_number == \"7\""
assert_jq '.continue_base_branch == "main" and .continue_linked_issues == "3" and .continue_person_note == ""'
assert_jq '.fix_report | fromjson | .summary == "s"'
assert_jq '.fix_commits | fromjson | .[0].subject == "fix: the failed criterion"'
assert_jq '.continue_first_verification | fromjson | .failed_criteria == []'
# None of prepare-merge's own variables changes.
assert_jq 'has("head_sha") or has("person_note") or has("pr_number") | not'
assert_context_contains "Continues the fix that run 01FIX committed"

case_begin "continue-fix: a commit the fix didn't make stops and names the commits, without a reset"
fresh
commit_file "$repo" b.txt "b" "a hand commit"
mine=$(git rev-parse HEAD)
run_continue CONTINUE_FIX="$(recorded)"
assert_refused_as_is "$mine"
assert_stderr_contains "it has commits the fix didn't make"
assert_stderr_contains "${mine:0:7} a hand commit"

case_begin "continue-fix: a branch that diverged from the PR head stops, without a reset"
fresh
# Back to the commit before the PR head, with a commit of its own: the PR head is no ancestor.
git reset -q --hard HEAD~2
commit_file "$repo" d.txt "d" "diverged"
diverged=$(git rev-parse HEAD)
run_continue CONTINUE_FIX="$(recorded "$diverged")"
assert_exit_nonzero
assert_stderr_contains "HEAD does not descend from the PR head the fix was made on"
assert_eq "$diverged" "$(git rev-parse HEAD)" "the checkout's head"

case_begin "continue-fix: uncommitted changes stop and are named, and stay"
fresh
echo changed > a.txt
run_continue CONTINUE_FIX="$(recorded)"
assert_refused_as_is "$fix"
assert_stderr_contains "the worktree has uncommitted changes: \`a.txt\`"
assert_eq "changed" "$(cat a.txt)" "the change is kept"

case_begin "continue-fix: a checkout back on the PR head has nothing to continue"
fresh
git reset -q --hard "$head"
run_continue CONTINUE_FIX="$(recorded)"
assert_exit 0
assert_no_markers
assert_context_contains "nothing to continue"

case_begin "continue-fix: an input that isn't the recorded fix fails"
fresh
run_continue CONTINUE_FIX='{"head_sha":"abc"}'
assert_exit_nonzero
assert_stderr_contains "continue-fix: CONTINUE_FIX is not the recorded fix"

case_begin "continue-fix: a dry run checks nothing and emits no marker"
fresh
commit_file "$repo" b.txt "b" "a hand commit"
run_continue CONTINUE_FIX="$(recorded)" DRY_RUN=true
assert_exit 0
assert_no_markers

finish

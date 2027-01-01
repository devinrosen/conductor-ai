#!/usr/bin/env bash
# unpushed-commits.sh with real git against a local bare origin (#4170): iterate-pr pushes
# after the post-rebase lint-fix only when this step finds HEAD ahead of the tracking ref.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# new_case — a bare origin with main, and a work clone on branch `feature` with one commit
# pushed to origin (so refs/remotes/origin/feature is HEAD); cd into the work clone.
new_case() {
  local root
  root=$(scratch_dir)
  need_path "$root" "new_case: root"
  origin="$root/origin.git"
  git init -q --bare "$origin" || die "init bare failed"
  git -C "$origin" symbolic-ref HEAD refs/heads/main
  work="$root/work"
  git clone -q "$origin" "$work" 2>/dev/null || die "clone failed"
  git -C "$work" config commit.gpgsign false
  git -C "$work" checkout -q -b main 2>/dev/null
  commit_file "$work" base.txt base "base init"
  git -C "$work" push -q origin main 2>/dev/null || die "push main failed"
  git -C "$work" checkout -q -b feature
  commit_file "$work" feature.txt feature "feature change"
  git -C "$work" push -q -u origin feature 2>/dev/null || die "push feature failed"
  cd "$work" || die "cd failed"
}

case_begin "a pushed branch has nothing to push"
new_case
run_script unpushed-commits.sh
assert_exit 0
assert_no_markers
assert_context_contains "nothing to push"

case_begin "a lint-fix commit after the push is unpushed"
new_case
commit_file "$work" lint.txt fixed "lint fix"
short=$(git rev-parse --short HEAD)
run_script unpushed-commits.sh
assert_exit 0
assert_marker has_unpushed_commits
assert_context_contains "1 commit(s) on feature not pushed"
assert_context_contains "$short"

case_begin "a branch with no tracking ref is unpushed"
new_case
git checkout -q -b other
run_script unpushed-commits.sh
assert_exit 0
assert_marker has_unpushed_commits
assert_context_contains "no tracking ref refs/remotes/origin/other"

case_begin "a detached HEAD is reported as unpushed"
new_case
git checkout -q --detach
run_script unpushed-commits.sh
assert_exit 0
assert_marker has_unpushed_commits
assert_context_contains "HEAD is detached"

# Two same-named calls in one workflow collide on resume, so the post-rebase push calls the
# hook from a child workflow.
case_begin "iterate-pr and its template each call hook-before-push once"
child="$REPO_ROOT/.conductor/workflows/push-after-lint-fix.wf"
for f in "$REPO_ROOT/.conductor/workflows/iterate-pr.wf" "$REPO_ROOT/conductor-core/templates/iterate-pr.wft"; do
  [ -f "$f" ] || continue
  assert_eq 1 "$(grep -cE '^[[:space:]]*call workflow hook-before-push([[:space:]{]|$)' "$f")" "hook calls in ${f##*/}"
  assert_eq 1 "$(grep -cE '^[[:space:]]*call workflow push-after-lint-fix([[:space:]{]|$)' "$f")" "child calls in ${f##*/}"
done
assert_eq 1 "$(grep -cE '^[[:space:]]*call workflow hook-before-push([[:space:]{]|$)' "$child")" "hook calls in the child"
assert_eq 1 "$(grep -cE '^[[:space:]]*script push-lint-fix([[:space:]{]|$)' "$child")" "push step in the child"

finish

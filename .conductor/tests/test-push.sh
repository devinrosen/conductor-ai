#!/usr/bin/env bash
# push.sh and push-rebased.sh with real git against a local bare origin (#3630): the
# branch guard (base branch, detached HEAD, unexpected branch) and the explicit lease.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# new_case — a bare origin with main, a second clone `other` for pushing to origin, and a
# work clone on branch `feature` with one commit (not yet on origin); cd into the work clone.
new_case() {
  local root
  root=$(scratch_dir)
  need_path "$root" "new_case: root"
  origin="$root/origin.git"
  git init -q --bare "$origin" || die "init bare failed"
  git -C "$origin" symbolic-ref HEAD refs/heads/main
  other="$root/other"
  git clone -q "$origin" "$other" 2>/dev/null || die "clone failed"
  git -C "$other" config commit.gpgsign false
  git -C "$other" checkout -q -b main 2>/dev/null
  commit_file "$other" base.txt base "base init"
  git -C "$other" push -q origin main
  work="$root/work"
  git clone -q "$origin" "$work" 2>/dev/null || die "clone failed"
  git -C "$work" config commit.gpgsign false
  git -C "$work" checkout -q -b feature
  commit_file "$work" feature.txt feature "feature change"
  cd "$work" || die "cd failed"
}

# run_push SCRIPT [ENV=VAL...] — the run's base is main and its branch is feature unless
# overridden.
run_push() {
  local script="$1"
  shift
  run_script "$script" FEATURE_BASE_BRANCH=main WORKTREE_BRANCH=feature \
    GIT_PUSH_RETRY_DELAYS="" "$@"
}

origin_sha() { git -C "$origin" rev-parse --verify --quiet "refs/heads/$1"; }

# rewrite_feature — amend the work clone's feature commit so the next push is a force-push.
rewrite_feature() {
  echo amended >> "$work/feature.txt"
  git -C "$work" commit -q -a --amend -m "feature change (amended)" || die "amend failed"
}

for script in push.sh push-rebased.sh; do
  case_begin "$script: refuses on the base branch"
  new_case
  git checkout -q main
  commit_file "$work" stray.txt stray "stray base commit"
  before=$(origin_sha main)
  run_push "$script" WORKTREE_BRANCH=
  assert_exit_nonzero
  assert_stderr_contains "is the base branch — refusing to push"
  assert_stdout_not_contains "FLOW_OUTPUT"
  assert_eq "$before" "$(origin_sha main)" "origin main"

  case_begin "$script: refuses on the base branch named by CONDUCTOR_FEATURE_BASE_BRANCH"
  new_case
  git checkout -q -b release/1.0
  run_push "$script" FEATURE_BASE_BRANCH= WORKTREE_BRANCH= CONDUCTOR_FEATURE_BASE_BRANCH=release/1.0
  assert_exit_nonzero
  assert_stderr_contains "'release/1.0' is the base branch"
  [ -z "$(origin_sha release/1.0)" ] || fail "release/1.0 was pushed"

  case_begin "$script: refuses a detached HEAD"
  new_case
  git checkout -q --detach
  run_push "$script"
  assert_exit_nonzero
  assert_stderr_contains "HEAD is detached"
  [ -z "$(origin_sha HEAD)" ] && [ -z "$(origin_sha feature)" ] || fail "something was pushed"

  case_begin "$script: refuses a branch other than WORKTREE_BRANCH"
  new_case
  run_push "$script" WORKTREE_BRANCH=feat/other
  assert_exit_nonzero
  assert_stderr_contains "current branch 'feature' != expected 'feat/other'"
  [ -z "$(origin_sha feature)" ] || fail "feature was pushed"

  case_begin "$script: refuses a branch other than CONDUCTOR_WORKTREE_BRANCH"
  new_case
  run_push "$script" WORKTREE_BRANCH= CONDUCTOR_WORKTREE_BRANCH=feat/other
  assert_exit_nonzero
  assert_stderr_contains "!= expected 'feat/other'"
  [ -z "$(origin_sha feature)" ] || fail "feature was pushed"

  case_begin "$script: a first push of a new branch succeeds"
  new_case
  run_push "$script"
  assert_exit 0
  if [ "$script" = push.sh ]; then
    assert_marker pushed_new_commits
  else
    assert_marker pulled_new_commits
  fi
  assert_eq "$(git rev-parse HEAD)" "$(origin_sha feature)" "origin feature"
  assert_eq "origin/feature" "$(git rev-parse --abbrev-ref '@{upstream}' 2>/dev/null)" "upstream"

  case_begin "$script: a rewritten branch whose tracking ref is current force-pushes"
  new_case
  git push -q -u origin feature 2>/dev/null || die "initial push failed"
  rewrite_feature
  run_push "$script"
  assert_exit 0
  assert_eq "$(git rev-parse HEAD)" "$(origin_sha feature)" "origin feature"

  case_begin "$script: a stale lease is rejected and origin keeps the other commit"
  new_case
  git push -q -u origin feature 2>/dev/null || die "initial push failed"
  git -C "$other" fetch -q origin feature
  git -C "$other" checkout -q -b feature origin/feature
  commit_file "$other" other.txt other "someone else's commit"
  git -C "$other" push -q origin feature
  theirs=$(git -C "$other" rev-parse HEAD)
  rewrite_feature
  run_push "$script"
  assert_exit_nonzero
  assert_stdout_contains "stale info"
  assert_stdout_not_contains "FLOW_OUTPUT"
  assert_eq "$theirs" "$(origin_sha feature)" "origin feature"

  case_begin "$script: a branch on origin with no local tracking ref is refused"
  new_case
  git -C "$other" checkout -q -b feature
  commit_file "$other" other.txt other "someone else's branch"
  git -C "$other" push -q origin feature
  theirs=$(git -C "$other" rev-parse HEAD)
  run_push "$script"
  assert_exit_nonzero
  assert_stdout_not_contains "FLOW_OUTPUT"
  assert_eq "$theirs" "$(origin_sha feature)" "origin feature"
done

case_begin "push.sh: a second run with nothing new gives no markers"
new_case
run_push push.sh
assert_exit 0
assert_marker pushed_new_commits
run_push push.sh
assert_exit 0
assert_no_markers
assert_stdout_contains "Pushed branch: feature"

finish

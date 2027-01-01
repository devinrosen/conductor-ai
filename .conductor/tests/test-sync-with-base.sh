#!/usr/bin/env bash
# sync-with-base.sh in scratch repos with a local bare origin (#3537).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# new_case — a bare origin, a second clone `other` for pushing base commits, and
# a work clone on branch `feature`; cd into the work clone.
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
  commit_file "$other" base.txt base init
  git -C "$other" push -q origin main
  work="$root/work"
  git clone -q "$origin" "$work" 2>/dev/null || die "clone failed"
  git -C "$work" config commit.gpgsign false
  git -C "$work" checkout -q -b feature
  commit_file "$work" feature.txt feature "feature change"
  cd "$work" || die "cd failed"
}

run_sync() { # [ENV=VAL...]
  run_script sync-with-base.sh FEATURE_BASE_BRANCH=main "$@"
}

case_begin "up to date gives is_up_to_date"
new_case
run_sync
assert_exit 0
assert_marker is_up_to_date

case_begin "behind with no conflict rebases"
new_case
commit_file "$other" other.txt other "base change"
git -C "$other" push -q origin main
run_sync
assert_exit 0
assert_no_markers
[ -f "$work/other.txt" ] || fail "the base commit is not in the rebased branch"

case_begin "a conflict on a file name with a quote and backslash gives valid JSON"
new_case
name='we"ird\name.txt'
commit_file "$other" "$name" base-side "base adds file"
git -C "$other" push -q origin main
commit_file "$work" "$name" feature-side "feature adds file"
run_sync
assert_exit 0
assert_marker has_conflicts
require_flow_output
[ ! -d "$work/.git/rebase-merge" ] && [ ! -d "$work/.git/rebase-apply" ] || fail "rebase left in progress"

case_begin "a failed fetch fails the step"
new_case
git -C "$work" remote set-url origin "$work/does-not-exist.git"
run_sync
assert_exit_nonzero
assert_stderr_contains "git fetch origin failed"
assert_stdout_not_contains "is_up_to_date"
assert_stdout_not_contains "FLOW_OUTPUT"

case_begin "a base branch missing on origin fails the step"
new_case
run_sync FEATURE_BASE_BRANCH=no-such-branch
assert_exit_nonzero
assert_stderr_contains "origin/no-such-branch does not exist"
assert_stdout_not_contains "FLOW_OUTPUT"

case_begin "a rebase that fails without conflicts fails the step"
new_case
commit_file "$other" other.txt other "base change"
git -C "$other" push -q origin main
echo dirty >> "$work/feature.txt"
run_sync
assert_exit_nonzero
assert_stderr_contains "failed without conflicts"
assert_stdout_not_contains "has_conflicts"

finish

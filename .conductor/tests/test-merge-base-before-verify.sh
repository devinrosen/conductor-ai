#!/usr/bin/env bash
# merge-base-before-verify.sh in scratch repos with a local bare origin (#4188).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# new_case — a bare origin, a second clone `other` for pushing base commits, and
# a work clone on branch `feature`; cd into the work clone.
new_case() {
  local root
  root=$(scratch_dir)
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

# push_base FILE CONTENT — a commit on the base that the work clone doesn't have yet.
push_base() {
  commit_file "$other" "$1" "$2" "base change to $1"
  git -C "$other" push -q origin main
}

run_merge() { # [ENV=VAL...]
  run_script merge-base-before-verify.sh FEATURE_BASE_BRANCH=main "$@"
}

case_begin "up to date gives base_up_to_date and leaves HEAD alone"
new_case
head=$(git rev-parse HEAD)
run_merge
assert_exit 0
assert_marker base_up_to_date
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"

case_begin "behind with no conflict merges the base and keeps the feature commit"
new_case
feature=$(git rev-parse HEAD)
push_base other.txt other
run_merge
assert_exit 0
assert_marker base_merged
assert_context_contains "1 commits"
assert_eq "$feature" "$(git rev-parse HEAD^1)" "first parent"
assert_eq "$(git rev-parse origin/main)" "$(git rev-parse HEAD^2)" "second parent"
[ -f "$work/other.txt" ] || fail "the base commit is not in the branch"
[ -f "$work/feature.txt" ] || fail "the feature commit was lost"

case_begin "a conflict is aborted, named, and the step still passes"
new_case
head=$(git rev-parse HEAD)
push_base feature.txt base-side
run_merge
assert_exit 0
assert_marker base_conflict_deferred
assert_context_contains "feature.txt"
assert_stderr_contains "conflicts in feature.txt"
git rev-parse -q --verify MERGE_HEAD >/dev/null && fail "a merge is left in progress"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "git status"
assert_eq "feature" "$(cat "$work/feature.txt")" "feature.txt"

case_begin "uncommitted tracked changes skip the merge and name the file"
new_case
head=$(git rev-parse HEAD)
push_base other.txt other
echo dirty >> "$work/feature.txt"
run_merge
assert_exit 0
assert_marker base_merge_skipped
assert_context_contains "feature.txt"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
[ -f "$work/other.txt" ] && fail "the base was merged into a dirty tree"

case_begin "a base branch missing on origin skips the merge"
new_case
run_merge FEATURE_BASE_BRANCH=no-such-branch
assert_exit 0
assert_marker base_merge_skipped
assert_stderr_contains "no-such-branch"

case_begin "a failed fetch skips the merge"
new_case
git -C "$work" remote set-url origin "$work/does-not-exist.git"
run_merge
assert_exit 0
assert_marker base_merge_skipped
assert_context_contains "git fetch origin main failed"

case_begin "an empty base skips the merge"
new_case
run_merge FEATURE_BASE_BRANCH=
assert_exit 0
assert_marker base_merge_skipped
assert_context_contains "no base branch"

case_begin "an unfilled template base skips the merge"
new_case
run_merge 'FEATURE_BASE_BRANCH={{feature_base_branch}}'
assert_exit 0
assert_marker base_merge_skipped
assert_context_contains "no base branch"

finish

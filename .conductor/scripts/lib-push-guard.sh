#!/usr/bin/env bash
# The branch guard and explicit lease shared by push.sh and push-rebased.sh (#3630).
# Source this file after lib-path.sh: source "$(lib_path lib-push-guard.sh)"
#
# push_guard_branch
#   Sets PUSH_BRANCH to the current branch, or prints an "ERROR: ... refusing to
#   push" line on stderr and returns 1 when HEAD is detached, on the base branch
#   (FEATURE_BASE_BRANCH, else CONDUCTOR_FEATURE_BASE_BRANCH, else main), or on a
#   branch other than the run's (WORKTREE_BRANCH, else CONDUCTOR_WORKTREE_BRANCH).
#   The engine exports every run input with the CONDUCTOR_ prefix and conductor
#   injects feature_base_branch and worktree_branch into each worktree run, so the
#   workflows need no env. With no expected branch the last check is skipped, so a
#   script run by hand still works. A force-push from the wrong checkout would
#   rewrite the base branch or someone else's branch.
#
# push_with_lease [extra git push args...]
#   Pushes HEAD:refs/heads/$PUSH_BRANCH with
#   --force-with-lease=$PUSH_BRANCH:<sha>, where <sha> is the commit this worktree
#   last saw on origin (refs/remotes/origin/$PUSH_BRANCH), or empty when there is
#   no tracking ref, which means the branch must not exist on origin yet. The bare
#   --force-with-lease reads the same tracking ref implicitly, but with no tracking
#   ref it has no expectation to check; the explicit form makes "not on origin yet"
#   the rule for a first push. The explicit refspec keeps the pushed ref from
#   depending on push.default or upstream configuration. Writes git's output to
#   stdout and returns its status, through git_push_retry.

# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)"

PUSH_BRANCH=""

push_guard_branch() {
  local branch base expected
  branch=$(git rev-parse --abbrev-ref HEAD 2>/dev/null) || {
    echo "ERROR: cannot read the current branch — refusing to push" >&2
    return 1
  }
  base="${FEATURE_BASE_BRANCH:-${CONDUCTOR_FEATURE_BASE_BRANCH:-main}}"
  expected="${WORKTREE_BRANCH:-${CONDUCTOR_WORKTREE_BRANCH:-}}"
  if [ "$branch" = "HEAD" ]; then
    echo "ERROR: HEAD is detached — refusing to push" >&2
    return 1
  fi
  if [ "$branch" = "$base" ]; then
    echo "ERROR: current branch '$branch' is the base branch — refusing to push" >&2
    return 1
  fi
  if [ -n "$expected" ] && [ "$branch" != "$expected" ]; then
    echo "ERROR: current branch '$branch' != expected '$expected' — refusing to push" >&2
    return 1
  fi
  PUSH_BRANCH="$branch"
}

push_with_lease() {
  local expected_sha
  expected_sha=$(git rev-parse --verify --quiet "refs/remotes/origin/$PUSH_BRANCH" || true)
  git_push_retry -u --force-with-lease="$PUSH_BRANCH:$expected_sha" "$@" \
    origin "HEAD:refs/heads/$PUSH_BRANCH"
}

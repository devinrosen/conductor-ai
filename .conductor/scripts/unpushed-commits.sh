#!/usr/bin/env bash
# unpushed-commits.sh — is HEAD ahead of the commit this worktree last pushed? (#4170)
#
# iterate-pr runs lint-fix after a rebase that pulled commits. lint-fix commits what it fixes,
# and that commit must reach the PR before review-pr reviews HEAD, or submit-review finds the
# reviewed commit missing from the PR. iterate-pr runs this step after that lint-fix and pushes
# (hook-before-push, then push-lint-fix) only when it emits has_unpushed_commits, so a lint-fix
# that commits nothing pushes nothing.
#
# Compares HEAD with refs/remotes/origin/<branch>, the ref push_with_lease updates and leases
# on. It does not fetch: rebase-worktree has just pushed through push_with_lease.
#
# Fails toward pushing: a detached HEAD, a missing tracking ref or a git error also emits
# has_unpushed_commits, with the reason in the context, so the push step's guard reports the
# real problem instead of a review running on a head that may not be on the PR.
set -euo pipefail

emit() { # MARKERS_JSON CONTEXT
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --arg c "$2" '{markers: $m, context: $c}')"
}
unpushed() { emit '["has_unpushed_commits"]' "$1"; exit 0; }

branch=$(git rev-parse --abbrev-ref HEAD 2>/dev/null) || unpushed "could not read the current branch; pushing to let the push guard check"
[ "$branch" != "HEAD" ] || unpushed "HEAD is detached; pushing to let the push guard check"

tracking="refs/remotes/origin/$branch"
git rev-parse --verify --quiet "$tracking" >/dev/null \
  || unpushed "$branch has no tracking ref $tracking; pushing it"

count=$(git rev-list --count "$tracking..HEAD" 2>/dev/null) \
  || unpushed "could not compare HEAD with $tracking; pushing to let the push guard check"

if [ "$count" -eq 0 ]; then
  emit '[]' "nothing to push: $branch matches $tracking"
  exit 0
fi

shas=$(git rev-list --abbrev-commit "$tracking..HEAD" | tr '\n' ' ')
unpushed "$count commit(s) on $branch not pushed: ${shas% }"

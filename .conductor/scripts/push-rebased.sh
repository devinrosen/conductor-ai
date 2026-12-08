#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
source "$(lib_path lib-push-guard.sh)"

# Refuse the base branch, a detached HEAD or another branch than the run's, and
# lease on the commit this worktree last saw (#3630). On a failed push, show
# git's output before exiting rather than losing it in the substitution.
push_guard_branch || exit 1
push_output=$(push_with_lease) || {
  status=$?
  echo "$push_output"
  exit "$status"
}
echo "$push_output"
branch="$PUSH_BRANCH"

cat <<EOF
<<<FLOW_OUTPUT>>>
{"markers": ["pulled_new_commits"], "context": "Pushed rebased branch: $branch"}
<<<END_FLOW_OUTPUT>>>
EOF

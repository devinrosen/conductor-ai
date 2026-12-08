#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
source "$(lib_path lib-push-guard.sh)"

# Refuse the base branch, a detached HEAD or another branch than the run's, and
# lease on the commit this worktree last saw (#3630).
push_guard_branch || exit 1

# Retries a transient SSH or transport failure (#3306). On a failed push,
# show git's output before exiting rather than losing it in the substitution.
# GIT_PUSH_ATTEMPTS_FILE records the attempt count, which the substitution's
# subshell can't hand back in a variable.
attempts_file=$(mktemp "${TMPDIR:-/tmp}/push_attempts.XXXXXXXXXX")
trap 'rm -f "$attempts_file"' EXIT
push_output=$(GIT_PUSH_ATTEMPTS_FILE="$attempts_file" push_with_lease) || {
  status=$?
  echo "$push_output"
  exit "$status"
}
echo "$push_output"
attempts=$(cat "$attempts_file" 2>/dev/null || echo 1)

echo "Pushed branch: $PUSH_BRANCH"

# After a retry, "Everything up-to-date" can mean an earlier attempt pushed the
# commits before its connection dropped, so only a first-attempt no-op counts.
if [ "${attempts:-1}" -le 1 ] && echo "$push_output" | grep -q "Everything up-to-date"; then
  output='{"markers": []}'
else
  output='{"markers": ["pushed_new_commits"]}'
fi
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"

#!/usr/bin/env bash
set -uo pipefail

err_pr=$(mktemp)
err_auto=$(mktemp)
err_merge=$(mktemp)
trap 'rm -f "$err_pr" "$err_auto" "$err_merge"' EXIT

# Resolve PR number and current state. A failed lookup stops the script: going
# on with empty values would attempt a merge of nothing (#3537).
if ! PR_NUMBER=$(gh pr view --json number -q .number 2>"$err_pr") || [ -z "${PR_NUMBER}" ]; then
  echo "ERROR: could not read the PR number" >&2
  cat "$err_pr" >&2
  exit 1
fi
if ! PR_STATE=$(gh pr view --json state -q .state 2>"$err_pr") || [ -z "${PR_STATE}" ]; then
  echo "ERROR: could not read the state of PR #${PR_NUMBER}" >&2
  cat "$err_pr" >&2
  exit 1
fi

# Attempt merge only if not already merged.
# Ignore the exit code of the merge commands — the state re-check below is
# authoritative. This avoids failures from:
#   - "already merged" errors when auto-merge fires before this script runs
#   - git worktree conflicts when --delete-branch tries to checkout main
# Their stderr is kept and printed if the PR still isn't merged, so a refusal
# (branch protection, failing checks, permissions) can be debugged.
if [ "${PR_STATE}" != "MERGED" ]; then
  gh pr merge --auto --squash --delete-branch 2>"$err_auto" \
    || gh pr merge --squash --delete-branch 2>"$err_merge" \
    || true

  if ! PR_STATE=$(gh pr view --json state -q .state 2>"$err_pr") || [ -z "${PR_STATE}" ]; then
    echo "ERROR: could not re-check the state of PR #${PR_NUMBER} after the merge" >&2
    cat "$err_pr" >&2
    exit 1
  fi
fi

if [ "${PR_STATE}" != "MERGED" ]; then
  echo "ERROR: PR #${PR_NUMBER} was not merged" >&2
  echo "gh pr merge --auto:" >&2
  cat "$err_auto" >&2
  echo "gh pr merge:" >&2
  cat "$err_merge" >&2
  exit 1
fi

echo "Merged PR #${PR_NUMBER}"

# Close linked issue if TICKET_NUMBER was provided and is a valid number
if [ -n "${TICKET_NUMBER:-}" ] && [[ "${TICKET_NUMBER}" =~ ^#?[0-9]+$ ]]; then
  ISSUE_NUMBER="${TICKET_NUMBER#\#}"
  if ! gh issue close "${ISSUE_NUMBER}"; then
    # An issue that is already closed (for example by close-linked-issues.yml)
    # counts as done, whatever this gh version's exit status for it.
    issue_state=$(gh issue view "${ISSUE_NUMBER}" --json state -q .state 2>/dev/null || true)
    if [ "${issue_state}" != "CLOSED" ]; then
      echo "ERROR: PR #${PR_NUMBER} merged, but could not close issue #${ISSUE_NUMBER}" >&2
      exit 1
    fi
  fi
  if ! gh issue comment "${ISSUE_NUMBER}" --body "Closed by #${PR_NUMBER} (merged)."; then
    echo "ERROR: PR #${PR_NUMBER} merged, but could not comment on issue #${ISSUE_NUMBER}" >&2
    exit 1
  fi
  echo "Closed issue #${ISSUE_NUMBER}"
else
  echo "TICKET_NUMBER not set or invalid — skipping issue close."
fi

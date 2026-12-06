#!/usr/bin/env bash
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
source "$(lib_path lib-gh-retry.sh)" || exit 1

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
  # Resuming after the close or the comment must not repeat either (#3538).
  issue_state=$(gh issue view "${ISSUE_NUMBER}" --json state -q .state 2>/dev/null || true)
  if [ "${issue_state}" = "CLOSED" ]; then
    echo "Issue #${ISSUE_NUMBER} already closed"
  elif ! gh issue close "${ISSUE_NUMBER}"; then
    # An issue that is already closed (for example by close-linked-issues.yml)
    # counts as done, whatever this gh version's exit status for it.
    issue_state=$(gh issue view "${ISSUE_NUMBER}" --json state -q .state 2>/dev/null || true)
    if [ "${issue_state}" != "CLOSED" ]; then
      echo "ERROR: PR #${PR_NUMBER} merged, but could not close issue #${ISSUE_NUMBER}" >&2
      exit 1
    fi
  fi

  if ! OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner 2>"$err_pr") || [ -z "${OWNER_REPO}" ]; then
    echo "ERROR: PR #${PR_NUMBER} merged, but could not resolve the repository" >&2
    cat "$err_pr" >&2
    exit 1
  fi
  marker="<!-- conductor:closed-by:${PR_NUMBER} -->"
  legacy="Closed by #${PR_NUMBER} (merged)."
  if ! comments=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/issues/${ISSUE_NUMBER}/comments" 2>"$err_pr"); then
    echo "ERROR: PR #${PR_NUMBER} merged, but could not list the comments of issue #${ISSUE_NUMBER}" >&2
    cat "$err_pr" >&2
    exit 1
  fi
  # The legacy text (no marker) counts, so a resume right after an upgrade doesn't duplicate.
  if ! existing=$(printf '%s\n' "$comments" | jq -s --arg m "$marker" --arg l "$legacy" \
      '[add // [] | .[] | (.body // "") as $b | select(($b | contains($m)) or ($b | gsub("^\\s+|\\s+$"; "")) == $l)] | length' 2>"$err_pr"); then
    echo "ERROR: PR #${PR_NUMBER} merged, but could not read the comments of issue #${ISSUE_NUMBER}" >&2
    cat "$err_pr" >&2
    exit 1
  fi
  if [ "${existing}" -gt 0 ]; then
    echo "Issue #${ISSUE_NUMBER} already has the closed-by comment; not posting another." >&2
  elif ! gh issue comment "${ISSUE_NUMBER}" --body "${legacy}

${marker}"; then
    echo "ERROR: PR #${PR_NUMBER} merged, but could not comment on issue #${ISSUE_NUMBER}" >&2
    exit 1
  fi
  echo "Closed issue #${ISSUE_NUMBER}"
else
  echo "TICKET_NUMBER not set or invalid — skipping issue close."
fi

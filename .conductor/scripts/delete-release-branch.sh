#!/usr/bin/env bash
# delete-release-branch.sh — the `release` workflow's step after hook-release-after-merge (#4783):
# deletes release/<version> on origin and in the registered checkout, now that
# confirm-release-merged has shown that the release PR merged at the approved head.
#
# On origin it deletes the branch with a lease on the approved head:
#   git push origin --delete --force-with-lease=refs/heads/<branch>:<approved head> refs/heads/<branch>
# and keeps it, saying why, when its tip isn't the approved head (something was pushed after the
# merge), when an open PR has it as its base (deleting a PR's base closes the PR) or its head,
# when gh can't tell, or when origin refuses the push (a branch rule such as this repo's
# "Protect release branches", which only admins may bypass).
# Locally (a conductor worktree shares its refs with the registered checkout) it deletes
# refs/heads/<branch> when no worktree has it checked out and all its commits are in the approved
# head, leased on the commit it read. This part runs whatever origin's outcome was.
#
# It never fails: a branch that is gone already counts as done, so a resume passes, and each
# branch it keeps or can't delete ends in release_manual_step, which release-done prints.
# With DELETES_BRANCH=false ([release] deletes_branch = false) both stay, with no manual step.
# A dry run runs no gh and no git write, and prints what it would delete.
#
# Env: RELEASE_BRANCH (release/<version>), APPROVED_HEAD, REPO (owner/name), DELETES_BRANCH
#      (false keeps both branches; anything else, empty included, means true), DRY_RUN,
#      REMOTE (default origin).
# Emits: release_manual_step ("" when nothing is left to do) and release_branch_deleted (true
# when the branch is gone from origin, deleted now or before).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"

B=${RELEASE_BRANCH:-}
APPROVED_HEAD=${APPROVED_HEAD:-}
REPO=${REPO:-}
DELETES_BRANCH=${DELETES_BRANCH:-}
DRY_RUN=${DRY_RUN:-}
REMOTE=${REMOTE:-origin}
SHORT="${APPROVED_HEAD:0:7}"

emit() { # CONTEXT MANUAL_STEP DELETED
  local c
  c=$(release_flat "$1")
  printf '%s\n' "${c}" >&2
  jq -n --arg c "${c}" --arg m "$(release_flat "$2")" --arg d "$3" \
    '{markers: [], context: $c, release_manual_step: $m, release_branch_deleted: $d}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

[[ "${B}" =~ ^release/[^[:space:]]+$ ]] \
  || emit "No release branch to delete (got '${B}')." \
    "Delete the release branch by hand: the run did not name it (got '${B}')." false

if [ "${DELETES_BRANCH}" = "false" ]; then
  emit "Kept ${B} on ${REMOTE} and in the checkout: [release] deletes_branch = false." "" false
fi

# LOCAL_WHY — why the local branch must stay; "" when it can go (or doesn't exist: LOCAL_SHA "").
local_check() {
  LOCAL_SHA=$(git rev-parse --verify --quiet "refs/heads/${B}^{commit}") || LOCAL_SHA=""
  LOCAL_WHY=""
  [ -n "${LOCAL_SHA}" ] || return 0
  local wt
  wt=$(git worktree list --porcelain 2>/dev/null | awk -v b="branch refs/heads/${B}" '
    /^worktree / { p = substr($0, 10) } $0 == b { print p; exit }')
  if [ -n "${wt}" ]; then
    LOCAL_WHY="it is checked out in ${wt}"
  elif ! git cat-file -e "${APPROVED_HEAD}^{commit}" 2>/dev/null; then
    LOCAL_WHY="the approved head ${SHORT:-(none)} isn't in the checkout to compare it with"
  elif ! git merge-base --is-ancestor "${LOCAL_SHA}" "${APPROVED_HEAD}"; then
    LOCAL_WHY="it has $(git rev-list --count "${APPROVED_HEAD}..${LOCAL_SHA}" 2>/dev/null || echo some) commit(s) not in the approved head ${SHORT}"
  fi
}

if [ "${DRY_RUN}" = "true" ]; then
  local_check
  MSG="[dry run] would delete ${B} on ${REMOTE}, leased on the approved head${SHORT:+ ${SHORT}}, if no open PR has it as its base or head."
  if [ -z "${LOCAL_SHA}" ]; then
    MSG="${MSG} There is no local ${B}."
  elif [ -z "${LOCAL_WHY}" ]; then
    MSG="${MSG} It would delete the local ${B} (at ${LOCAL_SHA:0:7})."
  else
    MSG="${MSG} It would keep the local ${B}: ${LOCAL_WHY}."
  fi
  emit "${MSG}" "" false
fi

if ! [[ "${APPROVED_HEAD}" =~ ^[0-9a-f]{40}$ ]] || ! [[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]]; then
  emit "Kept ${B} on ${REMOTE} and in the checkout: the run has no approved head or repository to check it against." \
    "Delete ${B} by hand once the release is merged: the run has no approved head or repository to check it against (\`git push ${REMOTE} --delete ${B}\`, then \`git branch -D ${B}\`)." false
fi

# --- origin -------------------------------------------------------------------------------------
REMOTE_WHY=""
DELETED=false
REMOTE_NOTE=""
remote_part() {
  local tip base head prs out line
  if ! tip=$(git ls-remote --heads "${REMOTE}" "refs/heads/${B}" 2>&1); then
    REMOTE_WHY="could not read ${REMOTE}: $(printf '%s' "${tip}" | head -n 1)"
    return
  fi
  tip=$(printf '%s\n' "${tip}" | awk 'NF { print $1; exit }')
  if [ -z "${tip}" ]; then
    DELETED=true; REMOTE_NOTE="${B} is already gone from ${REMOTE}."
    return
  fi
  if [ "${tip}" != "${APPROVED_HEAD}" ]; then
    REMOTE_WHY="its tip ${tip:0:7} isn't the approved head ${SHORT}: something was pushed after the merge"
    return
  fi
  if ! base=$(gh_retry gh pr list --repo "${REPO}" --base "${B}" --state open --json number) \
    || ! head=$(gh_retry gh pr list --repo "${REPO}" --head "${B}" --state open --json number); then
    REMOTE_WHY="could not check for open PRs on it"
    return
  fi
  prs=$(jq -rn --argjson b "${base}" --argjson h "${head}" \
    '[ ($b[] | "#\(.number) (base)"), ($h[] | "#\(.number) (head)") ] | join(", ")' 2>/dev/null) \
    || { REMOTE_WHY="could not read the open PRs on it"; return; }
  if [ -n "${prs}" ]; then
    REMOTE_WHY="open PRs use it: ${prs}; deleting a PR's base closes the PR"
    return
  fi
  if out=$(git push "${REMOTE}" --delete \
    "--force-with-lease=refs/heads/${B}:${APPROVED_HEAD}" "refs/heads/${B}" 2>&1); then
    DELETED=true; REMOTE_NOTE="Deleted ${B} on ${REMOTE} (it was at ${SHORT})."
    return
  fi
  line=$(printf '%s\n' "${out}" | grep -E '^(remote: |error: |fatal: |! )' | grep -v '^remote: *$' | head -n 1)
  REMOTE_WHY="${REMOTE} refused the delete (${line:-$(printf '%s' "${out}" | head -n 1)}); a branch rule may forbid deleting release branches, and only admins may bypass it"
}
remote_part

# --- the checkout -------------------------------------------------------------------------------
local_check
LOCAL_NOTE=""
if [ -z "${LOCAL_SHA}" ]; then
  LOCAL_NOTE="There is no local ${B}."
elif [ -z "${LOCAL_WHY}" ]; then
  if git update-ref -d "refs/heads/${B}" "${LOCAL_SHA}" 2>/dev/null; then
    LOCAL_NOTE="Deleted the local ${B} (it was at ${LOCAL_SHA:0:7})."
  else
    LOCAL_WHY="git could not delete it"
  fi
fi

CONTEXT="${REMOTE_NOTE:-Kept ${B} on ${REMOTE}: ${REMOTE_WHY}.}"
CONTEXT="${CONTEXT} ${LOCAL_NOTE:-Kept the local ${B}: ${LOCAL_WHY}.}"
STEP=""
if [ -n "${REMOTE_WHY}" ]; then
  STEP="Delete ${B} on ${REMOTE} by hand once nothing needs it: ${REMOTE_WHY} (\`git push ${REMOTE} --delete ${B}\`)."
fi
if [ -n "${LOCAL_WHY}" ]; then
  STEP="${STEP:+${STEP} }Delete the local ${B} in the registered checkout once nothing needs it: ${LOCAL_WHY} (\`git branch -D ${B}\`)."
fi
emit "${CONTEXT}" "${STEP}" "${DELETED}"

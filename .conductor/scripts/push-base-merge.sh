#!/usr/bin/env bash
# push-base-merge.sh — verify-and-merge: checks and pushes the base merge that the
# resolve-base-merge agent made (#3855). The review and the acceptance check run after it, on
# the pushed head.
#
# Accepts exactly one new commit: a merge of origin/BASE_BRANCH into HEAD_SHA, with no conflict
# markers in the files it resolved and a clean worktree, while the PR's head is still HEAD_SHA
# (or already the merge). Anything else refuses, and nothing is pushed. Safe to run twice: the second push has nothing to do.
#
# Env vars: HEAD_SHA (the head before the merge, from sync-base or check-pr-ready), PR_NUMBER,
# BASE_BRANCH, DRY_RUN, and two optional ones (#3869):
# - CONFLICT_FILES: the conflicting files, as check-pr-ready's conflict_files. The refusals for a
#   merge that wasn't resolved, or that left conflict markers, name them.
# - RESTORE_ON_REFUSE (true or false, default false; anything else fails): "true" restores the
#   checkout to HEAD_SHA before a refusal: it aborts a merge in progress and resets to HEAD_SHA
#   when HEAD is HEAD_SHA or descends from it. A conflict found at the start of verify-and-merge
#   passes it, so a refused resolution leaves the branch as the PR has it and a retry starts
#   clean. sync-base's path leaves the attempt for the person, as before.
# Emits head_sha, the new head.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
stop() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
case "${BASE_BRANCH:-}" in "" | *"{{"*) fail "no base branch" ;; esac
RESTORE_ON_REFUSE="${RESTORE_ON_REFUSE:-false}"
case "${RESTORE_ON_REFUSE}" in true | false) ;; *) fail "RESTORE_ON_REFUSE must be true or false, got '${RESTORE_ON_REFUSE}'" ;; esac
CONFLICT_FILES="${CONFLICT_FILES:-}"
[[ "${CONFLICT_FILES}" == *"{{"* ]] && CONFLICT_FILES=""
IN_FILES=""
[ -z "${CONFLICT_FILES}" ] || IN_FILES=" (conflicts in: ${CONFLICT_FILES})"

# refuse REASON: with RESTORE_ON_REFUSE, put the checkout back on HEAD_SHA first (header). Git's
# own output goes to /dev/null, so FLOW_STOP stays the last stderr line.
refuse() {
  local note="" err="" unrestored="; the checkout could not be restored to ${HEAD_SHA:0:7}"
  if [ "${RESTORE_ON_REFUSE}" = "true" ]; then
    if [ -f "$(git rev-parse --git-path MERGE_HEAD)" ]; then
      err=$(git merge --abort 2>&1) || note="${unrestored} (merge --abort failed: ${err:0:200})"
    fi
    if git merge-base --is-ancestor "${HEAD_SHA}" HEAD 2>/dev/null; then
      err=$(git reset --hard --quiet "${HEAD_SHA}" 2>&1) || note="${unrestored} (reset failed: ${err:0:200})"
    else
      note="${unrestored}: HEAD does not descend from it"
    fi
  fi
  stop "$@${note}"
}

emit() { # SHA CONTEXT
  jq -n --arg sha "$1" --arg ctx "$2" '{markers: [], context: $ctx, head_sha: $sha}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}
if [ "${DRY_RUN:-}" = "true" ]; then
  emit "${HEAD_SHA}" "dry run: would push the merge of ${BASE_BRANCH}"
fi

BY_HAND="merge ${BASE_BRANCH} into the branch by hand, then run verify-and-merge again"
HEAD=$(git rev-parse HEAD)
[ ! -f "$(git rev-parse --git-path MERGE_HEAD)" ] \
  || refuse "the merge of ${BASE_BRANCH} was left unfinished${IN_FILES}; ${BY_HAND}"
[ "${HEAD}" != "${HEAD_SHA}" ] \
  || refuse "the conflicts with ${BASE_BRANCH} were not resolved${IN_FILES}; ${BY_HAND}"
read -r -a LINE <<<"$(git rev-list --parents -n 1 HEAD)"
if [ "${#LINE[@]}" -ne 3 ] || [ "${LINE[1]}" != "${HEAD_SHA}" ] \
  || ! git merge-base --is-ancestor "${LINE[2]}" "origin/${BASE_BRANCH}"; then
  refuse "the head ${HEAD:0:7} is not one merge of ${BASE_BRANCH} into ${HEAD_SHA:0:7}; ${BY_HAND}"
fi
[ -z "$(git status --porcelain)" ] \
  || refuse "the merge of ${BASE_BRANCH} left uncommitted changes ($(dirty_files)); ${BY_HAND}"

# --cc lists the files that differ from both parents: those the merge resolved.
RESOLVED=$(mktemp "${TMPDIR:-/tmp}/base_merge.XXXXXX")
trap 'rm -f "${RESOLVED}"' EXIT
git diff-tree --no-commit-id --cc --name-only -r -z HEAD > "${RESOLVED}" \
  || fail "could not list the files the merge of ${BASE_BRANCH} resolved"
MARKED=""
while IFS= read -r -d '' file; do
  if git show "HEAD:${file}" 2>/dev/null | grep -aE '^(<{7}|>{7})( |$)' >/dev/null; then
    MARKED="${MARKED}${MARKED:+, }${file}"
  fi
done < "${RESOLVED}"
[ -z "${MARKED}" ] || refuse "conflict markers are left in ${MARKED}${IN_FILES}; ${BY_HAND}"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --json headRefName,headRefOid) \
  || fail "could not read PR #${PR_NUMBER}"
HEAD_BRANCH=$(printf '%s' "${PR}" | jq -er '.headRefName') || fail "could not read PR #${PR_NUMBER}"
PR_HEAD=$(printf '%s' "${PR}" | jq -er '.headRefOid') || fail "could not read PR #${PR_NUMBER}"
# A push would restore commits that were force-pushed away while the agent worked.
[ "${PR_HEAD}" = "${HEAD_SHA}" ] || [ "${PR_HEAD}" = "${HEAD}" ] \
  || refuse "PR #${PR_NUMBER} changed while the merge of ${BASE_BRANCH} was resolved; run verify-and-merge again"
PUSH_OUT=$(git_push_retry origin "HEAD:refs/heads/${HEAD_BRANCH}") \
  || fail "resolved the merge of ${BASE_BRANCH} but the push failed: ${PUSH_OUT}"
emit "${HEAD}" "Pushed the merge of ${BASE_BRANCH} with its conflicts resolved (new head ${HEAD:0:7})."

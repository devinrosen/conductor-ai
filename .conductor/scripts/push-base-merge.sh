#!/usr/bin/env bash
# push-base-merge.sh — verify-and-merge: checks and pushes the base merge that the
# resolve-base-merge agent made (#3855). The review and the acceptance check run after it, on
# the pushed head.
#
# Accepts exactly one new commit: a merge of origin/BASE_BRANCH into HEAD_SHA, with no conflict
# markers left in the files it resolved and a clean worktree, while the PR's head is still
# HEAD_SHA (or already the merge). A marker-shaped line counts as left only when the merge has it
# more often than either parent, so such lines kept as data (test fixtures) don't count.
# It also compares the merge with git's own merge of the two parents (#4407): more than
# MAX_LOST_LINES lines that git's merge has outside the conflicts it reported, lost in one file,
# or a file deleted outside a conflict, is refused. Smaller changes outside the conflicts go on,
# and outside_conflicts lists their files for the review. A file this branch added that the merge
# renamed within its folder, a renumbered migration (#4539), is not a deletion: it goes on and is
# listed as "<old> (renamed to <new>)", unless more than MAX_LOST_LINES lines are lost between the
# two. Anything else refuses, and nothing is pushed. Safe to run twice: the second push has nothing to do.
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
# Emits head_sha, the new head, and outside_conflicts: the files the merge changed outside the
# conflicts git reported, comma-separated, each with the lines it removed there (empty for none).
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
# shellcheck source=lib-base-merge.sh
source "$(lib_path lib-base-merge.sh)"

# The most lines one file may lose outside the conflicts git reported (#4407). Ordinary edits
# there, a version bump or a renamed call, stay far below it; the loss that prompted the check
# was 1,237 lines from one file.
MAX_LOST_LINES=20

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

# Every emit sets outside_conflicts, because an output variable keeps its value across iterations.
emit() { # SHA CONTEXT [OUTSIDE_CONFLICTS]
  jq -n --arg sha "$1" --arg ctx "$2" --arg outside "${3:-}" \
    '{markers: [], context: $ctx, head_sha: $sha, outside_conflicts: $outside}' \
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
# marker_lines TAG REV FILE — FILE's marker-shaped lines at REV, each prefixed with "TAG ".
marker_lines() {
  { git cat-file blob "$2:$3" 2>/dev/null || true; } | { LC_ALL=C grep -aE '^(<{7}|>{7})( |$)' || true; } \
    | LC_ALL=C awk -v tag="$1" '{ print tag " " $0 }'
}
# A marker-shaped line is left when the merge has it more often than the parent that has it most:
# each distinct line is counted on its own, so markers kept as data in a parent pass, and an
# agent's own leftover markers don't, even when the file has the same text as data.
MARKED=""
while IFS= read -r -d '' file; do
  if { marker_lines 0 HEAD "${file}"; marker_lines 1 HEAD^1 "${file}"; marker_lines 2 HEAD^2 "${file}"; } \
    | LC_ALL=C awk '{ k = substr($0, 3); c[substr($0, 1, 1) SUBSEP k]++; keys[k] = 1 }
        END { for (k in keys) if (c["0" SUBSEP k] > c["1" SUBSEP k] + 0 && c["0" SUBSEP k] > c["2" SUBSEP k] + 0) found = 1
              exit !found }'; then
    MARKED="${MARKED}${MARKED:+, }${file}"
  fi
done < "${RESOLVED}"
[ -z "${MARKED}" ] || refuse "conflict markers are left in ${MARKED}${IN_FILES}; ${BY_HAND}"

# Lines git's own merge has outside the conflicts it reported, which this merge lost (#4407).
outside_conflict_changes HEAD \
  || fail "could not compare the merge of ${BASE_BRANCH} with git's own (${BASE_MERGE_ERROR})"
TOO_MANY=""
while IFS=$'\t' read -r path lost; do
  [ -n "${path}" ] || continue
  if [ "${lost}" = deleted ]; then
    TOO_MANY="${TOO_MANY}${TOO_MANY:+, }${path} (deleted)"
  elif [ "${lost}" -gt "${MAX_LOST_LINES}" ]; then
    TOO_MANY="${TOO_MANY}${TOO_MANY:+, }${path} (${lost} lines)"
  fi
done <<<"${OUTSIDE_LOST}"
# A renamed file of this branch (#4539): the lines lost between the old and the new file count.
RENAMED=""
while IFS=$'\t' read -r path new lost; do
  [ -n "${path}" ] || continue
  if [ "${lost}" -gt "${MAX_LOST_LINES}" ]; then
    TOO_MANY="${TOO_MANY}${TOO_MANY:+, }${path} (renamed to ${new}, ${lost} lines)"
  else
    RENAMED="${RENAMED}${RENAMED:+, }${path} (renamed to ${new})"
  fi
done <<<"${OUTSIDE_RENAMED}"
[ -z "${TOO_MANY}" ] \
  || refuse "the merge of ${BASE_BRANCH} removes lines outside the conflicts git reported: ${TOO_MANY}${IN_FILES}; ${BY_HAND}"
OUTSIDE=""
while IFS=$'\t' read -r path lost; do
  [ -n "${path}" ] || continue
  case "${lost}" in
    0) OUTSIDE="${OUTSIDE}${OUTSIDE:+, }${path}" ;;
    1) OUTSIDE="${OUTSIDE}${OUTSIDE:+, }${path} (1 line removed)" ;;
    *) OUTSIDE="${OUTSIDE}${OUTSIDE:+, }${path} (${lost} lines removed)" ;;
  esac
done <<<"${OUTSIDE_CHANGED}"
[ -z "${RENAMED}" ] || OUTSIDE="${OUTSIDE}${OUTSIDE:+, }${RENAMED}"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --json headRefName,headRefOid) \
  || fail "could not read PR #${PR_NUMBER}"
HEAD_BRANCH=$(printf '%s' "${PR}" | jq -er '.headRefName') || fail "could not read PR #${PR_NUMBER}"
PR_HEAD=$(printf '%s' "${PR}" | jq -er '.headRefOid') || fail "could not read PR #${PR_NUMBER}"
# A push would restore commits that were force-pushed away while the agent worked.
[ "${PR_HEAD}" = "${HEAD_SHA}" ] || [ "${PR_HEAD}" = "${HEAD}" ] \
  || refuse "PR #${PR_NUMBER} changed while the merge of ${BASE_BRANCH} was resolved; run verify-and-merge again"
PUSH_OUT=$(git_push_retry origin "HEAD:refs/heads/${HEAD_BRANCH}") \
  || fail "resolved the merge of ${BASE_BRANCH} but the push failed: ${PUSH_OUT}"
ALSO=""
[ -z "${OUTSIDE}" ] || ALSO=" It also changed lines outside the conflicts in: ${OUTSIDE}."
emit "${HEAD}" "Pushed the merge of ${BASE_BRANCH} with its conflicts resolved (new head ${HEAD:0:7}).${ALSO}" "${OUTSIDE}"

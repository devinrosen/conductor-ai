#!/usr/bin/env bash
# Tells a merge of the PR's base branch from any other commit. Shared by check-pr-ready.sh
# (#3452) and sync-base.sh (#3855).
# Source this file after lib-path.sh: source "$(lib_path lib-base-merge.sh)"
#
# base_merges_since FROM HEAD BASE
#   Are the commits between FROM and HEAD (following first parents) all merges whose other
#   parents are on origin/BASE? Sets BASE_MERGES to the merge commits, newest first, one per
#   line. Returns
#     0  yes, and there is at least one
#     1  no: FROM is an ancestor of HEAD, but there is another commit, or none at all
#     2  FROM is not an ancestor of HEAD (the branch was rebased or force-pushed)
#     3  git failed, for example on an unknown commit; BASE_MERGE_ERROR says how
#
# is_ancestor A B
#   Is commit A an ancestor of B (or B itself)? Returns 0 yes, 1 no, and 3 when git can't tell,
#   with BASE_MERGE_ERROR saying why.
#
# is_clean_base_merge COMMIT
#   Does the merge commit hold exactly what git makes of its two parents? False when someone
#   resolved a conflict or edited a file in it, and also when git can't tell (before 2.38, or
#   more than two parents): then it counts as edited, which is the careful answer.
#
# hand_changed_files COMMIT
#   Sets HAND_CHANGED_FILES to the files a merge commit holds someone's own changes to, one per
#   line: every file git couldn't merge by itself, also when one side was taken whole, and every
#   file that differs from git's own merge. Empty for a clean merge. Returns 1 when git can't
#   tell (before 2.38, or not two parents); BASE_MERGE_ERROR says why.

BASE_MERGES=""
BASE_MERGE_ERROR=""
HAND_CHANGED_FILES=""

is_ancestor() {
  local out rc=0
  out=$(git merge-base --is-ancestor "$1" "$2" 2>&1) || rc=$?
  case "${rc}" in
    0 | 1) return "${rc}" ;;
  esac
  BASE_MERGE_ERROR="${out:-git merge-base exited ${rc}}"
  return 3
}

base_merges_since() {
  local from="$1" head="$2" base="$3" line c first p oldest_first="" out rc=0
  BASE_MERGES=""
  BASE_MERGE_ERROR=""
  is_ancestor "${from}" "${head}" || { rc=$?; [ "${rc}" -eq 1 ] && return 2; return 3; }
  out=$(git rev-list --first-parent --parents "${from}..${head}" 2>&1) || rc=$?
  if [ "${rc}" -ne 0 ]; then
    BASE_MERGE_ERROR="${out}"
    return 3
  fi
  while read -r -a line; do
    [ "${#line[@]}" -ge 3 ] || return 1
    c="${line[0]}"
    first="${line[1]}"
    for p in "${line[@]:2}"; do
      is_ancestor "${p}" "origin/${base}" || return $?
    done
    BASE_MERGES="${BASE_MERGES}${BASE_MERGES:+$'\n'}${c}"
    oldest_first="${first}"
  done <<<"${out}"
  # FROM must be on the first-parent line itself, not only merged into it.
  [ "${oldest_first}" = "$(git rev-parse "${from}^{commit}")" ]
}

is_clean_base_merge() {
  local parents tree
  parents=$(git rev-list --parents -n 1 "$1") || return 1
  read -r -a parents <<<"${parents}"
  [ "${#parents[@]}" -eq 3 ] || return 1
  # Exits 1 on a conflict and 129 when git doesn't know --write-tree.
  tree=$(git merge-tree --write-tree "${parents[1]}" "${parents[2]}" 2>/dev/null) || return 1
  [ "${tree}" = "$(git rev-parse "$1^{tree}")" ]
}

# File names are read NUL-terminated, so git doesn't quote unusual ones; a newline in a name
# becomes "?".
hand_changed_files() {
  local parents out tree conflicted changed rc=0
  HAND_CHANGED_FILES=""
  BASE_MERGE_ERROR=""
  parents=$(git rev-list --parents -n 1 "$1" 2>&1) || { BASE_MERGE_ERROR="${parents}"; return 1; }
  read -r -a parents <<<"${parents}"
  if [ "${#parents[@]}" -ne 3 ]; then
    BASE_MERGE_ERROR="${1:0:7} is not a merge of two commits"
    return 1
  fi
  # Prints the tree, then the conflicted files. Exits 1 on a conflict and higher on an error.
  out=$(set -o pipefail
    git merge-tree --write-tree -z --name-only --no-messages "${parents[1]}" "${parents[2]}" 2>/dev/null \
      | tr '\n\0' '?\n') || rc=$?
  tree="${out%%$'\n'*}"
  if [ "${rc}" -gt 1 ] || ! [[ "${tree}" =~ ^[0-9a-f]{40,64}$ ]]; then
    BASE_MERGE_ERROR="git merge-tree exited ${rc} (this needs git 2.38 or later)"
    return 1
  fi
  conflicted=""
  [ "${out}" = "${tree}" ] || conflicted="${out#*$'\n'}"
  rc=0
  changed=$(set -o pipefail
    git diff-tree -r -z --no-renames --name-only "${tree}" "$1^{tree}" 2>/dev/null | tr '\n\0' '?\n') || rc=$?
  if [ "${rc}" -ne 0 ]; then
    BASE_MERGE_ERROR="git diff-tree exited ${rc}"
    return 1
  fi
  HAND_CHANGED_FILES=$(printf '%s\n%s\n' "${conflicted}" "${changed}" | awk 'NF' | sort -u)
}

#!/usr/bin/env bash
# Tells a merge of the PR's base branch from any other commit. Shared by check-pr-ready.sh
# (#3452), sync-base.sh (#3855) and push-base-merge.sh (#4407).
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
#
# outside_conflict_changes COMMIT
#   Compares a merge commit with git's own merge of its two parents (#4407): what did the person
#   or agent who made it change outside the conflicts git reported? The conflicts are the regions
#   between the markers git writes in the files it reports as conflicted, which carry the parents'
#   SHAs as labels, so lines that only look like markers (test data, say) are never taken for
#   one. Sets, one line per file, `path<TAB>N` or `path<TAB>deleted`:
#   - OUTSIDE_LOST: the files that lose lines git's merge has outside a conflict, with how many,
#     and the files git merged without a conflict that are gone ("deleted"). A conflicted file
#     that a parent doesn't have may go: that keeps one side of a modify/delete conflict. A
#     conflicted file both parents have loses all its lines outside the conflicts when it goes.
#   - OUTSIDE_CHANGED: every file changed outside a conflict, with the lines it lost (0 when it
#     only gained some, or is binary, or new).
#   - OUTSIDE_RENAMED (#4539): `old<TAB>new<TAB>N` per file this branch added that the merge
#     renamed, with the lines lost between the two (0 for a binary file). A pair counts when the
#     old file isn't conflicted and isn't in the base's parent (the second), the new one is in
#     neither parent and in the same folder, and git's rename detection pairs them: a renumbered
#     migration. Such a pair is in neither list above; the caller decides how many lost lines
#     it accepts.
#   Returns 1 when git can't tell (before 2.38, or not two parents); BASE_MERGE_ERROR says why.

BASE_MERGES=""
BASE_MERGE_ERROR=""
HAND_CHANGED_FILES=""
OUTSIDE_LOST=""
OUTSIDE_CHANGED=""
OUTSIDE_RENAMED=""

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

# _merge_of COMMIT — git's own merge of the two parents of COMMIT. Sets MERGE_PARENTS (the
# commit and its two parents), MERGE_TREE and MERGE_CONFLICTED (the conflicted file names, one
# per line), or BASE_MERGE_ERROR and returns 1. File names are read NUL-terminated, so git
# doesn't quote unusual ones; a newline in a name becomes "?". The merge style keeps git's
# regions to the two labelled markers and the separator; it changes no file name.
_merge_of() {
  local out rc=0
  MERGE_TREE=""
  MERGE_CONFLICTED=""
  BASE_MERGE_ERROR=""
  out=$(git rev-list --parents -n 1 "$1" 2>&1) || { BASE_MERGE_ERROR="${out}"; return 1; }
  read -r -a MERGE_PARENTS <<<"${out}"
  if [ "${#MERGE_PARENTS[@]}" -ne 3 ]; then
    BASE_MERGE_ERROR="${1:0:7} is not a merge of two commits"
    return 1
  fi
  # Prints the tree, then the conflicted files. Exits 1 on a conflict and higher on an error.
  out=$(set -o pipefail
    git -c merge.conflictStyle=merge merge-tree --write-tree -z --name-only --no-messages \
      "${MERGE_PARENTS[1]}" "${MERGE_PARENTS[2]}" 2>/dev/null | tr '\n\0' '?\n') || rc=$?
  MERGE_TREE="${out%%$'\n'*}"
  if [ "${rc}" -gt 1 ] || ! [[ "${MERGE_TREE}" =~ ^[0-9a-f]{40,64}$ ]]; then
    BASE_MERGE_ERROR="git merge-tree exited ${rc} (this needs git 2.38 or later)"
    return 1
  fi
  [ "${out}" = "${MERGE_TREE}" ] || MERGE_CONFLICTED="${out#*$'\n'}"
}

# _merge_diff_z FORMAT COMMIT — git's merge (MERGE_TREE) against COMMIT's tree, NUL-terminated;
# FORMAT is --name-only or --name-status. Sets BASE_MERGE_ERROR and returns 1 on a failure.
_merge_diff_z() {
  local rc=0
  git diff-tree -r -z --no-renames "$1" "${MERGE_TREE}" "$2^{tree}" 2>/dev/null || rc=$?
  if [ "${rc}" -ne 0 ]; then
    BASE_MERGE_ERROR="git diff-tree exited ${rc}"
    return 1
  fi
}

hand_changed_files() {
  local changed scratch
  HAND_CHANGED_FILES=""
  _merge_of "$1" || return 1
  scratch=$(mktemp "${TMPDIR:-/tmp}/hand_changed.XXXXXX") || { BASE_MERGE_ERROR="mktemp failed"; return 1; }
  # Not a pipe into tr: that would run _merge_diff_z in a subshell and lose its BASE_MERGE_ERROR.
  _merge_diff_z --name-only "$1" > "${scratch}" || { rm -f "${scratch}"; return 1; }
  changed=$(tr '\n\0' '?\n' < "${scratch}")
  rm -f "${scratch}"
  HAND_CHANGED_FILES=$(printf '%s\n%s\n' "${MERGE_CONFLICTED}" "${changed}" | awk 'NF' | sort -u)
}

# _outside_count P1 P2 MODE REGIONS_FILE [DIFF_FILE] — prints "LOST CHANGED BINARY" for one
# file. REGIONS_FILE is git's merge of the file (/dev/null when it had no conflict); a region
# runs from a line of 7 or more "<" labelled P1 to the next of ">" labelled P2. MODE "diff" reads
# DIFF_FILE, a -U0 diff from git's merge to the commit's; MODE "all" counts every line outside
# the regions, for a conflicted file that is gone. Portable awk: macOS has BSD awk.
_outside_count() {
  LC_ALL=C awk -v p1="$1" -v p2="$2" -v mode="$3" '
    function marker(line, ch, lab,   n, s) {
      n = 0
      while (substr(line, n + 1, 1) == ch) n++
      if (n < 7) return 0
      s = substr(line, n + 1)
      return s == " " lab || substr(s, 1, length(lab) + 2) == " " lab ":"
    }
    # A line of git merge is inside a region, markers included.
    function inside(k,   i) {
      for (i = 1; i <= nr; i++) if (rs[i] <= k && (re[i] == "" || k <= re[i])) return 1
      return 0
    }
    # An insertion after line k of git merge falls inside a region.
    function inserted_inside(k,   i) {
      for (i = 1; i <= nr; i++) if (rs[i] <= k && (re[i] == "" || k < re[i])) return 1
      return 0
    }
    FILENAME == ARGV[1] {
      lines = FNR
      if (!open && marker($0, "<", p1)) { open = 1; rs[++nr] = FNR; re[nr] = "" }
      else if (open && marker($0, ">", p2)) { open = 0; re[nr] = FNR }
      next
    }
    /^@@ / {
      cnt = split(substr($2, 2), o, ","); a = o[1] + 0; b = (cnt > 1) ? o[2] + 0 : 1
      cnt = split(substr($3, 2), n, ","); d = (cnt > 1) ? n[2] + 0 : 1
      touched = 0
      if (b == 0) touched = inserted_inside(a)
      else for (k = a; k < a + b; k++) { if (inside(k)) touched = 1; else lost++ }
      if (!touched && d > 0) changed = 1
      next
    }
    /^Binary files / { binary = 1 }
    END {
      if (mode == "all") for (k = 1; k <= lines; k++) if (!inside(k)) lost++
      print lost + 0, (changed || lost > 0) + 0, binary + 0
    }' "$4" "${5:-/dev/null}"
}

# _folder PATH — the folder of PATH, "." for one at the top.
_folder() {
  case "$1" in
    */*) printf '%s' "${1%/*}" ;;
    *) printf '.' ;;
  esac
}

# _outside_renames COMMIT TREE CONFLICTED P1 P2 SCRATCH — the pairs of outside_conflict_changes'
# OUTSIDE_RENAMED, from git's rename detection between git's merge (TREE) and COMMIT. Sets
# OUTSIDE_RENAMED, and RENAMED_FROM and RENAMED_TO (the old and new names, one per line), or
# BASE_MERGE_ERROR and returns 1.
_outside_renames() {
  local commit="$1" tree="$2" conflicted="$3" p1="$4" p2="$5" scratch="$6"
  local nl=$'\n' tab=$'\t' status old new old_name new_name lost binary rc=0
  RENAMED_FROM=""
  RENAMED_TO=""
  git diff-tree -r -z -M --name-status --diff-filter=R "${tree}" "${commit}^{tree}" \
    > "${scratch}/renames" 2>/dev/null || rc=$?
  if [ "${rc}" -ne 0 ]; then
    BASE_MERGE_ERROR="git diff-tree exited ${rc}"
    return 1
  fi
  while IFS= read -r -d '' status && IFS= read -r -d '' old && IFS= read -r -d '' new; do
    case "${status}" in R*) ;; *) continue ;; esac
    old_name=$(printf '%s' "${old}" | tr '\n' '?')
    new_name=$(printf '%s' "${new}" | tr '\n' '?')
    case "${nl}${conflicted}${nl}" in *"${nl}${old_name}${nl}"*) continue ;; esac
    ! git cat-file -e "${p2}:${old}" 2>/dev/null || continue
    ! git cat-file -e "${p1}:${new}" 2>/dev/null || continue
    ! git cat-file -e "${p2}:${new}" 2>/dev/null || continue
    [ "$(_folder "${old}")" = "$(_folder "${new}")" ] || continue
    if ! git diff -U0 --no-color --no-ext-diff --no-textconv "${tree}:${old}" "${commit}:${new}" \
        > "${scratch}/rename_diff" 2>/dev/null; then
      BASE_MERGE_ERROR="git diff of ${old_name} and ${new_name} failed"
      return 1
    fi
    read -r lost _ binary <<<"$(_outside_count "${p1}" "${p2}" diff /dev/null "${scratch}/rename_diff")"
    if ! [[ "${lost}" =~ ^[0-9]+$ && "${binary}" =~ ^[01]$ ]]; then
      BASE_MERGE_ERROR="could not compare ${old_name} with ${new_name}"
      return 1
    fi
    [ "${binary}" -eq 0 ] || lost=0
    OUTSIDE_RENAMED="${OUTSIDE_RENAMED}${old_name}${tab}${new_name}${tab}${lost}${nl}"
    RENAMED_FROM="${RENAMED_FROM}${old_name}${nl}"
    RENAMED_TO="${RENAMED_TO}${new_name}${nl}"
  done < "${scratch}/renames"
}

outside_conflict_changes() {
  local parents tree conflicted status path name blob diff lost changed binary
  local nl=$'\n' tab=$'\t' scratch
  OUTSIDE_LOST=""
  OUTSIDE_CHANGED=""
  OUTSIDE_RENAMED=""
  _merge_of "$1" || return 1
  parents=("${MERGE_PARENTS[@]}")
  tree="${MERGE_TREE}"
  conflicted="${MERGE_CONFLICTED}"
  scratch=$(mktemp -d "${TMPDIR:-/tmp}/outside_conflicts.XXXXXX") || { BASE_MERGE_ERROR="mktemp failed"; return 1; }
  _outside_renames "$1" "${tree}" "${conflicted}" "${parents[1]}" "${parents[2]}" "${scratch}" \
    || { rm -rf "${scratch}"; return 1; }
  _merge_diff_z --name-status "$1" > "${scratch}/status" || { rm -rf "${scratch}"; return 1; }
  while IFS= read -r -d '' status && IFS= read -r -d '' path; do
    name=$(printf '%s' "${path}" | tr '\n' '?')
    # A renamed file of this branch is in OUTSIDE_RENAMED only.
    case "${status}" in
      D) case "${nl}${RENAMED_FROM}" in *"${nl}${name}${nl}"*) continue ;; esac ;;
      A) case "${nl}${RENAMED_TO}" in *"${nl}${name}${nl}"*) continue ;; esac ;;
    esac
    lost=0 changed=0 binary=0
    blob=/dev/null
    case "${nl}${conflicted}${nl}" in
      *"${nl}${name}${nl}"*)
        blob="${scratch}/blob"
        if ! git cat-file blob "${tree}:${path}" > "${blob}" 2>/dev/null; then
          rm -rf "${scratch}"
          BASE_MERGE_ERROR="could not read ${name} in git's merge"
          return 1
        fi
        ;;
    esac
    case "${status}" in
      A)
        [ "${blob}" != /dev/null ] || changed=1
        ;;
      D)
        if [ "${blob}" = /dev/null ]; then
          OUTSIDE_LOST="${OUTSIDE_LOST}${name}${tab}deleted${nl}"
          OUTSIDE_CHANGED="${OUTSIDE_CHANGED}${name}${tab}deleted${nl}"
          continue
        fi
        git cat-file -e "${parents[1]}:${path}" 2>/dev/null && git cat-file -e "${parents[2]}:${path}" 2>/dev/null \
          || continue
        read -r lost changed binary <<<"$(_outside_count "${parents[1]}" "${parents[2]}" all "${blob}")"
        ;;
      *)
        diff="${scratch}/diff"
        if ! git diff -U0 --no-color --no-ext-diff --no-textconv --no-renames "${tree}" "$1^{tree}" \
            -- ":(literal)${path}" > "${diff}" 2>/dev/null; then
          rm -rf "${scratch}"
          BASE_MERGE_ERROR="git diff of ${name} failed"
          return 1
        fi
        read -r lost changed binary <<<"$(_outside_count "${parents[1]}" "${parents[2]}" diff "${blob}" "${diff}")"
        ;;
    esac
    if ! [[ "${lost}" =~ ^[0-9]+$ && "${changed}" =~ ^[01]$ && "${binary}" =~ ^[01]$ ]]; then
      rm -rf "${scratch}"
      BASE_MERGE_ERROR="could not compare ${name} with git's merge"
      return 1
    fi
    # A binary file has no lines to place; one git merged by itself was changed outside.
    if [ "${binary}" -eq 1 ]; then
      lost=0 changed=0
      [ "${blob}" != /dev/null ] || changed=1
    fi
    [ "${lost}" -eq 0 ] || OUTSIDE_LOST="${OUTSIDE_LOST}${name}${tab}${lost}${nl}"
    [ "${changed}" -eq 0 ] || OUTSIDE_CHANGED="${OUTSIDE_CHANGED}${name}${tab}${lost}${nl}"
  done < "${scratch}/status"
  rm -rf "${scratch}"
  OUTSIDE_LOST="${OUTSIDE_LOST%$'\n'}"
  OUTSIDE_CHANGED="${OUTSIDE_CHANGED%$'\n'}"
  OUTSIDE_RENAMED="${OUTSIDE_RENAMED%$'\n'}"
}

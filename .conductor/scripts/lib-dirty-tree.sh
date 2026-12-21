#!/usr/bin/env bash
# The files behind a refusal for uncommitted changes (#4142).
# Source this file after lib-path.sh: source "$(lib_path lib-dirty-tree.sh)"
#
# dirty_files [extra git status args...]
#   Prints one line listing what `git status --porcelain -z --untracked-files=all` reports,
#   for a refusal to append, so a person sees the cause in the parked reason without opening
#   the worktree. Each entry is `path`, followed by (untracked) for an untracked file. An
#   untracked path ending in -E, -e or .bak whose name without that suffix is a tracked file
#   is marked as a likely `sed -i` backup instead: macOS's BSD sed reads `sed -i -E` as the
#   backup suffix -E and leaves `<file>-E` behind. Entries are joined with ", "; after 10 the
#   rest are counted ("and N more"). Newlines and CRs in names become spaces.
#   Extra args follow the defaults, so `dirty_files --untracked-files=no` lists only tracked
#   changes, as the release scripts' own checks do. Prints nothing and returns 0 when the tree
#   is clean or git status fails, so a caller's refusal never turns into an error.

DIRTY_FILES_MAX=10

# _dirty_entry XY PATH — print one entry of the list.
_dirty_entry() {
  local xy="$1" path="$2" stripped=""
  if [ "${xy}" != "??" ]; then
    printf '`%s`' "${path}"
    return 0
  fi
  case "${path}" in
    *-E) stripped="${path%-E}" ;;
    *-e) stripped="${path%-e}" ;;
    *.bak) stripped="${path%.bak}" ;;
  esac
  # A tracked file of exactly that name (not a directory holding tracked files). git status
  # paths are relative to the top, so the pathspec is too.
  if [ -n "${stripped}" ] \
    && [ "$(git ls-files --full-name -- ":(top,literal)${stripped}" 2>/dev/null)" = "${stripped}" ]; then
    printf '`%s` (untracked; likely a `sed -i` backup of `%s`: delete it)' "${path}" "${stripped}"
  else
    printf '`%s` (untracked)' "${path}"
  fi
}

dirty_files() {
  local status entry xy path n=0 out="" more=0 skip_next=0
  status=$(mktemp "${TMPDIR:-/tmp}/dirty_files.XXXXXX") || return 0
  if ! git status --porcelain -z --untracked-files=all "$@" > "${status}" 2>/dev/null; then
    rm -f "${status}"
    return 0
  fi
  while IFS= read -r -d '' entry; do
    if [ "${skip_next}" -eq 1 ]; then
      # The source path of a rename or copy: dropped, the entry names the new path.
      skip_next=0
      continue
    fi
    [ "${#entry}" -ge 4 ] || continue
    xy="${entry:0:2}"
    path="${entry:3}"
    case "${xy}" in R* | C* | ?R | ?C) skip_next=1 ;; esac
    path=$(printf '%s' "${path}" | tr '\r\n' '  ')
    n=$((n + 1))
    if [ "${n}" -gt "${DIRTY_FILES_MAX}" ]; then
      more=$((more + 1))
      continue
    fi
    out="${out:+${out}, }$(_dirty_entry "${xy}" "${path}")"
  done < "${status}"
  rm -f "${status}"
  [ "${more}" -eq 0 ] || out="${out} and ${more} more"
  printf '%s' "${out}"
  return 0
}

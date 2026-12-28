#!/usr/bin/env bash
# probe-copy.sh — verify-acceptance's warm probe, step 3 (#4194, #4563): copy the build output
# that `[acceptance] probe_copy` in .conductor/verify.toml lists from a worktree into a probe
# worktree, before the probe's first build, but only as a clone.
#
# Usage: probe-copy.sh <worktree> <probe>
#   <worktree>  the worktree whose build output is copied (it reads its .conductor/verify.toml)
#   <probe>     the probe worktree, which gets each listed path at the same relative path
#
# A full copy of a cargo target/ on ext4 can take many minutes and tens of GB, more than the
# build it saves, so the script never makes one:
#   1. It reads probe_copy through lib-verify-config.sh's vc_load. Without the file, the table
#      or any entries, it prints nothing and exits 0. A listed path that doesn't exist in
#      <worktree> is skipped silently; with none left it exits 0 with no output.
#   2. It clones one small file of its own from <worktree>'s root into <probe>'s, with `cp -c`
#      on macOS and `cp --reflink=always` elsewhere, and removes both files. When that fails,
#      or cp doesn't know the option, the file system can't clone.
#   3. Without a clone it prints, for each path,
#        probe-copy: <path> not copied: this file system can't clone, so the probe builds from nothing
#      copies nothing and exits 0. When the check failed for another reason than "not
#      supported" (a read-only or full worktree, a missing probe folder), the line ends in
#      ` (the clone check failed: <first line of the error>)`.
#   4. With one it clones each path with `cp -c -R -p` (macOS) or `cp -R -p --reflink=always`,
#      keeping the modification times, and prints `probe-copy: <path> cloned`. A clone that
#      fails partway is removed from <probe>, a `not copied: the clone failed partway` line says
#      so, and the other paths go on. The exit is still 0: that path builds from nothing.
# cp is the one on PATH (the tests put stand-ins first there). Nothing is written into
# <worktree> but the clone-check file, which a trap removes.
#
# Exit: 0 as above; 1 when verify.toml can't be read (the reason on stderr; copy nothing);
# 2 on wrong usage.
# Env: VERIFY_CONFIG and VERIFY_CONFIG_CONDUCTOR, as in lib-verify-config.sh.
# Bash 3.2 compatible.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1

usage() { printf 'probe-copy: %s\nusage: probe-copy.sh <worktree> <probe>\n' "$*" >&2; exit 2; }

[ $# -eq 2 ] || usage "two arguments are needed, got $#"
[ -d "$1" ] || usage "the worktree $1 is not a folder"
[ -d "$2" ] || usage "the probe $2 is not a folder"
WT=$(cd "$1" && pwd) || usage "can't enter the worktree $1"
PROBE=$(cd "$2" && pwd) || usage "can't enter the probe $2"

cd "${WT}" || exit 1
if ! vc_load; then
  printf 'probe-copy: %s\n' "${VC_ERROR}" >&2
  exit 1
fi

PATHS=()
while IFS= read -r p; do
  [ -n "${p}" ] || continue
  [ -e "${WT}/${p}" ] || [ -L "${WT}/${p}" ] || continue
  PATHS+=("${p}")
done <<< "${VC_ACCEPTANCE_PROBE_COPY:-}"
[ "${#PATHS[@]}" -gt 0 ] || exit 0

if [ "$(uname)" = Darwin ]; then
  CLONE_FLAGS=(-c)
  CLONE_TREE=(-c -R -p)
else
  CLONE_FLAGS=(--reflink=always)
  CLONE_TREE=(-R -p --reflink=always)
fi

CHECK_SRC=""
CHECK_DST=""
ERR_FILE=""
cleanup() { rm -f "${CHECK_SRC}" "${CHECK_DST}" "${ERR_FILE}"; }
trap cleanup EXIT
trap 'exit 130' INT TERM HUP
ERR_FILE=$(mktemp "${TMPDIR:-/tmp}/probe-copy-err.XXXXXX") || ERR_FILE=""
first_error() { [ -z "${ERR_FILE}" ] || head -n 1 "${ERR_FILE}" 2>/dev/null; }

# The clone check: one small file from the worktree's file system into the probe. A cp that
# doesn't know the option or a file system that can't clone is the plain "can't clone"; any other
# failure (a read-only or full worktree, a missing probe folder) is named after the line.
can_clone=0
check_why=""
if CHECK_SRC=$(mktemp "${WT}/.probe-copy-clone.XXXXXX" 2> "${ERR_FILE:-/dev/null}"); then
  CHECK_DST="${PROBE}/$(basename "${CHECK_SRC}")"
  if printf 'probe-copy clone check\n' > "${CHECK_SRC}" 2> "${ERR_FILE:-/dev/null}" \
    && cp "${CLONE_FLAGS[@]}" "${CHECK_SRC}" "${CHECK_DST}" > /dev/null 2> "${ERR_FILE:-/dev/null}"; then
    can_clone=1
  else
    why=$(first_error)
    case "${why}" in
      "" | *[Nn]ot\ supported* | *[Ii]nvalid\ argument* | *[Uu]nrecognized\ option* | *[Ii]nvalid\ option* \
        | *[Ii]llegal\ option* | *[Uu]nknown\ option* | *[Cc]ross-device* | *[Uu]sage:*) ;;
      *) check_why="${why}" ;;
    esac
  fi
  rm -f "${CHECK_SRC}" "${CHECK_DST}"
else
  check_why=$(first_error)
  [ -n "${check_why}" ] || check_why="mktemp failed in the worktree"
  CHECK_SRC=""
fi

if [ "${can_clone}" -ne 1 ]; then
  for p in "${PATHS[@]}"; do
    if [ -n "${check_why}" ]; then
      printf "probe-copy: %s not copied: this file system can't clone, so the probe builds from nothing (the clone check failed: %s)\n" "${p}" "${check_why}"
    else
      printf "probe-copy: %s not copied: this file system can't clone, so the probe builds from nothing\n" "${p}"
    fi
  done
  exit 0
fi

for p in "${PATHS[@]}"; do
  dst="${PROBE}/${p}"
  # cp -R into an existing folder would nest it (target/target).
  rm -rf "${dst}"
  if mkdir -p "$(dirname "${dst}")" && cp "${CLONE_TREE[@]}" "${WT}/${p}" "${dst}" 2> "${ERR_FILE:-/dev/null}"; then
    printf 'probe-copy: %s cloned\n' "${p}"
  else
    rm -rf "${dst}"
    why=$(first_error)
    printf 'probe-copy: %s not copied: the clone failed partway, so the probe builds it from nothing (%s)\n' \
      "${p}" "${why:-cp failed}"
  fi
done
exit 0

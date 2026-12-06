#!/usr/bin/env bash
# lib-path.sh — find a pipeline library or sibling script across the pipeline layers (#3571).
#
# lib_path NAME prints the first existing file among
#   1. the calling file's own folder,
#   2. $CONDUCTOR_PIPELINE_REPO/scripts  (the repo's .conductor, exported to every script step),
#   3. $CONDUCTOR_PIPELINE_BASE/scripts  (the pinned base's .conductor, set only when the repo pins one).
# Unset or empty variables are skipped. NAME is a bare file name: one with a "/" is refused.
# Nothing found: a message on stderr and exit 1.
#
# A repo override of a base script therefore needs no copies of the libraries it loads.
#
# A script can't use lib_path to find this file, so each script starts with:
#   # shellcheck source=lib-path.sh
#   source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
#     || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# (not `source a || source b`: under set -e, bash 3.2 exits on the first missing file.)
# and then loads libraries with:
#   # shellcheck source=lib-gh-retry.sh
#   source "$(lib_path lib-gh-retry.sh)"
# and runs sibling scripts with:  bash "$(lib_path pr-body.sh)"
# Bash 3.2 compatible.

lib_path() {
  local name="${1:-}"
  if [ -z "${name}" ] || [[ "${name}" == */* ]]; then
    echo "lib_path: '${name}' must be a bare file name" >&2
    return 1
  fi
  # The caller's file: BASH_SOURCE[0] is this file, [1] the file that called lib_path.
  local own
  own="$(cd "$(dirname "${BASH_SOURCE[1]:-$0}")" 2>/dev/null && pwd)" || own=""
  local dirs=() dir
  [ -n "${own}" ] && dirs+=("${own}")
  [ -n "${CONDUCTOR_PIPELINE_REPO:-}" ] && dirs+=("${CONDUCTOR_PIPELINE_REPO}/scripts")
  [ -n "${CONDUCTOR_PIPELINE_BASE:-}" ] && dirs+=("${CONDUCTOR_PIPELINE_BASE}/scripts")
  for dir in "${dirs[@]}"; do
    if [ -f "${dir}/${name}" ]; then
      printf '%s\n' "${dir}/${name}"
      return 0
    fi
  done
  echo "lib_path: ${name} not found in: ${dirs[*]}" >&2
  return 1
}

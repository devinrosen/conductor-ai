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
# A NAME with an ending (lib-gh-retry.sh, pr-body.sh) is found by that exact name. A NAME with no
# "." (pr-body) is a script to run, found the way a workflow's `run` finds one (#4127): in each
# folder the exact file NAME wins, else the one file NAME.<ending> with a script ending, so a repo's pr-body.py replaces the base's pr-body.sh. The first folder with a match
# wins. Two NAME.<ending> files in one folder are an error that names both.
# The script endings are the run's, which the engine gives every script step in
# $RUNKON_SCRIPT_EXTENSIONS: its default list plus the repo's `[scripts] extensions` in
# .conductor/pipeline.toml (#4162). Unset or empty, the list below applies.
# One difference in order for a NAME with no ".": when the caller is the base's own script (its
# folder is $CONDUCTOR_PIPELINE_BASE/scripts), the repo's folder is searched before it, so the
# repo's override of a sibling script applies to base callers as it does to a `run` step.
#
# A repo override of a base script therefore needs no copies of the libraries it loads.
#
# A script can't use lib_path to find this file, so each script starts with:
#   # shellcheck source=lib-path.sh
#   source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
#     || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# (not `source a || source b`: under set -e, bash 3.2 exits on the first missing file.)
# and then loads libraries, which keep their full names, with:
#   # shellcheck source=lib-gh-retry.sh
#   source "$(lib_path lib-gh-retry.sh)"
# and runs sibling scripts by their name without the ending with:
#   lib_run "$(lib_path pr-body)" ARGS...
# lib_run PATH ARGS... runs a .sh file through bash (an override without +x keeps working) and
# any other file directly, by its shebang (it needs +x).
# Bash 3.2 compatible.

# The endings a script found by its name without the ending may have, compared
# case-insensitively, when $RUNKON_SCRIPT_EXTENSIONS doesn't give them (an older engine, or a
# script run by hand). A copy of runkon_flow::dsl::SCRIPT_ENDINGS; a conductor-core test checks
# that the two are equal.
LIB_PATH_SCRIPT_ENDINGS="sh bash zsh ksh fish py rb pl php js mjs cjs ts lua tcl r jl nu ps1 swift exs groovy awk"

# _lib_path_endings DIR NAME — print each DIR/NAME.<ending> file, ending in the list, one a line.
_lib_path_endings() {
  local dir="$1" name="$2" f ending lower
  local list="${RUNKON_SCRIPT_EXTENSIONS:-${LIB_PATH_SCRIPT_ENDINGS}}"
  for f in "${dir}/${name}".*; do
    [ -f "${f}" ] || continue
    ending="${f#"${dir}/${name}".}"
    # An ending with whitespace (x.sh py) must not match two neighbours in the list.
    case "${ending}" in "" | *.* | *[[:space:]]*) continue ;; esac
    lower=$(printf '%s' "${ending}" | tr '[:upper:]' '[:lower:]')
    case " ${list} " in *" ${lower} "*) printf '%s\n' "${f}" ;; esac
  done
  return 0
}

lib_path() {
  local name="${1:-}"
  if [ -z "${name}" ] || [[ "${name}" == */* ]]; then
    echo "lib_path: '${name}' must be a bare file name" >&2
    return 1
  fi
  # The caller's file: BASH_SOURCE[0] is this file, [1] the file that called lib_path.
  local own
  own="$(cd "$(dirname "${BASH_SOURCE[1]:-$0}")" 2>/dev/null && pwd)" || own=""
  local dirs=() dir matches count
  # A base script looking up a script to run takes the repo's override before its own copy.
  # Sourced libraries (a NAME with an ending) keep the caller's folder first.
  if [[ "${name}" != *.* ]] && [ -n "${CONDUCTOR_PIPELINE_BASE:-}" ] \
    && [ "${own}" -ef "${CONDUCTOR_PIPELINE_BASE}/scripts" ]; then
    own=""
  fi
  [ -n "${own}" ] && dirs+=("${own}")
  [ -n "${CONDUCTOR_PIPELINE_REPO:-}" ] && dirs+=("${CONDUCTOR_PIPELINE_REPO}/scripts")
  [ -n "${CONDUCTOR_PIPELINE_BASE:-}" ] && dirs+=("${CONDUCTOR_PIPELINE_BASE}/scripts")
  for dir in "${dirs[@]}"; do
    if [ -f "${dir}/${name}" ]; then
      printf '%s\n' "${dir}/${name}"
      return 0
    fi
    case "${name}" in *.*) continue ;; esac
    matches=$(_lib_path_endings "${dir}" "${name}")
    [ -n "${matches}" ] || continue
    count=$(printf '%s\n' "${matches}" | wc -l | tr -d ' ')
    if [ "${count}" -gt 1 ]; then
      echo "lib_path: ${name} matches more than one file in ${dir}: $(printf '%s\n' "${matches}" | paste -sd ',' - | sed 's/,/, /g'); keep one" >&2
      return 1
    fi
    printf '%s\n' "${matches}"
    return 0
  done
  echo "lib_path: ${name} not found in: ${dirs[*]}" >&2
  return 1
}

# lib_run PATH [ARGS...] — run a script lib_path found: a .sh file through bash, so a repo
# override without +x keeps working; any other file directly, by its shebang.
lib_run() {
  case "${1:-}" in
    *.sh) bash "$@" ;;
    *) "$@" ;;
  esac
}

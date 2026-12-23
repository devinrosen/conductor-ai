#!/usr/bin/env bash
# lib-version.sh — release versions: which ones a release branch may carry, and their order
# (#4294). Source it after lib-path.sh: source "$(lib_path lib-version.sh)"
# It defines functions and runs nothing. Bash 3.2 compatible, with no `sort -V` (GNU and BSD
# order pre-releases differently).
#
# release_version_valid V
#   Returns 0 when V is X.Y, X.Y.Z or X.Y.Z-<pre>, where <pre> is one or more dot-separated,
#   non-empty identifiers of [0-9A-Za-z-] (SemVer 2.0), and a numeric identifier has no leading
#   zero: 0.24.0-alpha, 1.2.3-rc.1, 1.0.0-x-y.7. Refuses build metadata (1.2.3+build), an empty
#   pre-release (0.24.0-) or identifier (1.2.3-alpha..1), a pre-release on X.Y (1.2-alpha) and
#   anything without a numeric core (alpha).
#
# version_cmp A B
#   Prints -1, 0 or 1 as A sorts before, equal to or after B by SemVer precedence. The core
#   compares numerically, with a missing patch as 0 (1.2 == 1.2.0). A pre-release sorts before
#   its core (0.24.0-alpha < 0.24.0 < 0.24.1-alpha). Pre-release identifiers compare left to
#   right: numeric ones numerically, others in ASCII order, numeric before alphanumeric, and a
#   list that is a prefix of the other first. Takes versions release_version_valid accepts.
#
# version_lt A B
#   Returns 0 when A sorts before B.

release_version_valid() {
  local v="$1" core pre id ids
  local core_re='^[0-9]+\.[0-9]+(\.[0-9]+)?$'
  local full_re='^[0-9]+\.[0-9]+\.[0-9]+$'
  local pre_re='^[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*$'
  local zero_re='^0[0-9]+$'
  case "${v}" in *+*) return 1 ;; esac
  case "${v}" in
    *-*) core="${v%%-*}"; pre="${v#*-}" ;;
    *) [[ "${v}" =~ ${core_re} ]]; return ;;
  esac
  [[ "${core}" =~ ${full_re} ]] || return 1
  [[ "${pre}" =~ ${pre_re} ]] || return 1
  IFS=. read -r -a ids <<< "${pre}"
  for id in "${ids[@]}"; do
    [[ ! "${id}" =~ ${zero_re} ]] || return 1
  done
  return 0
}

# _version_cmp_ids A B — one pre-release identifier against another; prints -1, 0 or 1.
_version_cmp_ids() {
  local a="$1" b="$2" LC_ALL=C
  local num_re='^[0-9]+$'
  if [[ "${a}" =~ ${num_re} ]] && [[ "${b}" =~ ${num_re} ]]; then
    if (( 10#${a} < 10#${b} )); then echo -1
    elif (( 10#${a} > 10#${b} )); then echo 1
    else echo 0
    fi
  elif [[ "${a}" =~ ${num_re} ]]; then echo -1
  elif [[ "${b}" =~ ${num_re} ]]; then echo 1
  elif [[ "${a}" < "${b}" ]]; then echo -1
  elif [[ "${a}" > "${b}" ]]; then echo 1
  else echo 0
  fi
}

version_cmp() {
  local a="$1" b="$2" a_core b_core a_pre="" b_pre="" i r
  local -a a_n b_n a_ids b_ids
  a_core="${a%%-*}"; b_core="${b%%-*}"
  [[ "${a}" != *-* ]] || a_pre="${a#*-}"
  [[ "${b}" != *-* ]] || b_pre="${b#*-}"
  IFS=. read -r -a a_n <<< "${a_core}"
  IFS=. read -r -a b_n <<< "${b_core}"
  for i in 0 1 2; do
    local x="${a_n[$i]:-0}" y="${b_n[$i]:-0}"
    if (( 10#${x} < 10#${y} )); then echo -1; return 0; fi
    if (( 10#${x} > 10#${y} )); then echo 1; return 0; fi
  done
  if [ -z "${a_pre}" ] && [ -z "${b_pre}" ]; then echo 0; return 0; fi
  if [ -z "${a_pre}" ]; then echo 1; return 0; fi
  if [ -z "${b_pre}" ]; then echo -1; return 0; fi
  IFS=. read -r -a a_ids <<< "${a_pre}"
  IFS=. read -r -a b_ids <<< "${b_pre}"
  i=0
  while [ "${i}" -lt "${#a_ids[@]}" ] && [ "${i}" -lt "${#b_ids[@]}" ]; do
    r=$(_version_cmp_ids "${a_ids[$i]}" "${b_ids[$i]}")
    if [ "${r}" != 0 ]; then echo "${r}"; return 0; fi
    i=$((i + 1))
  done
  if [ "${#a_ids[@]}" -lt "${#b_ids[@]}" ]; then echo -1
  elif [ "${#a_ids[@]}" -gt "${#b_ids[@]}" ]; then echo 1
  else echo 0
  fi
}

version_lt() {
  [ "$(version_cmp "$1" "$2")" = -1 ]
}

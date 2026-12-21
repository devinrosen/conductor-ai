#!/usr/bin/env bash
# lib-check-text.sh — check text before a script posts it to GitHub (#4176, docs/private-names.md).
# Text that names a private registered repo (its slug, owner/name, a link to it, an owner whose
# registered repos are all private, or one of its declared ticket keys) is refused when the
# target repo is public, or its visibility can't be read. A private target is never checked.
# Source it; it defines functions and runs nothing.
#
# check_text_before_post TARGET FILE
#   Runs `<conductor> github check-text --file FILE [--repo TARGET]`. TARGET is the repo the text
#   goes to, a registered slug or owner/name; empty leaves --repo out, so the current directory
#   decides. Returns 0 when the text may be posted, 1 when it may not. On a refusal it prints
#   the reason to stderr and sets CHECK_TEXT_MATCHES to the matched names, "; "-separated, for
#   the caller's own failure message. The caller then posts nothing.
#
#   | conductor's answer                                   | result                     |
#   |------------------------------------------------------|----------------------------|
#   | exit 0                                               | 0                          |
#   | `unrecognized subcommand`, exit 126 or 127 (an older | 0, with a warning: the     |
#   | conductor, or none)                                  | check is skipped           |
#   | exit 1                                               | 1: names a private repo    |
#   | anything else                                        | 1: fail closed             |
#
#   The command is CHECK_TEXT_CONDUCTOR (word-split), else `conductor`. It is deliberately not
#   VERIFY_CONFIG_CONDUCTOR: the test harness points that at a real binary with the developer's
#   home, and check-text reads the database and asks gh. tests/lib.sh sets CHECK_TEXT_CONDUCTOR
#   to a stub that allows everything.
#
# check_text_string_before_post TARGET TEXT
#   The same for text held in a variable.
# Bash 3.2 compatible.

check_text_before_post() {
  local target="$1" file="$2" out errf err rc=0
  local cmd=()
  CHECK_TEXT_MATCHES=""
  if [ -n "${CHECK_TEXT_CONDUCTOR:-}" ]; then
    read -ra cmd <<< "${CHECK_TEXT_CONDUCTOR}"
  fi
  [ "${#cmd[@]}" -gt 0 ] || cmd=(conductor)
  local args=(github check-text --file "${file}")
  if [ -n "${target}" ]; then
    args+=(--repo "${target}")
  fi
  errf=$(mktemp "${TMPDIR:-/tmp}/check-text-err.XXXXXX") || {
    echo "check-text: could not make a temp file, so the text was not checked; not posting" >&2
    CHECK_TEXT_MATCHES="(the text could not be checked)"
    return 1
  }
  out=$("${cmd[@]}" "${args[@]}" 2>"${errf}") || rc=$?
  err=$(cat "${errf}" 2>/dev/null)
  rm -f "${errf}"

  if [ "${rc}" -eq 0 ]; then
    return 0
  fi
  if [ "${rc}" -eq 126 ] || [ "${rc}" -eq 127 ] \
     || case "${err}" in *"unrecognized subcommand"*) true ;; *) false ;; esac; then
    echo "warning: ${cmd[*]} can't run \`github check-text\` (older than 0.37.3, or missing):" \
      "the text was not checked for private repo names before posting" >&2
    return 0
  fi
  if [ "${rc}" -eq 1 ]; then
    CHECK_TEXT_MATCHES=$(printf '%s\n' "${out}" | sed -n 's/^match: //p' | awk 'NR > 1 { printf "; " } { printf "%s", $0 }')
    [ -n "${CHECK_TEXT_MATCHES}" ] || CHECK_TEXT_MATCHES="(no match lines)"
    printf '%s\n' "${out}" >&2
    [ -z "${err}" ] || printf '%s\n' "${err}" >&2
    return 1
  fi
  echo "check-text failed (exit ${rc}), so the text was not checked; not posting:" >&2
  [ -z "${err}" ] || printf '%s\n' "${err}" >&2
  CHECK_TEXT_MATCHES="(check-text failed with exit ${rc})"
  return 1
}

check_text_string_before_post() {
  local target="$1" text="$2" f rc=0
  f=$(mktemp "${TMPDIR:-/tmp}/check-text.XXXXXX") || {
    echo "check-text: could not make a temp file, so the text was not checked; not posting" >&2
    CHECK_TEXT_MATCHES="(the text could not be checked)"
    return 1
  }
  printf '%s\n' "${text}" > "${f}"
  check_text_before_post "${target}" "${f}" || rc=$?
  rm -f "${f}"
  return "${rc}"
}

#!/usr/bin/env bash
# lib-env-value.sh — read a step value that may arrive in a file instead of the environment (#4413).
#
# On Linux one environment string (NAME=value) may be at most 131,072 bytes. When a script step's
# value is longer, the engine (runkon, runkon/runkon#469) leaves NAME unset and sets NAME_FILE to
# the absolute path of a private file holding exactly the value's bytes. The file is removed when
# the step ends. In practice that is PRIOR_CONTEXTS, which grows with each review round.
#
# env_value NAME prints the value of NAME by one rule:
#   - NAME_FILE set and not empty: the file's contents, byte for byte. A file that can't be read
#     is an error: a message naming the file on stderr and exit 1, never an empty value.
#   - otherwise: the value of NAME; unset prints nothing.
# NAME must be a shell variable name ([A-Za-z_][A-Za-z0-9_]*); anything else is refused.
#
# Callers load it through lib_path and read the value once, near the top:
#   # shellcheck source=lib-env-value.sh
#   source "$(lib_path lib-env-value.sh)"
#   PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || <the script's failure path>
# $(...) drops trailing newlines, which doesn't matter for JSON.
#
# A value read from the file must never go back into the environment or onto a command line,
# since that hits the same limit again. Assigning it as above makes a plain shell variable that
# child processes don't inherit. So: don't export it (a script that hands off to a conductor
# command exports it only when no file was used: `[ -n "${PRIOR_CONTEXTS_FILE-}" ] || export
# PRIOR_CONTEXTS`; the conductor commands read PRIOR_CONTEXTS_FILE themselves), don't give it to
# jq as --arg/--argjson or env.NAME, and don't pass it as an argument to gh, git or conductor.
# Feed it on stdin (`<<< "$VALUE"`, `printf '%s' "$VALUE" |`) instead. Shell builtins and
# function arguments don't exec, so they are fine.
# Bash 3.2 compatible.

env_value() {
  local name="${1-}" file_var file
  case "${name}" in
    "" | [0-9]* | *[!A-Za-z0-9_]*)
      echo "env_value: '${name}' is not a variable name" >&2
      return 1
      ;;
  esac
  file_var="${name}_FILE"
  file="${!file_var-}"
  if [ -n "${file}" ]; then
    if [ -f "${file}" ] && [ -r "${file}" ] && cat -- "${file}"; then
      return 0
    fi
    echo "env_value: ${file_var} names ${file}, which can't be read" >&2
    return 1
  fi
  printf '%s' "${!name-}"
}

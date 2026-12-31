#!/usr/bin/env bash
# lib-pipeline-conductor.sh — run a `conductor pipeline …` subcommand from a pipeline script:
# verify-config and verify-plan (lib-verify-config.sh, #3705, #3706), review-state
# (aggregate-reviews.sh) and hook-context (hook-context.sh, #3707), commit-message
# (squash-merge.sh), pr-body (pr-body.sh, update-pr-smokes.sh, #3708; detect-removed-tests.sh,
# #3986), review-acceptance (record-review-acceptance.sh, #3853, and review-scope.sh, #4312),
# pr-facts (lib-pr-facts.sh, #4730), pr-ready-check (lib-pr-ready.sh, #4126), removed-tests (detect-removed-tests.sh, #3986), accepted-tests
# (lib-removed-tests.sh, #4312), changed (detect-declared-reviewers.sh, #3899) and device-on-base
# (device-on-base.sh, #4492), posted-reviews (lib-review-delivery.sh, #4125), review-scope
# (review-scope.sh, #4125), review-body (submit-review.sh, #4729) and review-result
# (review-stop.sh, #4729),
# and `conductor workflow diagram` (workflow-diagrams.sh, #4283).
# Source it; it defines functions and runs nothing.
#
# pipeline_conductor ARGS...
#   Runs `<conductor> ARGS...` and sets PC_OUT (stdout), PC_ERR (stderr), PC_RC (exit
#   status) and PC_CMD_TEXT (the command as text). Succeeds when the command did. PC_TMPFAIL
#   is 1 when no temp file could be made (then nothing ran). With PC_STDIN_FILE set, that file
#   is the command's stdin, opened again for each binary it tries.
#
#   The command is VERIFY_CONFIG_CONDUCTOR (word-split; the test harness sets it to a real
#   binary, since the tests stub `conductor` and `cargo`; the name dates from verify-config,
#   it serves every subcommand here), else `conductor` (in a workflow script step, the running
#   binary). It is never taken from verify.toml's `conductor` key: that file is under review
#   (a PR can edit it), so running its command would run PR-controlled code.
#
#   When the installed conductor predates the subcommand (`unrecognized subcommand`), it tries
#   the fallback binaries: VERIFY_CONFIG_CONDUCTOR_FALLBACK, a space-separated list of
#   conductor binaries, empty by default. A conductor built in the checkout never runs unless
#   the caller names it there: it is built from the code under review (#3755). Only when
#   VERIFY_CONFIG_CONDUCTOR is unset.
#
# pipeline_conductor_unavailable
#   Succeeds when the last pipeline_conductor failed because no conductor could run the
#   subcommand: an older conductor (`unrecognized subcommand`) or none at all (exit 126/127).
# Bash 3.2 compatible.

# _pc_command — set _PC_CMD (array) to VERIFY_CONFIG_CONDUCTOR, else `conductor`.
_pc_command() {
  _PC_CMD=()
  if [ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ]; then
    read -ra _PC_CMD <<< "${VERIFY_CONFIG_CONDUCTOR}"
  fi
  [ "${#_PC_CMD[@]}" -gt 0 ] || _PC_CMD=(conductor)
}

# _pc_run ERRFILE COMMAND... — run it and set PC_OUT, PC_ERR and PC_RC.
_pc_run() {
  local errf="$1"
  shift
  PC_RC=0
  if [ -n "${PC_STDIN_FILE:-}" ]; then
    PC_OUT=$("$@" 2>"${errf}" <"${PC_STDIN_FILE}") || PC_RC=$?
  else
    PC_OUT=$("$@" 2>"${errf}") || PC_RC=$?
  fi
  PC_ERR=$(cat "${errf}" 2>/dev/null)
}

pipeline_conductor() {
  PC_OUT=""
  PC_ERR=""
  PC_RC=0
  PC_TMPFAIL=0
  _pc_command
  PC_CMD_TEXT="${_PC_CMD[*]}"
  local errf cand
  errf=$(mktemp "${TMPDIR:-/tmp}/pipeline-conductor-err.XXXXXX") || {
    PC_RC=2
    PC_TMPFAIL=1
    return 2
  }
  _pc_run "${errf}" "${_PC_CMD[@]}" "$@"
  if [ "${PC_RC}" -ne 0 ] && [ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
     && case "${PC_ERR}" in *"unrecognized subcommand"*) true ;; *) false ;; esac; then
    for cand in ${VERIFY_CONFIG_CONDUCTOR_FALLBACK:-}; do
      [ -x "${cand}" ] || continue
      _pc_run "${errf}" "${cand}" "$@"
      [ "${PC_RC}" -eq 0 ] && break
    done
  fi
  rm -f "${errf}"
  [ "${PC_RC}" -eq 0 ]
}

pipeline_conductor_unavailable() {
  case "${PC_ERR}" in
    *"unrecognized subcommand"*) return 0 ;;
  esac
  [ "${PC_RC}" -eq 126 ] || [ "${PC_RC}" -eq 127 ]
}

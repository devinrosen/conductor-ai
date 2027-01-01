#!/usr/bin/env bash
# verify.sh — the checks that gate a PR (#3065), run by `conductor pipeline verify` (#4114).
#
# The checks, their stages, the readers of their output and the result all live in
# conductor-verify's pipeline::verify_run; this script only finds what the command needs from the
# pipeline layers and runs it. It parses nothing. The contract (inputs, result, its JSON Schema,
# overrides in another language or wrapping the command) is in pipeline/README.md, "The verify
# script's contract".
#
# Inputs (environment):
#   VERIFY_STAGE         lint, build, test or device: run only that stage (`--stage`)
#   VERIFY_SUMMARY=1     merge the stages' kept results instead (`--summary`)
#   VERIFY_DEFER=true    with VERIFY_STAGE=device: leave the stage for the end of the review
#                        when a file it covers changed since it last passed (`--defer`,
#                        conductor 0.39.0 or later, #4117): nothing runs, the stage is
#                        `deferred` and the result carries the device_pending marker. "1" too.
#                        A runner without `--defer` runs the stage instead, with a warning.
#   VERIFY_EARLY=true    with VERIFY_STAGE=device: run the early device check (`--early`,
#                        conductor 0.47.0 or later, #4470): a matched `[[test_when]]` entry with
#                        `run_early` runs that in place of `run`; the stage keeps no record and,
#                        when it passes, is `deferred` with the device_pending marker. "1" too;
#                        ignored with any other stage. A runner without `--early` runs the full
#                        stage instead, with a warning.
#   VERIFY_DEVICE_ON_BASE=true  leave the device stage to the base branch when the queue runs
#                        it there (`--device-on-base`, conductor 0.47.0 or later, #4492): the
#                        command asks `pipeline device-on-base` itself, and when it says yes
#                        nothing of the device stage runs and the stage is `on_base`, a pass,
#                        with no record. "1" too; empty is nothing.
#                        Ignored with VERIFY_STAGE other than device, VERIFY_SUMMARY, VERIFY_DEFER
#                        and VERIFY_EARLY. A runner without `--device-on-base` runs the device
#                        stage, with a warning.
#   VERIFY_BEFORE_PR=true  ticket-to-pr's first verify and its fix rounds (`--before-pr`,
#                        conductor 0.53.2 or later, #4773): with script_tests_before_pr = "near"
#                        in verify.toml the pipeline script tests run only the files near the
#                        change, and CI runs the rest. "1" too; only with VERIFY_STAGE test or
#                        empty, and not with VERIFY_SUMMARY, VERIFY_DEFER or VERIFY_DEVICE_ON_BASE.
#                        A runner without `--before-pr` runs every affected file, with a warning.
#   VERIFY_PASSED_SUITES the `[[test_when]]` suites an earlier step of the same run passed
#                        (merged-suites.sh's suites_passed_record, #4410), passed on as
#                        `--passed-suites` (conductor 0.45.0 or later): the command reports each
#                        as passed without running it, when the record's head is HEAD, the tree
#                        is clean and its run is this one. Empty is nothing. A runner without `--passed-suites` runs the suites again, with
#                        a warning.
#   FEATURE_BASE_BRANCH  the base branch the change is diffed against (default main)
#   VERIFY_CONFIG, VERIFY_CRATES, VERIFY_RERUNS, VERIFY_RERUN_MAX_TESTS, VERIFY_RERUN_BUDGET,
#   VERIFY_LOADAVG_FILE  read by the command, as before
#   PRIOR_CONTEXTS       read by `--summary` (the engine sets it)
#   CONDUCTOR_PIPELINE_REPO, CONDUCTOR_PIPELINE_BASE  the pipeline layers
# Arguments are passed on to the command.
#
# Output: the command's FLOW_OUTPUT block on stdout, exit 0 whether or not the checks passed.
# Exits 143, with no result, when a signal stopped the command or its probe (exit 143, 130 or
# 129: SIGTERM, SIGINT or SIGHUP, #4767): the exec hands back the command's own 143, and a
# probe a signal stopped exits 143 instead of failing the `verify runner` check. So a shutdown
# never reads as has_failures, and the engine leaves the step to a resume.
#
# The command is VERIFY_CONFIG_CONDUCTOR (word-split), else CONDUCTOR_BRANCH_BUILD when it is
# executable and has `pipeline verify` (the queue's build of the base branch, #4752), else
# `conductor`: in a workflow script step, the running binary. With CONDUCTOR_BRANCH_BUILD set,
# one stderr line names the binary that answers (`verify: pipeline verify answered by …`). Never the checkout's own build, and never verify.toml's `conductor`
# key: both are code under review (lib-pipeline-conductor.sh, #3755). The smoke-workflows script
# is found here with lib_path, so a repo's override of it applies, and passed as
# VERIFY_SMOKE_SCRIPT (or the lookup's error as VERIFY_SMOKE_LOOKUP_ERROR).
#
# A conductor without `pipeline verify` (older than 0.38.0) exits non-zero with no result: one
# stderr line asks for conductor 0.38.0. So does a check that failed on a full disk (#4449): the
# command exits 75 with a stderr line that says so, records nothing, and the stage step fails, so
# no fix agent starts; a resume runs the stage again. Any other failed check exits 0, and so does
# a missing or broken binary, as one failing `verify runner` check.
#
# Call sites: verify.wf runs it once per stage (verify-build, verify-lint, verify-test and
# verify-device, with VERIFY_STAGE) and as `verify` with VERIFY_SUMMARY=1 and PRIOR_CONTEXTS
# (#4115), verify-device with VERIFY_DEFER = {{defer_device}} (#4117) and VERIFY_EARLY =
# {{early_device}} (#4470, ticket-to-pr's first verify passes "true"), verify-test with
# VERIFY_BEFORE_PR = {{early_device}} too (#4773); device-pending.sh runs
# it with VERIFY_STAGE=device and VERIFY_DEFER=true; merge-prepared.wf runs it as merged-build
# with VERIFY_STAGE=build before merged-base-suites (#4595), then as `script verify` without
# either, which runs every stage, with VERIFY_PASSED_SUITES = {{suites_passed_record}} (#4410)
# and VERIFY_DEVICE_ON_BASE = {{device_on_base}} (#4492), or with checks_after_review = "quick" (#4367)
# as verify-build with VERIFY_STAGE=build; ci-at-approval.wf runs it as verify-device with
# VERIFY_STAGE=device; branch-suites.wf runs it as verify-device with VERIFY_STAGE=device and
# FEATURE_BASE_BRANCH = {{since}}, the base branch's last good commit (#4491); the
# quick-fix-pr.wft template runs it as `script verify` too. The others pass
# FEATURE_BASE_BRANCH = {{feature_base_branch}}. A change to the path or env must be made in
# every one.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"

if smoke=$(lib_path smoke-workflows 2>&1); then
  export VERIFY_SMOKE_SCRIPT="${smoke}"
  unset VERIFY_SMOKE_LOOKUP_ERROR
else
  export VERIFY_SMOKE_LOOKUP_ERROR="${smoke}"
  unset VERIFY_SMOKE_SCRIPT
fi

args=()
[ -z "${VERIFY_STAGE:-}" ] || args+=(--stage "${VERIFY_STAGE}")
[ "${VERIFY_SUMMARY:-}" != 1 ] || args+=(--summary)
defer=0
case "${VERIFY_DEFER:-}" in true | 1) defer=1 ;; esac
early=0
case "${VERIFY_EARLY:-}" in true | 1) [ "${VERIFY_STAGE:-}" != device ] || early=1 ;; esac
on_base=0
case "${VERIFY_DEVICE_ON_BASE:-}" in
  true | 1)
    case "${VERIFY_STAGE:-}" in "" | device) on_base=1 ;; esac
    [ "${VERIFY_SUMMARY:-}" != 1 ] || on_base=0
    [ "${defer}" -eq 0 ] && [ "${early}" -eq 0 ] || on_base=0
    ;;
esac
before_pr=0
case "${VERIFY_BEFORE_PR:-}" in
  true | 1)
    case "${VERIFY_STAGE:-}" in "" | test) before_pr=1 ;; esac
    [ "${VERIFY_SUMMARY:-}" != 1 ] && [ "${defer}" -eq 0 ] && [ "${on_base}" -eq 0 ] || before_pr=0
    ;;
esac
passed_suites="${VERIFY_PASSED_SUITES:-}"

cmd=()
[ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ] || read -ra cmd <<< "${VERIFY_CONFIG_CONDUCTOR}"
[ "${#cmd[@]}" -gt 0 ] || cmd=(conductor)

# runner_fail MSG — the result when the command can't run verify: one failing `verify runner`
# check carrying MSG, exit 0 as for any failed check.
runner_fail() {
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --arg msg "$1" --arg stage "${VERIFY_STAGE:-all}" \
    '{markers: ["has_failures"], context: ("FAIL:\n[verify runner (0 s)] " + $msg),
      passed: false, checks: [{name: "verify runner", status: "fail", summary: $msg, seconds: 0}],
      smokes: [], failures: ["verify runner"], failure_count: 1, leaky: [], fix_checks: "",
      tested_sha: "", load_at_start: "", stage: $stage, stages: []}'
  echo "<<<END_FLOW_OUTPUT>>>"
}

# has_verify CMD... — 0 when CMD has `pipeline verify`; 1 when its clap says the subcommand is
# unknown (conductor older than 0.38.0); 2 for any other failure (a missing binary, a schema
# refusal, a crash), with the captured output in PROBE_ERR. A probe that a signal stopped (exit
# 143, 130 or 129) exits the script 143 with no result (#4767).
PROBE_ERR=""
PROBE_OUT=""
has_verify() {
  if ! command -v "$1" > /dev/null 2>&1; then
    PROBE_ERR="\`$1\` was not found; install conductor (./install-cli.sh) or point VERIFY_CONFIG_CONDUCTOR at one"
    return 2
  fi
  local out rc=0
  out=$("$@" pipeline verify --help 2>&1) || rc=$?
  PROBE_OUT="${out}"
  [ "${rc}" -ne 0 ] || return 0
  case "${rc}" in
    129 | 130 | 143)
      echo "verify: \`$*\` was stopped by a signal probing for \`pipeline verify\` (exit ${rc}); exiting 143 with no result" >&2
      exit 143
      ;;
  esac
  case "${out}" in
    *"unrecognized subcommand"*) return 1 ;;
  esac
  PROBE_ERR="\`$*\` failed probing for \`pipeline verify\` (exit ${rc}): ${out:0:500}"
  return 2
}

build="${CONDUCTOR_BRANCH_BUILD:-}"
if [ -n "${build}" ] && [ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ] && [ -f "${build}" ] \
   && [ -x "${build}" ] && has_verify "${build}"; then
  cmd=("${build}")
  probe=0
else
  has_verify "${cmd[@]}"
  probe=$?
fi
if [ "${probe}" -eq 2 ]; then
  echo "verify: ${PROBE_ERR}" >&2
  runner_fail "${PROBE_ERR}"
  exit 0
elif [ "${probe}" -eq 1 ]; then
  found=""
  if [ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ]; then
    for cand in ${VERIFY_CONFIG_CONDUCTOR_FALLBACK:-}; do
      if [ -x "${cand}" ] && has_verify "${cand}"; then
        found="${cand}"
        break
      fi
    done
  fi
  if [ -z "${found}" ]; then
    echo "verify: \`${cmd[*]}\` has no \`pipeline verify\` (conductor older than 0.38.0); install conductor 0.38.0 or later (./install-cli.sh), or point VERIFY_CONFIG_CONDUCTOR at one" >&2
    exit 1
  fi
  cmd=("${found}")
fi

[ -z "${build}" ] || [ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || echo "verify: pipeline verify answered by ${cmd[*]}" >&2

# VERIFY_DEFER needs `--defer` (conductor 0.39.0, #4117). An older runner runs the device stage
# instead, as before #4117, so a machine not yet upgraded keeps verifying.
if [ "${defer}" -eq 1 ]; then
  case "${PROBE_OUT}" in
    *--defer*) args+=(--defer) ;;
    *) echo "verify: \`${cmd[*]}\` has no \`pipeline verify --defer\` (conductor older than 0.39.0); running the device stage instead of deferring it" >&2 ;;
  esac
fi

# VERIFY_EARLY needs `--early` (conductor 0.47.0, #4470). An older runner runs the full device
# stage instead: it never runs `run_early` as a pass of the stage.
if [ "${early}" -eq 1 ]; then
  case "${PROBE_OUT}" in
    *--early*) args+=(--early) ;;
    *) echo "verify: \`${cmd[*]}\` has no \`pipeline verify --early\` (conductor older than 0.47.0); running the full device stage instead of the early check" >&2 ;;
  esac
fi

# VERIFY_DEVICE_ON_BASE needs `--device-on-base` (conductor 0.47.0, #4492). An older runner runs
# the device stage at the merge, as before #4492.
if [ "${on_base}" -eq 1 ]; then
  case "${PROBE_OUT}" in
    *--device-on-base*) args+=(--device-on-base) ;;
    *) echo "verify: \`${cmd[*]}\` has no \`pipeline verify --device-on-base\` (conductor older than 0.47.0); running the device stage instead of leaving it to the base branch" >&2 ;;
  esac
fi

# VERIFY_BEFORE_PR needs `--before-pr` (conductor 0.53.2, #4773). An older runner runs every
# affected pipeline script test, as before #4773.
if [ "${before_pr}" -eq 1 ]; then
  case "${PROBE_OUT}" in
    *--before-pr*) args+=(--before-pr) ;;
    *) echo "verify: \`${cmd[*]}\` has no \`pipeline verify --before-pr\` (conductor older than 0.53.2); running every affected pipeline script test" >&2 ;;
  esac
fi

# VERIFY_PASSED_SUITES needs `--passed-suites` (conductor 0.45.0, #4410). An older runner runs
# those suites again, as before #4410.
if [ -n "${passed_suites}" ]; then
  case "${PROBE_OUT}" in
    *--passed-suites*) args+=(--passed-suites "${passed_suites}") ;;
    *) echo "verify: \`${cmd[*]}\` has no \`pipeline verify --passed-suites\` (conductor older than 0.45.0); running the suites that passed in an earlier step again" >&2 ;;
  esac
fi

exec "${cmd[@]}" pipeline verify ${args[@]+"${args[@]}"} "$@"

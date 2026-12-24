#!/usr/bin/env bash
# device-pending.sh — is the device stage (verify-device) still to run on HEAD? (#4117,
# decision 9 of docs/design/verify-stages.md)
#
# After a round of review fixes iterate-pr and quick-fix-pr leave verify-device for the end of
# the review (verify.wf's defer_device input). verify-at-approval.wf runs this step first, and
# runs the full verify only when it emits device_pending; prepare-merge runs it before the
# acceptance verification, so no PR merges without a device pass for its covered files.
#
# Runs the verify script (found with lib_path, so a repo's override applies) with
# VERIFY_STAGE=device and VERIFY_DEFER=true: `conductor pipeline verify --stage device --defer`
# runs nothing when a file the stage covers changed since it last passed, and reports the stage
# `deferred` with the device_pending marker. A stage with nothing to run (a repo without device
# checks), or one whose files haven't changed since it passed, runs as it always does: nothing
# runs, or nothing new. So this step only plans, and holds no pool.
#
# Emits device_pending when the result carries that marker, or has_failures: an override of
# verify that ignores VERIFY_DEFER ran the stage, and a failure must still go through verify's
# fix loop. A result that can't be read also counts as pending: a doubt runs the check.
# The context names the commit the stage last passed at, when the result says. Always emits
# device_pending_head, HEAD when the step ran, which verify-at-approval reviews from after a
# device fix. Exit 0 on any result.
#
# Env: FEATURE_BASE_BRANCH (passed on to verify), DRY_RUN ("true": nothing pending, nothing run).
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"

HEAD_NOW=$(git rev-parse HEAD 2>/dev/null) || HEAD_NOW=""

# emit MARKERS(JSON) CONTEXT
emit() {
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --arg c "$2" --arg head "${HEAD_NOW}" \
      '{markers: $m, context: $c, device_pending_head: $head}')"
  exit 0
}
pending() { emit '["device_pending"]' "$1"; }

if [ "${DRY_RUN:-}" = "true" ]; then
  emit '[]' "dry run: the device stage is not checked"
fi

script=$(lib_path verify 2>&1) || pending "the verify script was not found (${script}); running the device stage"

errfile=$(mktemp "${TMPDIR:-/tmp}/device-pending.XXXXXX" 2>/dev/null) || errfile=/dev/null
out=$(VERIFY_STAGE=device VERIFY_DEFER=true lib_run "${script}" 2>"${errfile}") || true
# verify's stderr: its last line says why a result can't be read, progress lines (#4329) aside.
# Passed on whole to this step's stderr.
err_last=$(grep -v -e '^[[:space:]]*$' -e '^<<<PROGRESS>>>' "${errfile}" 2>/dev/null | tail -n 1)
[ "${errfile}" = /dev/null ] || { cat "${errfile}" >&2; rm -f "${errfile}"; }
json=$(printf '%s\n' "${out}" | awk '/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }')
[ -n "${json}" ] || json="${out}"

if ! markers=$(jq -er '.markers | if type == "array" then map(strings) | join(" ") else error("no markers") end' <<< "${json}" 2>/dev/null); then
  pending "verify's device result could not be read; running the device stage${err_last:+ (verify said: ${err_last})}"
fi

note=$(jq -r '[.stages[]? | select(.stage == "device") | .note // empty][0] // ""' <<< "${json}" 2>/dev/null) || note=""
on=$(jq -r '[.stages[]? | select(.stage == "device") | .passed_on // empty][0] // ""' <<< "${json}" 2>/dev/null) || on=""

case " ${markers} " in
  *" device_pending "*)
    if [ -n "${on}" ]; then
      pending "verify-device is pending: a file it covers changed since it last passed at ${on:0:12}."
    fi
    pending "verify-device is pending: it hasn't passed on this branch yet."
    ;;
  *" has_failures "*)
    pending "verify-device failed (the verify script ran it instead of deferring it); running verify to fix it."
    ;;
esac

if [ -n "${note}" ]; then
  emit '[]' "verify-device is not pending: ${note}."
fi
emit '[]' "verify-device is not pending."

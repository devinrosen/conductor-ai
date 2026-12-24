#!/usr/bin/env bash
# stop-release-checks.sh — the `release` workflow, when wait-for-release-checks raised checks_failed
# (#4368): a required check of the release PR failed or didn't finish. The wait only reports it, so
# that the repo's hook-release-ci can stop with more to go on. This step stops the run when there is
# no hook, or when it passed: nothing reaches the gate after a failed wait.
#
# The reason is the context of the last wait-for-release-checks entry. A plain resume would start
# after that step and read its old result, so the message names --from-step.
#
# Env: PRIOR_CONTEXTS, WORKFLOW_RUN_ID. Always exits 1.
set -uo pipefail

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
RUN_ID=$(clean WORKFLOW_RUN_ID)
WHY=$(jq -r '[(if type == "array" then .[] else empty end) | objects
    | select(.step == "wait-for-release-checks")] | last | .context // "" | tostring' \
  <<< "${PRIOR_CONTEXTS:-[]}" 2>/dev/null) || WHY=""
[ -n "${WHY}" ] || WHY="a required check of the release PR failed or didn't finish"
printf 'FLOW_STOP: not merged: %s; once CI is green on this commit (after rerunning the job, say), resume with `conductor workflow resume %s --from-step wait-for-release-checks`\n' \
  "$(printf '%s' "${WHY}" | tr '\r\n' '  ')" "${RUN_ID:-<run_id>}" >&2
exit 1

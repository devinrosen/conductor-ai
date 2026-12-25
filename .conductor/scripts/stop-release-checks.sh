#!/usr/bin/env bash
# stop-release-checks.sh — the `release` workflow, when wait-for-release-checks raised checks_failed
# (#4368): a required check of the release PR failed or didn't finish. The wait only reports it, so
# that the repo's hook-release-ci can stop with more to go on. This step stops the run when there is
# no hook, or when it passed: nothing reaches the gate after a failed wait.
#
# The reason is the context of the last wait-for-release-checks entry. A plain resume would start
# after that step and read its old result, so the message names --from-step.
#
# Env: PRIOR_CONTEXTS (or PRIOR_CONTEXTS_FILE, a file holding it, when it is too large for the
# environment, #4413), WORKFLOW_RUN_ID. Always exits 1.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# A file that can't be read gives the general reason below; the helper says why on stderr.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=""

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
RUN_ID=$(clean WORKFLOW_RUN_ID)
WHY=$(jq -r '[(if type == "array" then .[] else empty end) | objects
    | select(.step == "wait-for-release-checks")] | last | .context // "" | tostring' \
  <<< "${PRIOR_CONTEXTS:-[]}" 2>/dev/null) || WHY=""
[ -n "${WHY}" ] || WHY="a required check of the release PR failed or didn't finish"
printf 'FLOW_STOP: not merged: %s; once CI is green on this commit (after rerunning the job, say), resume with `conductor workflow resume %s --from-step wait-for-release-checks`\n' \
  "$(printf '%s' "${WHY}" | tr '\r\n' '  ')" "${RUN_ID:-<run_id>}" >&2
exit 1

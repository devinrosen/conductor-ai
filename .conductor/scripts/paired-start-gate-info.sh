#!/usr/bin/env bash
# paired-start-gate-info.sh — `paired-start` (#4389), before the merge gate: reads the PR's head as
# it is now, which is the head the person approves, and writes the gate's prompt. It refuses while
# a required check on that head is failing. The prompt says whether an agent changed code and how
# many lines, each raised schema version and each changed golden file. paired-start-merge then
# merges only that head. Not in the pipeline base.
#
# Env: PR_NUMBER, PR_URL, HOST_REPO, HOST_VERSION, AGENT_LINES, SCHEMA_RAISED, GOLDEN_FILES,
#      DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run).
# Emits: paired_approved_head and paired_gate_prompt.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

PR_NUMBER=$(paired_clean PR_NUMBER)
PR_URL=$(paired_clean PR_URL)
HOST_REPO=$(paired_clean HOST_REPO)
HOST_VERSION=$(paired_clean HOST_VERSION)
AGENT_LINES=$(paired_clean AGENT_LINES)
SCHEMA_RAISED=$(paired_clean SCHEMA_RAISED)
GOLDEN_FILES=$(paired_clean GOLDEN_FILES)

if paired_dry_run; then
  paired_emit "[dry run] no merge to ask about." --arg paired_approved_head "" \
    --arg paired_gate_prompt "[dry run] nothing to merge."
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || paired_fail "no PR number; paired-start-pr exports it"
[ -n "${HOST_REPO}" ] || paired_fail "no host repository; paired-start-check exports it"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${HOST_REPO}" --json state,headRefOid,url < /dev/null) \
  || paired_fail "could not read PR #${PR_NUMBER}"
STATE=$(jq -r '.state // ""' <<< "${PR}")
HEAD=$(jq -r '.headRefOid // ""' <<< "${PR}")
[ -n "${PR_URL}" ] || PR_URL=$(jq -r '.url // ""' <<< "${PR}")
[[ "${HEAD}" =~ ^[0-9a-f]{40}$ ]] || paired_fail "PR #${PR_NUMBER} has no head commit ('${HEAD}')"
if [ "${STATE}" = MERGED ]; then
  paired_emit "PR #${PR_NUMBER} is merged already." --arg paired_approved_head "${HEAD}" \
    --arg paired_gate_prompt "PR #${PR_NUMBER} (${PR_URL}) is already merged into release/${HOST_VERSION}. Approve to go on to the queue command."
  exit 0
fi
[ "${STATE}" = OPEN ] || paired_refuse "PR #${PR_NUMBER} is ${STATE}, not open; reopen it or open a new one (resume from paired-start-pr)"

read_required_checks "${PR_NUMBER}" "${HOST_REPO}" || paired_fail "could not read PR #${PR_NUMBER}'s checks: ${CHECKS_ERROR}"
RED=$(jq -r '.[] | select(.bucket == "fail" or .bucket == "cancel") | .name' <<< "${CHECKS}")
[ -z "${RED}" ] \
  || paired_refuse "PR #${PR_NUMBER} has failing required checks at ${HEAD:0:12}: $(paired_join ', ' "${RED}"); fix them on the branch and resume from paired-start-pr"

if [[ "${AGENT_LINES}" =~ ^[0-9]+$ ]] && [ "${AGENT_LINES}" -gt 0 ]; then
  AGENT="An agent changed code: ${AGENT_LINES} lines added or removed (the PR's Agent changes section says what and why)."
else
  AGENT="No agent changed code: the switch compiled and passed CI as it is."
fi
if [ -n "${SCHEMA_RAISED}" ]; then
  SCHEMA="Schema versions raised: ${SCHEMA_RAISED}. Upgrade all installed binaries together after the merge."
else
  SCHEMA="No schema version is raised."
fi
if [ -n "${GOLDEN_FILES}" ]; then
  GOLDEN="Golden files changed: ${GOLDEN_FILES}."
else
  GOLDEN="No golden file changed."
fi
PROMPT="Merge PR #${PR_NUMBER} (${PR_URL}), which switches release/${HOST_VERSION} to the library's release branch? ${AGENT} ${SCHEMA} ${GOLDEN} Approving squash-merges it into release/${HOST_VERSION} at ${HEAD:0:12}, exactly; if the PR's head moves first, you are asked again."
paired_emit "Asking to merge PR #${PR_NUMBER} at ${HEAD:0:12}." --arg paired_approved_head "${HEAD}" \
  --arg paired_gate_prompt "${PROMPT}"

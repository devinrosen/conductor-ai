#!/usr/bin/env bash
# paired-start-merge.sh — `paired-start` (#4389), after the merge gate: squash-merges the PR at the
# head the person approved (paired-start-gate-info's paired_approved_head), with the script
# verify-and-merge uses (squash-merge, whose --match-head-commit covers a push during the merge).
# When the PR's head is another one, it merges nothing and emits the marker head_moved, so the
# workflow asks again with the new head. A PR merged already passes. Not in the pipeline base.
#
# Env: PR_NUMBER, APPROVED_HEAD, HOST_REPO, HOST_VERSION, DRY_RUN and CONDUCTOR_DRY_RUN
#      (paired_dry_run).
# Emits: paired_merged ("true" or "false"), always, so no earlier round's value carries over.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

PR_NUMBER=$(paired_clean PR_NUMBER)
APPROVED_HEAD=$(paired_clean APPROVED_HEAD)
HOST_REPO=$(paired_clean HOST_REPO)
HOST_VERSION=$(paired_clean HOST_VERSION)

if paired_dry_run; then
  paired_emit "[dry run] nothing was merged." --arg paired_merged false
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || paired_fail "no PR number; paired-start-pr exports it"
[[ "${APPROVED_HEAD}" =~ ^[0-9a-f]{40}$ ]] || paired_fail "no approved head; paired-start-gate-info exports it"
[ -n "${HOST_REPO}" ] || paired_fail "no host repository; paired-start-check exports it"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${HOST_REPO}" --json state,headRefOid < /dev/null) \
  || paired_fail "could not read PR #${PR_NUMBER}"
STATE=$(jq -r '.state // ""' <<< "${PR}")
HEAD=$(jq -r '.headRefOid // ""' <<< "${PR}")
if [ "${STATE}" = MERGED ]; then
  paired_emit "PR #${PR_NUMBER} is merged into release/${HOST_VERSION}." --arg paired_merged true
  exit 0
fi
if [ "${HEAD}" != "${APPROVED_HEAD}" ]; then
  paired_emit "PR #${PR_NUMBER}'s head moved from the approved ${APPROVED_HEAD:0:12} to ${HEAD:0:12}; nothing was merged, and the gate asks again." \
    --arg paired_merged false --argjson markers '["head_moved"]'
  exit 0
fi

MERGE_SCRIPT=$(lib_path squash-merge) || exit 1
DRY_RUN=false PR_NUMBER="${PR_NUMBER}" HEAD_SHA="${APPROVED_HEAD}" BASE_BRANCH="release/${HOST_VERSION}" \
  LINKED_ISSUES="" REVIEW_WITHHELD=false ON_REFUSED=refuse lib_run "${MERGE_SCRIPT}" >&2 || exit 1
paired_emit "Squash-merged PR #${PR_NUMBER} into release/${HOST_VERSION} at ${APPROVED_HEAD:0:12}." --arg paired_merged true

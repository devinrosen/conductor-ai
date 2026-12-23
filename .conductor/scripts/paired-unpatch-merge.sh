#!/usr/bin/env bash
# paired-unpatch-merge.sh — `paired-release` (#4288): waits for the unpatch PR's CI, then
# squash-merges it at the head paired-unpatch tested, with the scripts verify-and-merge uses
# (wait-for-pr-checks.sh and squash-merge.sh). Both refuse by themselves: a failing required check
# or a moved head stops the run with nothing merged. Not in the pipeline base.
#
# Env: PR_NUMBER, PR_HEAD, PR_MERGED ("true": nothing to merge), UNPATCH_PATH (the PR's worktree),
#      HOST_VERSION, HOST_REPO, DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

PR_NUMBER=$(paired_clean PR_NUMBER)
PR_HEAD=$(paired_clean PR_HEAD)
UNPATCH_PATH=$(paired_clean UNPATCH_PATH)
HOST_VERSION=$(paired_clean HOST_VERSION)
HOST_REPO=$(paired_clean HOST_REPO)
if paired_dry_run; then
  paired_emit "[dry run] nothing was merged."
  exit 0
fi
if [ "$(paired_clean PR_MERGED)" = "true" ]; then
  paired_emit "Nothing to merge: release/${HOST_VERSION} is already on the published crates."
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || paired_fail "no PR number; paired-unpatch exports it"
[[ "${PR_HEAD}" =~ ^[0-9a-f]{40}$ ]] || paired_fail "no PR head; paired-unpatch exports it"
[ -n "${HOST_REPO}" ] || paired_fail "no host repository; paired-check exports it"

# A resume after the merge: the worktree may be cleaned up by now, so ask GitHub first.
PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${HOST_REPO}" --json state,headRefOid) \
  || paired_fail "could not read PR #${PR_NUMBER}"
if [ "$(jq -r '"\(.state) \(.headRefOid)"' <<< "${PR}")" = "MERGED ${PR_HEAD}" ]; then
  paired_emit "PR #${PR_NUMBER} is already merged into release/${HOST_VERSION}, which builds from the published crates."
  exit 0
fi

WAIT_SCRIPT=$(lib_path wait-for-pr-checks) || exit 1
MERGE_SCRIPT=$(lib_path squash-merge) || exit 1
cd "${UNPATCH_PATH:-/nonexistent}" \
  || paired_fail "the PR's worktree '${UNPATCH_PATH}' is gone; merge PR #${PR_NUMBER} by hand and resume"

# Their stderr goes through, so their FLOW_STOP line is the last one.
export DRY_RUN=false PR_NUMBER
REQUIRED_CHECKS="" lib_run "${WAIT_SCRIPT}" >&2 || exit 1
HEAD_SHA="${PR_HEAD}" BASE_BRANCH="release/${HOST_VERSION}" LINKED_ISSUES="" REVIEW_WITHHELD=false \
  ON_REFUSED=refuse lib_run "${MERGE_SCRIPT}" >&2 || exit 1
paired_emit "Squash-merged PR #${PR_NUMBER} into release/${HOST_VERSION}, which now builds from the published crates."

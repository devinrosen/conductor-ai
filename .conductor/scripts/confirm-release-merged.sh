#!/usr/bin/env bash
# confirm-release-merged.sh — the `release` workflow's check after release-merge (#3842), which
# a repo may have replaced: the release PR must be MERGED, and its final head must be the head
# the person approved. A merge can't be undone, so a merged PR with another head fails the run
# loudly and says what to check; nothing after it runs.
#
# Env: PR_NUMBER, REPO (owner/name), APPROVED_HEAD, DEFAULT_BRANCH, DRY_RUN.
#      MERGE_POLL_INTERVAL (seconds, default 5) and MERGE_POLL_LIMIT (default 12): how long to
#      wait for GitHub to report the merge, at the approved head.
# Emits release_merge_commit (the PR's merge commit; for a rebase merge, the last rebased
# commit on the default branch).
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"

fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
PR_NUMBER=$(clean PR_NUMBER)
REPO=$(clean REPO)
APPROVED_HEAD=$(clean APPROVED_HEAD)
DEFAULT_BRANCH=$(clean DEFAULT_BRANCH)
DRY_RUN=$(clean DRY_RUN)
INTERVAL=$(clean MERGE_POLL_INTERVAL); [[ "${INTERVAL}" =~ ^[0-9]+$ ]] || INTERVAL=5
LIMIT=$(clean MERGE_POLL_LIMIT); [[ "${LIMIT}" =~ ^[0-9]+$ ]] || LIMIT=12

emit() { # CONTEXT MERGE_COMMIT
  jq -n --arg c "$1" --arg s "$2" '{markers: [], context: $c, release_merge_commit: $s}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN}" = "true" ]; then
  emit "[dry run] nothing was merged." ""
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid release PR number"
[[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]] || fail "no valid repository (got '${REPO}')"
[[ "${APPROVED_HEAD}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid approved head"
SHORT="${APPROVED_HEAD:0:7}"

i=0
while :; do
  PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${REPO}" --json state,headRefOid,mergeCommit) \
    || fail "could not read PR #${PR_NUMBER}"
  STATE=$(jq -r '.state' <<< "${PR}")
  PR_HEAD=$(jq -r '.headRefOid // ""' <<< "${PR}")
  case "${STATE}" in
    OPEN) ;;
    MERGED) [ "${PR_HEAD}" != "${APPROVED_HEAD}" ] || break ;;
    *) break ;;
  esac
  [ "${i}" -lt "${LIMIT}" ] || break
  i=$((i + 1))
  sleep "${INTERVAL}"
done
MERGE_SHA=$(jq -r '.mergeCommit.oid // ""' <<< "${PR}")

case "${STATE}" in
  MERGED) ;;
  OPEN) fail "release-merge finished, but PR #${PR_NUMBER} is still open: nothing was merged. Check the release-merge step's log, then resume" ;;
  *) fail "release-merge finished, but PR #${PR_NUMBER} is ${STATE}: nothing was merged" ;;
esac
if [ "${PR_HEAD}" != "${APPROVED_HEAD}" ]; then
  fail "PR #${PR_NUMBER} was MERGED at ${PR_HEAD:0:7}, not at the approved ${SHORT}. A merge can't be undone: compare ${SHORT}..${PR_HEAD:0:7} on ${DEFAULT_BRANCH:-the default branch} now, and fix forward before tagging or announcing the release"
fi
emit "PR #${PR_NUMBER} is merged at the approved ${SHORT}${MERGE_SHA:+ (merge commit ${MERGE_SHA:0:7})}." "${MERGE_SHA}"

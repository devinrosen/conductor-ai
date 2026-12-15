#!/usr/bin/env bash
# merge-release.sh — the base `release-merge` workflow's one step (#3842): merges the approved
# release PR into the default branch.
#
# `gh pr merge --<method> --match-head-commit <approved head>`, so GitHub refuses a head that
# moved after the approval. The release branch is not deleted. A PR already merged at the
# approved head is left alone (a resume after the merge). The parent's check-release-head
# runs before this workflow and confirm-release-merged after it, so a repo that replaces
# release-merge keeps both checks.
#
# Env: PR_NUMBER, REPO (owner/name), APPROVED_HEAD, MERGE_METHOD (rebase, squash or merge;
#      "" is rebase), DRY_RUN ("true" prints the merge).
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"

refuse() { printf 'FLOW_STOP: release not merged: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
PR_NUMBER=$(clean PR_NUMBER)
REPO=$(clean REPO)
APPROVED_HEAD=$(clean APPROVED_HEAD)
MERGE_METHOD=$(clean MERGE_METHOD)
DRY_RUN=$(clean DRY_RUN)
[ -n "${MERGE_METHOD}" ] || MERGE_METHOD=rebase
case "${MERGE_METHOD}" in
  rebase|squash|merge) ;;
  *) fail "MERGE_METHOD must be rebase, squash or merge, got '${MERGE_METHOD}'; nothing was merged" ;;
esac

emit() { # MARKERS CONTEXT
  jq -n --argjson m "$1" --arg c "$2" '{markers: $m, context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would run: gh pr merge ${PR_NUMBER:-<n>} --repo ${REPO:-<repo>} --${MERGE_METHOD} --match-head-commit ${APPROVED_HEAD:-<head>}" >&2
  emit '[]' "[dry run] would merge PR #${PR_NUMBER:-?} by ${MERGE_METHOD}; nothing merged."
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid release PR number; nothing was merged"
[[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]] || fail "no valid repository (got '${REPO}'); nothing was merged"
[[ "${APPROVED_HEAD}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid approved head; nothing was merged"
SHORT="${APPROVED_HEAD:0:7}"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${REPO}" --json state,headRefOid) || fail "could not read PR #${PR_NUMBER}"
[ "$(jq -r '.headRefOid // ""' <<< "${PR}")" = "${APPROVED_HEAD}" ] \
  || refuse "PR #${PR_NUMBER}'s head is no longer the approved ${SHORT}"
case "$(jq -r '.state' <<< "${PR}")" in
  MERGED)
    emit '["merged"]' "PR #${PR_NUMBER} is already merged at ${SHORT}."
    exit 0 ;;
  OPEN) ;;
  *) refuse "PR #${PR_NUMBER} is no longer open" ;;
esac

gh_retry gh pr merge "${PR_NUMBER}" --repo "${REPO}" "--${MERGE_METHOD}" --match-head-commit "${APPROVED_HEAD}" >/dev/null \
  || fail "gh pr merge failed for PR #${PR_NUMBER} (--${MERGE_METHOD} at ${SHORT})"
emit '["merged"]' "Merged PR #${PR_NUMBER} by ${MERGE_METHOD} at ${SHORT}."

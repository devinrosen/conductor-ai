#!/usr/bin/env bash
# check-release-head.sh — the `release` workflow's guard between the gate's approval and the
# merge (#3842). It runs in the parent, before release-merge, so a repo that replaces
# release-merge can't skip it. Refuses unless:
#   - the release PR is open and its base is the default branch;
#   - its head is APPROVED_HEAD, the head the person approved, and so is origin/<release>;
#   - none of its required checks is failing, cancelled or still running (lib-pr-checks.sh).
# A PR already merged at APPROVED_HEAD passes: a resume after the merge goes on to the checks
# after it.
# The PR's head is read once on purpose: open-release-pr has already seen the approved head on the
# PR, so a different one here is a real move, not GitHub showing a push late.
#
# Env: PR_NUMBER, REPO (owner/name), APPROVED_HEAD, RELEASE_BRANCH, DEFAULT_BRANCH, DRY_RUN.
# Emits the marker release_already_merged when the PR is merged already.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"

refuse() { printf 'FLOW_STOP: release not merged: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
PR_NUMBER=$(clean PR_NUMBER)
REPO=$(clean REPO)
APPROVED_HEAD=$(clean APPROVED_HEAD)
RELEASE=$(clean RELEASE_BRANCH)
DEFAULT_BRANCH=$(clean DEFAULT_BRANCH)
DRY_RUN=$(clean DRY_RUN)

emit() { # MARKERS CONTEXT
  jq -n --argjson m "$1" --arg c "$2" '{markers: $m, context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN}" = "true" ] && [ -z "${PR_NUMBER}" ]; then
  emit '[]' "[dry run] no release PR to check."
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid release PR number"
[[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]] || fail "no valid repository (got '${REPO}')"
[[ "${APPROVED_HEAD}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid approved head; nothing was merged"
[[ "${RELEASE}" == release/* ]] || fail "no valid release branch (got '${RELEASE}')"
[ -n "${DEFAULT_BRANCH}" ] || fail "no default branch"
SHORT="${APPROVED_HEAD:0:7}"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${REPO}" --json state,headRefOid,baseRefName,headRefName) \
  || fail "could not read PR #${PR_NUMBER}"
STATE=$(jq -r '.state' <<< "${PR}")
PR_HEAD=$(jq -r '.headRefOid // ""' <<< "${PR}")
BASE=$(jq -r '.baseRefName // ""' <<< "${PR}")
HEAD_REF=$(jq -r '.headRefName // ""' <<< "${PR}")

[ "${BASE}" = "${DEFAULT_BRANCH}" ] || refuse "PR #${PR_NUMBER} targets '${BASE}', not ${DEFAULT_BRANCH}"
[ "${HEAD_REF}" = "${RELEASE}" ] || refuse "PR #${PR_NUMBER} comes from '${HEAD_REF}', not ${RELEASE}"
[ "${PR_HEAD}" = "${APPROVED_HEAD}" ] \
  || refuse "PR #${PR_NUMBER}'s head moved from the approved ${SHORT} to ${PR_HEAD:0:7} after the approval; run the release again to be asked about the new head"
case "${STATE}" in
  OPEN) ;;
  MERGED)
    emit '["release_already_merged"]' "PR #${PR_NUMBER} is already merged at the approved ${SHORT}."
    exit 0 ;;
  *) refuse "PR #${PR_NUMBER} is ${STATE}, not open" ;;
esac

git fetch --quiet origin "${RELEASE}" || fail "could not fetch ${RELEASE} from origin"
ORIGIN_SHA=$(git rev-parse "origin/${RELEASE}") || fail "no origin/${RELEASE}"
[ "${ORIGIN_SHA}" = "${APPROVED_HEAD}" ] \
  || refuse "${RELEASE} moved from the approved ${SHORT} to ${ORIGIN_SHA:0:7} after the approval; run the release again"

read_required_checks "${PR_NUMBER}" "${REPO}" || fail "${CHECKS_ERROR}"
FAILING=$(jq -r '[ .[] | select(.bucket == "fail" or .bucket == "cancel") | .name ] | join(", ")' <<< "${CHECKS}")
[ -z "${FAILING}" ] || refuse "required check failing on ${SHORT}: ${FAILING}"
PENDING=$(jq -r '[ .[] | select(.bucket == "pending") | .name ] | join(", ")' <<< "${CHECKS}")
[ -z "${PENDING}" ] || refuse "required checks still running on ${SHORT}: ${PENDING}; resume after they pass"

emit '[]' "PR #${PR_NUMBER} is open at the approved ${SHORT}, and its required checks are not failing."

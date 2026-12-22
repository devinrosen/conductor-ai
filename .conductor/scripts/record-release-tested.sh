#!/usr/bin/env bash
# record-release-tested.sh — the `release` workflow's record of the tip the tests ran on (#4258).
#
# Runs right after hook-release-test, not before it: a resume starts again at the failed step and
# doesn't rerun the completed steps before it, so a step before the hook would keep the tip of the
# first pass, like check-release-ready's START_SHA. After a fix merged into the release branch and
# the worktree fast-forwarded, the resumed tests run on the new tip, and this step records it.
#
# The test steps don't commit, so HEAD here is the tree the tests ran on. It must contain
# origin/<release>: HEAD is the tip, or the tip plus a version commit a repeated run kept. Then
# every commit on the branch was tested, and push-release leases on that origin tip. Otherwise
# someone pushed during the tests, or the worktree wasn't fast-forwarded: refuse.
#
# Env: RELEASE_BRANCH, START_SHA (check-release-ready's, only named in messages), DRY_RUN (unused:
# the step only fetches and reads).
# Emits release_tested_sha (the origin tip the tests ran on).
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"

refuse() { printf 'FLOW_STOP: release not pushed: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
RELEASE=$(clean RELEASE_BRANCH)
START_SHA=$(clean START_SHA)
[[ "${RELEASE}" == release/* ]] || fail "no valid release branch (got '${RELEASE}')"

git fetch --quiet origin "${RELEASE}" || fail "could not fetch ${RELEASE} from origin"
ORIGIN_SHA=$(git rev-parse "origin/${RELEASE}") || fail "no origin/${RELEASE}"
HEAD_SHA=$(git rev-parse HEAD)

git merge-base --is-ancestor "${ORIGIN_SHA}" HEAD \
  || refuse "origin/${RELEASE} is at ${ORIGIN_SHA:0:7}, which the tested HEAD ${HEAD_SHA:0:7} doesn't contain (someone pushed during the tests, or the worktree wasn't fast-forwarded): fast-forward the worktree to origin/${RELEASE} and resume from hook-release-test, or run the release again"

CONTEXT="Tests ran on ${RELEASE} at ${ORIGIN_SHA:0:7}"
if [ -n "${START_SHA}" ] && [ "${START_SHA}" != "${ORIGIN_SHA}" ]; then
  CONTEXT="${CONTEXT} (the run started at ${START_SHA:0:7})"
fi
jq -n --arg c "${CONTEXT}." --arg t "${ORIGIN_SHA}" '{markers: [], context: $c, release_tested_sha: $t}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

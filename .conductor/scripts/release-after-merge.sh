#!/usr/bin/env bash
# release-after-merge.sh — conductor-ai's hook-release-after-merge (#3842): exports the
# release_manual_step that release-done prints: run finish.sh by hand. The run never runs it,
# because finish.sh reinstalls the `conductor` this run is using. It names the Release workflow
# run (which tags vX.Y.Z and creates the GitHub release) when `gh run list` finds one. Not in the
# pipeline base.
#
# Env: VERSION, REPO (owner/name), MERGE_COMMIT.
set -uo pipefail

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
VERSION=$(clean VERSION)
REPO=$(clean REPO)
MERGE_COMMIT=$(clean MERGE_COMMIT)
[ -n "${VERSION}" ] || VERSION="X.Y.Z"

RUN=""
if [ -n "${REPO}" ] && runs=$(gh run list --repo "${REPO}" --workflow release.yml --branch main --limit 5 \
     --json url,headSha,status 2>/dev/null); then
  RUN=$(jq -r --arg s "${MERGE_COMMIT}" '[ .[] | select($s == "" or .headSha == $s) ] | first // empty | "\(.url) (\(.status))"' <<< "${runs}" 2>/dev/null)
fi
STEP="Once the Release workflow has tagged v${VERSION}${RUN:+ (${RUN})}, run \`scripts/release/finish.sh ${VERSION}\` from the main checkout, on main, then do the steps it prints. Not from this run: it reinstalls conductor."
jq -n --arg s "${STEP}" '{markers: [], context: $s, release_manual_step: $s}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

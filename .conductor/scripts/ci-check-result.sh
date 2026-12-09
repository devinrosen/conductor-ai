#!/usr/bin/env bash
# ci-check-result.sh — reads a CI check's result for one commit, so a verify recipe can take a
# check from CI instead of running it again (#3684).
#
# Usage: ci-check-result.sh <sha> <check name> [<step name>]
#
# Takes the newest check run named <check name> on <sha> (a re-run creates a new one, with a
# higher id). With a <step name>, the result comes from the conclusion of the job's step whose
# name equals or starts with it: a job whose steps are all gated on a path filter reports
# `success` even when it ran nothing, so only the step tells "ran and passed" from "skipped".
#
# Prints one line on stdout:
#   result=<pass|fail|skipped|pending|missing> check="<name>" step="<step>" sha=<sha7> url=<job url>
# (url is empty when there is no check run), and a short reason on stderr.
#
# Exit codes:
#   0  pass: the check (and step) ran and passed on <sha>
#   1  fail: it ran and failed (failure, cancelled, timed out, ...)
#   3  not usable: skipped, still pending, or missing (no such check run, or no such step);
#      CI gives no evidence for this commit, so verify locally
#   2  bad usage or an unreadable gh response
#
# The repository is GH_REPO when set, else `gh repo view`.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"

err() { printf 'ci-check-result: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 2; }

[ $# -ge 2 ] && [ $# -le 3 ] || err "usage: ci-check-result.sh <sha> <check name> [<step name>]"
SHA="$1"
CHECK="$2"
STEP="${3:-}"
[[ "${SHA}" =~ ^[0-9a-f]{7,40}$ ]] || err "not a commit SHA: '${SHA}'"
[ -n "${CHECK}" ] || err "the check name is empty"

REPO="${GH_REPO:-}"
if [ -z "${REPO}" ]; then
  REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || err "could not resolve the repository"
fi
[ -n "${REPO}" ] || err "could not resolve the repository"

report() { # RESULT URL REASON EXIT
  printf 'result=%s check="%s" step="%s" sha=%s url=%s\n' "$1" "${CHECK}" "${STEP}" "${SHA:0:7}" "$2"
  printf 'ci-check-result: %s\n' "$3" >&2
  exit "$4"
}

ENCODED=$(jq -rn --arg s "${CHECK}" '$s | @uri')
RUNS=$(gh_retry gh api "repos/${REPO}/commits/${SHA}/check-runs?check_name=${ENCODED}&per_page=100") \
  || err "could not list the check runs of ${SHA:0:7}"
RUN=$(printf '%s' "${RUNS}" | jq -c --arg n "${CHECK}" \
  '[(.check_runs // [])[] | select(.name == $n)] | sort_by(.id) | last // empty' 2>/dev/null) \
  || err "unreadable check runs for ${SHA:0:7}"

[ -n "${RUN}" ] || report missing "" "no '${CHECK}' check run on ${SHA:0:7}" 3

ID=$(printf '%s' "${RUN}" | jq -r '.id')
STATUS=$(printf '%s' "${RUN}" | jq -r '.status // ""')
CONCLUSION=$(printf '%s' "${RUN}" | jq -r '.conclusion // ""')
URL=$(printf '%s' "${RUN}" | jq -r '.html_url // ""')

[ "${STATUS}" = "completed" ] || report pending "${URL}" "'${CHECK}' is ${STATUS:-not completed} on ${SHA:0:7}" 3
case "${CONCLUSION}" in
  success) ;;
  skipped|neutral) report skipped "${URL}" "'${CHECK}' concluded ${CONCLUSION} on ${SHA:0:7}" 3 ;;
  *) report fail "${URL}" "'${CHECK}' concluded ${CONCLUSION:-with no conclusion} on ${SHA:0:7}" 1 ;;
esac

[ -n "${STEP}" ] || report pass "${URL}" "'${CHECK}' passed on ${SHA:0:7}" 0

[[ "${ID}" =~ ^[0-9]+$ ]] || err "check run of '${CHECK}' has no id"
JOB=$(gh_retry gh api "repos/${REPO}/actions/jobs/${ID}") || err "could not read job ${ID}"
STEP_CONCLUSION=$(printf '%s' "${JOB}" | jq -r --arg s "${STEP}" \
  '[(.steps // [])[] | select((.name // "") as $n | $n == $s or ($n | startswith($s)))] | first
   | if . == null then "<missing>" else (.conclusion // "") end' 2>/dev/null) \
  || err "unreadable job ${ID}"

case "${STEP_CONCLUSION}" in
  "<missing>") report missing "${URL}" "job ${ID} has no step named '${STEP}' (the job's steps changed?)" 3 ;;
  success) report pass "${URL}" "'${CHECK}' step '${STEP}' passed on ${SHA:0:7}" 0 ;;
  skipped) report skipped "${URL}" "'${CHECK}' step '${STEP}' was skipped on ${SHA:0:7} (the job reported success without running it)" 3 ;;
  "") report pending "${URL}" "'${CHECK}' step '${STEP}' has no conclusion yet" 3 ;;
  *) report fail "${URL}" "'${CHECK}' step '${STEP}' concluded ${STEP_CONCLUSION} on ${SHA:0:7}" 1 ;;
esac

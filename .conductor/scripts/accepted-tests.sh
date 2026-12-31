#!/usr/bin/env bash
# accepted-tests.sh — which of the PR's removed or flipped tests a person accepted (#4312).
#
# Runs as review-pr's accepted-tests step, after review-reply-check and right before
# review-aggregator, which drops a sign-off finding about an accepted test. Never name it
# review-*: aggregate-reviews.sh counts every review-* step as a reviewer. A repo's workflow must
# keep the name accepted-tests: conductor reads the replies' acceptances from this step's rows.
#
# The answer is `conductor pipeline accepted-tests` (conductor 0.44.0 or later): the acceptances
# recorded for this PR in conductor's database, plus the tests this round's replies accept, each
# checked in git history. A reply counts when review-reply-check says it answers a sign-off
# finding and a person with write access wrote it and names the test file. It covers the tests of
# that file listed at the last review's commit. Comments are never read as records.
#
# Env: BASE_BRANCH (from resolve-pr-base), PR_NUMBER, WORKFLOW_RUN_ID (this run; its repo is
# searched), PRIOR_CONTEXTS (the engine's prior_contexts JSON array, or PRIOR_CONTEXTS_FILE when it
# is too large for the environment), DRY_RUN ("true": don't edit
# the PR body).
#
# Emits, always all of them (exported variables persist across iterate-pr's loop iterations):
#   accepted_tests         the accepted tests, with who, when, how, at which commit and `lines`
#   open_tests             the listed tests that still need a decision
#   accepted_tests_listed  "true" when both lists were made; "false" otherwise, and then the
#                          aggregator treats no test as accepted
#   accepted_tests_pr      the PR number
#   reply_acceptances      what this round's replies accept: the record that later reviews read
#   accepted_findings      the other findings a person accepted at a gate of this PR that still hold
#                          (#4520): the finding's file, and every file its text names, is the same
#                          as at the accepted commit. The aggregator lists them and doesn't block on
#                          them. [] when none holds, when the lists couldn't be made and with a
#                          conductor before 0.53.0
# When a reply accepted something, the PR body's `## Removed or changed tests` section is
# refreshed. Without that, detect-removed-tests already wrote it.
#
# Never fails the review: when the answer can't be had, no test counts as accepted.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)" || exit 1
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)" || exit 1
# shellcheck source=lib-removed-tests.sh
source "$(lib_path lib-removed-tests.sh)" || exit 1
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)" || exit 1

emit() { # CONTEXT PR LISTED STATE_JSON
  jq -c --arg context "$1" --arg pr "$2" --arg listed "$3" \
    '{markers: [], context: $context, accepted_tests: (.accepted_tests // []), open_tests: (.open_tests // []),
      accepted_tests_listed: $listed, accepted_tests_pr: $pr, reply_acceptances: (.new_acceptances // []),
      accepted_findings: (.accepted_findings // [])}' <<< "$4" \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

PR="${PR_NUMBER:-}"
[[ "${PR}" =~ ^[0-9]+$ ]] || PR=""

none() { # WHY
  echo "WARNING: accepted-tests: $1" >&2
  emit "No accepted tests are known: $1" "${PR}" "false" '{}'
  exit 0
}

BASE="${BASE_BRANCH:-}"
[ -n "${BASE}" ] || none "BASE_BRANCH is not set (the workflow must run resolve-pr-base first)"
[ -n "${PR}" ] || none "there is no PR number"
[[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] || none "there is no workflow run ID"

# A history too large for the environment arrives as PRIOR_CONTEXTS_FILE (#4413), which the
# command reads itself: export the value only when it didn't come from a file.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || none "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read"
[ -n "${PRIOR_CONTEXTS_FILE-}" ] || export PRIOR_CONTEXTS
load_accepted_tests --for-run "${WORKFLOW_RUN_ID}" --pr "${PR}" --base "origin/${BASE}" \
  --patterns-from "origin/${BASE}" || none "${ACCEPTED_ERROR}"
STATE="${ACCEPTED_STATE}"

CONTEXT=$(jq -r '"\(.accepted_tests | length) removed or flipped test(s) accepted by a person, \(.open_tests | length) still need a decision; "
  + "\(.new_acceptances | length) accepted by a reply since the last review."
  + ((.accepted_findings // []) | length | if . == 0 then "" else " \(.) other accepted finding(s) still hold." end)' <<< "${STATE}")
if [ "$(jq '.new_acceptances | length' <<< "${STATE}")" -gt 0 ]; then
  if [ "${DRY_RUN:-false}" = "true" ]; then
    CONTEXT="${CONTEXT} Dry run: PR body not updated."
  else
    update_removed_tests_body "${PR}" "$(jq -r '.section // ""' <<< "${STATE}")"
    CONTEXT="${CONTEXT}${BODY_NOTE:+ ${BODY_NOTE}}"
  fi
fi

emit "${CONTEXT}" "${PR}" "true" "${STATE}"
exit 0

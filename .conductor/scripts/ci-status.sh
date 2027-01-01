#!/usr/bin/env bash
# ci-status.sh — fix-ci (#4786): waits for the PR's checks on HEAD and says whether CI needs a fix.
#
# The wait is wait-for-pr-checks with ON_FAIL=report and WAIT_ALL_CHECKS=true: until every check has
# finished, or a required one failed. CI needs a fix when a required check failed, or any other one
# did, since many repos require none. Then it emits the marker has_failures, and ci_failures for the
# fix-ci-failures brief: the failed checks with their links. Otherwise it emits no marker, and an
# empty ci_failures.
# It fails (exit 1) when required checks still ran at the wait's limit, since nothing is known to be
# broken then. The wait's own failures and refusals (no PR, a PR head that isn't the local one, a
# conflict with the base, unreadable checks) pass through as they are.
#
# Env: PR_NUMBER, DRY_RUN, and the wait's WAIT_TIMEOUT, POLL_INTERVAL and EMPTY_GRACE.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)" || exit 1

fail() { printf 'ci-status: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

# emit MARKERS(JSON) CONTEXT CI_FAILURES
emit() {
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --arg c "$2" --arg f "$3" '{markers: $m, context: $c, ci_failures: $f}')"
  exit 0
}

# failed_list CHECKS(JSON) — the failed ones of [{name, bucket, link}], one line each.
failed_list() {
  jq -r 'def flat: tostring | gsub("[\\r\\n\\t]+"; " ");
    .[] | select(.bucket == "fail" or .bucket == "cancel")
    | "- \(.name | flat)" + (if (.link // "") == "" then "" else " (\(.link | flat))" end)' <<< "$1"
}

WAIT_SCRIPT=$(lib_path wait-for-pr-checks) || exit 1
# Its stderr goes through, so its FLOW_STOP line stays the last one.
WAITED=$(ON_FAIL=report WAIT_ALL_CHECKS=true lib_run "${WAIT_SCRIPT}") || exit 1
WAITED=$(awk '/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }' <<< "${WAITED}")
MARKERS=$(jq -er '.markers | join(" ")' <<< "${WAITED:-null}" 2>/dev/null) \
  || fail "could not read the result of the wait for PR #${PR_NUMBER:-}'s checks"
WHAT=$(jq -r '.context // ""' <<< "${WAITED}")

case " ${MARKERS} " in
  *" checks_failed "*)
    case "${WHAT}" in
      *"required checks still running"*) fail "CI did not finish: ${WHAT}. When it has, resume the run" ;;
    esac
    FAILED=""
    if read_all_checks "${PR_NUMBER}"; then
      FAILED=$(failed_list "${ALL_CHECKS}") || FAILED=""
    else
      echo "WARNING: ci-status: the failed checks have no links: ${ALL_CHECKS_ERROR}" >&2
    fi
    [ -n "${FAILED}" ] || FAILED="- $(jq -r '.failed_checks // "unknown"' <<< "${WAITED}")" ;;
  *" checks_green "*)
    FAILED=$(failed_list "$(jq -c '.check_results.failed // []' <<< "${WAITED}")") \
      || fail "could not read which checks of PR #${PR_NUMBER:-} failed"
    [ -n "${FAILED}" ] || emit '[]' "${WHAT}" "" ;;
  *) fail "nothing says whether CI passed on PR #${PR_NUMBER:-}: ${WHAT}" ;;
esac

FAILURES="CI checks that failed on $(git rev-parse --short=7 HEAD):
${FAILED}"
[ "${#FAILURES}" -le 8000 ] || FAILURES="${FAILURES:0:8000} [...]"
emit '["has_failures"]' "CI needs a fix: ${WHAT}" "${FAILURES}"

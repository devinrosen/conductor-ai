#!/usr/bin/env bash
# stop-prepare-again.sh — verify-and-merge, after merge-prepared (#4216): stops the run when
# merge-prepared ended with prepare_again, so a run outside the queue doesn't end `completed`
# with nothing merged. Since 2.0.0 a conflict or a failure after the gate is no longer resolved
# and verified again in the same run: the PR goes back to prepare-merge, which a new run of
# verify-and-merge does.
#
# Env vars: REASON (conflict, failed_after_base, checks_failed, head_moved or not_prepared), FILES (the
# conflicting files), CHECKS (the failing checks), PR_NUMBER, BASE_BRANCH. Empty means
# not set.
#
# The stop reason must contain neither "a person must approve" nor a `verify-and-merge:` prefix:
# the queue reads the first as a sign-off request, and the second is an error's, not a stop's.
set -uo pipefail

oneline() { printf '%s' "${!1:-}" | tr '\r\n' '  '; }
REASON=$(oneline REASON)
FILES=$(oneline FILES)
CHECKS=$(oneline CHECKS)
PR=$(oneline PR_NUMBER)
BASE=$(oneline BASE_BRANCH)
BASE="${BASE:-the base}"
PR_NAME="PR #${PR:-?}"

case "${REASON}" in
  conflict) WHY="${BASE} moved and conflicts with the branch${FILES:+ in: ${FILES}}" ;;
  failed_after_base) WHY="${BASE} moved and the merged head fails${CHECKS:+: ${CHECKS}}" ;;
  checks_failed) WHY="a required check failed or didn't finish before the merge${CHECKS:+: ${CHECKS}}" ;;
  head_moved) WHY="${PR_NAME} has commits that weren't prepared, or was rebased" ;;
  not_prepared) WHY="${PR_NAME} has no record of being prepared for merge" ;;
  *) WHY="${PR_NAME} has to be prepared again${REASON:+ (${REASON})}" ;;
esac
printf 'FLOW_STOP: not merged: %s; run verify-and-merge again to prepare it again\n' "${WHY}" >&2
exit 1

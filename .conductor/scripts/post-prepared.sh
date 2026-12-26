#!/usr/bin/env bash
# post-prepared.sh — merge-prepared, just before squash-merge (#4216): posts the merge's short
# verification comment. The full report is the one prepare-merge's post-verification posted for
# the prepared head; this says which head is merged and why it is still covered:
#   base unchanged: "Prepared at <head7> (report above); merging <head7>."
#   base moved:     "...; merging <merged7>, into which <base> <base7> was merged without
#                   conflict; verify passed on it." With CI_AFTER_BASE it ends "it builds, and CI
#                   passed on it" (#4367).
#   With DEVICE_ON_BASE_NOTE (the device suites were left to the base branch, #4492) it never says
#   that verify passed on the merged head without saying the device suites didn't run there:
#   "...; verify passed on it without the device suites: <note>", or with CI_AFTER_BASE "...; it
#   builds, and CI passed on it; <note>". The note names how often the base branch runs them and
#   the commit they last passed on for the PR.
# The comment ends with a hidden `<!-- conductor-prepared-merge head=SHA -->` line. A comment with
# the same line already on the PR (a rerun) means nothing is posted again.
#
# Env vars: PR_NUMBER, HEAD_SHA (the head squash-merge merges), PREPARED_HEAD, BASE_BRANCH,
# BASE_MOVED (prepared-outcome's base_moved, true or false), CI_AFTER_BASE (after-base-mode's
# ci_after_base: CI ran the tests on the merged head), DEVICE_ON_BASE_NOTE (device-on-base.sh's
# device_on_base_note), WORKFLOW_RUN_ID, DRY_RUN (print the comment instead of posting it). An
# unfilled `{{...}}` reads as empty.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

for v in PREPARED_HEAD BASE_BRANCH BASE_MOVED CI_AFTER_BASE DEVICE_ON_BASE_NOTE WORKFLOW_RUN_ID DRY_RUN; do
  case "${!v:-}" in *"{{"*) printf -v "${v}" '%s' "" ;; *) printf -v "${v}" '%s' "${!v:-}" ;; esac
done
[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
[[ "${PREPARED_HEAD}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid prepared head"
case "${BASE_MOVED:=false}" in true | false) ;; *) fail "BASE_MOVED must be true or false, got '${BASE_MOVED}'" ;; esac

MARK="<!-- conductor-prepared-merge head=${HEAD_SHA} -->"
TEXT="**Merge verification:** prepared at \`${PREPARED_HEAD:0:7}\` (report above); merging \`${HEAD_SHA:0:7}\`"
if [ "${BASE_MOVED}" = "true" ]; then
  NOTE=$(printf '%s' "${DEVICE_ON_BASE_NOTE}" | tr '\r\n' '  ' | sed -e 's/<!--/\&lt;!--/g')
  if [ -z "${NOTE}" ]; then
    PASSED="verify passed on it"
    [ "${CI_AFTER_BASE}" != "true" ] || PASSED="it builds, and CI passed on it"
  else
    PASSED="verify passed on it without the device suites: ${NOTE}"
    [ "${CI_AFTER_BASE}" != "true" ] || PASSED="it builds, and CI passed on it; ${NOTE}"
  fi
  BASE_AT=$(git merge-base "${HEAD_SHA}" "origin/${BASE_BRANCH}" 2>/dev/null || true)
  TEXT="${TEXT}, into which \`${BASE_BRANCH}\`${BASE_AT:+ \`${BASE_AT:0:7}\`} was merged without conflict; ${PASSED}"
fi
TEXT="${TEXT}.${WORKFLOW_RUN_ID:+ Run \`${WORKFLOW_RUN_ID}\`.}"
COMMENT=$(printf '%s\n\n%s' "${TEXT}" "${MARK}")

emit() {
  jq -n --arg ctx "$1" '{markers: [], context: $ctx}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would post on PR #${PR_NUMBER}:"
  printf '%s\n' "${COMMENT}"
  emit "[dry run] the merge verification for ${HEAD_SHA:0:7} would be posted."
  exit 0
fi

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "could not resolve the repository"
EXISTING=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments" \
  | jq -s --arg mark "${MARK}" '[ .[] | if type == "array" then .[] else . end | objects | select((.body // "") | contains($mark)) ] | length') \
  || fail "could not read the comments of PR #${PR_NUMBER}"
if [ "${EXISTING}" -gt 0 ]; then
  echo "The merge verification for ${HEAD_SHA:0:7} is already on PR #${PR_NUMBER}; not posting another." >&2
  emit "The merge verification for ${HEAD_SHA:0:7} was already posted."
  exit 0
fi

BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/prepared_comment.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT
printf '%s\n' "${COMMENT}" > "${BODY_FILE}"
check_text_before_post "${OWNER_REPO}" "${BODY_FILE}" \
  || refuse "the merge verification names a private registered repo (${CHECK_TEXT_MATCHES}); nothing was merged"
gh_retry gh pr comment "${PR_NUMBER}" --repo "${OWNER_REPO}" --body-file "${BODY_FILE}" >/dev/null \
  || fail "could not post the merge verification on PR #${PR_NUMBER}; nothing was merged"
emit "Posted the merge verification for ${HEAD_SHA:0:7} on PR #${PR_NUMBER}."

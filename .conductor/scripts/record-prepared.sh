#!/usr/bin/env bash
# record-prepared.sh — prepare-merge's last step (#4216): records on the PR what was prepared, so
# that merge-prepared, a later step or a later run, can merge it without verifying it again.
#
# It posts one `## Prepared for merge` comment on the PR; read-prepared.sh takes the newest one
# from a trusted author, so a new prepare overwrites the record. It is a comment, not the PR body,
# because the body can be edited by anyone who can edit the PR and would let a record be forged. The section has a line a person reads and
# three hidden markers that read-prepared.sh reads:
#   <!-- conductor:prepared-head SHA -->      the head that was reviewed, verified and answered for
#   <!-- conductor:prepared-base SHA -->      the newest base commit that head contains
#                                             (git merge-base HEAD origin/BASE_BRANCH)
#   <!-- conductor:prepared-evidence B64 -->  base64 of compact JSON: {head, base, base_branch,
#                                             linked_issues, required_checks, review_withheld,
#                                             signed_off_sha, accepted_unverified,
#                                             accepted_findings_sha, accepted_findings (a count),
#                                             asked_person, verdict, criteria: [{criterion, status}], run_id}
# The verdict and criteria are the last verification report in PRIOR_CONTEXTS (the second
# one after a fix, which has the same step name): verify-acceptance's, or the criterion checks
# wait's after it, which settled its needs_check criteria (lib-criteria.sh's crit_report_entry,
# #4521); none (a dry-run smoke) records verdict "unknown" and no criteria. squash-merge's commit body comes from `## Summary` only and drops
# HTML comments, so none of this reaches the commit.
#
# Refuses (FLOW_STOP) when the PR head, the local HEAD and HEAD_SHA differ, or the working tree
# has changes: a record for a head that wasn't verified would let it merge unverified. It also
# refuses when the last check-pr-ready.sh result in PRIOR_CONTEXTS has findings a person must decide on
# (sign_off_findings: removed or flipped tests, #4301, and findings accepted before, #4520) and
# ACCEPTED_FINDINGS_SHA isn't HEAD_SHA: nobody was asked about them, for example because the run has
# an older workflow definition or a repo's own older merge-gate.sh.
#
# Env vars: PR_NUMBER, HEAD_SHA, BASE_BRANCH, LINKED_ISSUES, REQUIRED_CHECKS (check-pr-ready's),
# REVIEW_WITHHELD (check-pr-ready's), SIGNED_OFF_SHA (record-gate-answer's, empty without a
# sign-off), EARLIER_SIGNED_OFF_SHA and EARLIER_SIGNED_OFF_RUN (check-pr-ready's earlier_signed_off_sha
# and earlier_signed_off_run, #4649: an earlier prepare-merge run's sign-off of the withheld review
# that covers the head; without SIGNED_OFF_SHA and with REVIEW_WITHHELD=true, a valid one is recorded
# as signed_off_sha, so merge-prepared and squash-merge check it as any sign-off, and the line says
# `sign-off: yes (given at <sha>, run <run>)`), ACCEPTED_FINDINGS_SHA (record-gate-answer's, empty when the gate didn't ask about
# findings), ACCEPTED_UNVERIFIED and ASKED_PERSON (merge-gate's), PRIOR_CONTEXTS, WORKFLOW_RUN_ID,
# DRY_RUN (print the section instead of posting it). PRIOR_CONTEXTS may arrive as PRIOR_CONTEXTS_FILE
# instead, a file holding it, when it is too large for the environment (#4413). Empty means not set.
#
# Emits prepared_head and prepared_base, with the marker prepared.
#
# No refusal here may contain "a person must approve": the queue reads that as a sign-off
# request.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# shellcheck source=lib-criteria.sh
source "$(lib_path lib-criteria.sh)"

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). Read before
# the loop below, which sets each variable by its name.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the verification report can't be recorded"
for v in BASE_BRANCH LINKED_ISSUES REQUIRED_CHECKS REVIEW_WITHHELD SIGNED_OFF_SHA ACCEPTED_FINDINGS_SHA ACCEPTED_UNVERIFIED \
  ASKED_PERSON PRIOR_CONTEXTS WORKFLOW_RUN_ID DRY_RUN EARLIER_SIGNED_OFF_SHA EARLIER_SIGNED_OFF_RUN; do
  printf -v "${v}" '%s' "${!v:-}"
done

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
[ -n "${BASE_BRANCH}" ] || fail "no base branch"
case "${REVIEW_WITHHELD:=false}" in true | false) ;; *) fail "REVIEW_WITHHELD must be true or false, got '${REVIEW_WITHHELD}'" ;; esac
case "${ASKED_PERSON:=false}" in true | false) ;; *) fail "ASKED_PERSON must be true or false, got '${ASKED_PERSON}'" ;; esac
[[ "${SIGNED_OFF_SHA}" =~ ^([0-9a-f]{40})?$ ]] || fail "SIGNED_OFF_SHA is not a commit SHA: '${SIGNED_OFF_SHA}'"
[[ "${ACCEPTED_FINDINGS_SHA}" =~ ^([0-9a-f]{40})?$ ]] || fail "ACCEPTED_FINDINGS_SHA is not a commit SHA: '${ACCEPTED_FINDINGS_SHA}'"
[ -n "${ACCEPTED_UNVERIFIED}" ] || ACCEPTED_UNVERIFIED="[]"
# An earlier run's sign-off (header); one that isn't a commit and a run counts as none.
SIGNED_HOW=""
if [ -z "${SIGNED_OFF_SHA}" ] && [ "${REVIEW_WITHHELD}" = "true" ] && [[ "${EARLIER_SIGNED_OFF_SHA}" =~ ^[0-9a-f]{40}$ ]] \
  && [[ "${EARLIER_SIGNED_OFF_RUN}" =~ ^[0-9A-Za-z_-]+$ ]]; then
  SIGNED_OFF_SHA="${EARLIER_SIGNED_OFF_SHA}"
  SIGNED_HOW=" (given at ${SIGNED_OFF_SHA:0:7}, run ${EARLIER_SIGNED_OFF_RUN})"
fi
jq -e 'type == "array"' <<< "${ACCEPTED_UNVERIFIED}" >/dev/null 2>&1 \
  || fail "ACCEPTED_UNVERIFIED is not a JSON array, so what was accepted unverified can't be recorded: ${ACCEPTED_UNVERIFIED:0:200}"

REDO="run verify-and-merge again to prepare it again"
LOCAL=$(git rev-parse HEAD) || fail "could not read the local HEAD"
[ "${LOCAL}" = "${HEAD_SHA}" ] \
  || refuse "the branch head moved to ${LOCAL:0:7} since ${HEAD_SHA:0:7} was verified; ${REDO}"
[ -z "$(git status --porcelain)" ] \
  || refuse "the worktree has uncommitted changes, so ${HEAD_SHA:0:7} can't be recorded as prepared: $(dirty_files)"

FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
  || fail "could not fetch origin/${BASE_BRANCH}: ${FETCH_ERR}"
PREPARED_BASE=$(git merge-base HEAD "origin/${BASE_BRANCH}" 2>/dev/null) \
  || fail "${HEAD_SHA:0:7} has no common commit with origin/${BASE_BRANCH}"

# The last verification report: its verdict and each criterion's status. A verify-acceptance
# entry whose report can't be read fails the record; no entry at all (a dry-run smoke) is null.
REPORT=$(jq -c "${CRITERIA_JQ_DEFS}"'
  [ .[]? | select(crit_report_entry) ] | last
  | if . == null then null else
      [ .structured_output, .context ] | map(strings | try fromjson catch empty | objects) | first
    end
  | if type == "object" then . else null end
' <<< "${PRIOR_CONTEXTS:-[]}" 2>/dev/null) || fail "PRIOR_CONTEXTS is not readable JSON, so the verification report can't be recorded"
[ -n "${REPORT}" ] || REPORT=null
if [ "${REPORT}" = "null" ] && jq -e "${CRITERIA_JQ_DEFS}"'[ .[]? | select(crit_report_entry) ] | length > 0' \
  <<< "${PRIOR_CONTEXTS:-[]}" >/dev/null 2>&1; then
  fail "the verify-acceptance report in PRIOR_CONTEXTS can't be read, so its verdict can't be recorded"
fi

# How many findings the last check of the PR left to a person (header), and what to call them.
FINDINGS=$(jq -er '
  [ .[]? | objects | [ .structured_output, .context ]
    | map(strings | try fromjson catch empty | objects) | first // empty
    | select(has("sign_off_findings")) ] | last
  | if . == null then "0 finding(s)"
    else .sign_off_findings | if type == "string" then fromjson else . end | arrays
      | "\(length) \(if any(.[]; .kind? == "accepted_finding") then "" else "removed or flipped test " end)finding(s)" end
' <<< "${PRIOR_CONTEXTS:-[]}" 2>/dev/null) || fail "the sign-off findings of the last check in PRIOR_CONTEXTS can't be read"
FINDINGS_TEXT="${FINDINGS}"
FINDINGS="${FINDINGS%% *}"
if [ "${FINDINGS}" -gt 0 ] && [ "${ACCEPTED_FINDINGS_SHA}" != "${HEAD_SHA}" ]; then
  refuse "the review of ${HEAD_SHA:0:7} is blocked by ${FINDINGS_TEXT} that nobody was asked about; run verify-and-merge again to be asked"
fi

EVIDENCE=$(jq -cn --arg head "${HEAD_SHA}" --arg base "${PREPARED_BASE}" --arg branch "${BASE_BRANCH}" \
  --arg issues "${LINKED_ISSUES}" --arg req "${REQUIRED_CHECKS}" --arg withheld "${REVIEW_WITHHELD}" \
  --arg signed "${SIGNED_OFF_SHA}" --argjson accepted "${ACCEPTED_UNVERIFIED}" --arg asked "${ASKED_PERSON}" \
  --arg run "${WORKFLOW_RUN_ID}" --argjson report "${REPORT}" \
  --arg findings_sha "${ACCEPTED_FINDINGS_SHA}" --argjson findings "${FINDINGS}" '
  {head: $head, base: $base, base_branch: $branch, linked_issues: $issues, required_checks: $req,
   review_withheld: $withheld, signed_off_sha: $signed, accepted_unverified: $accepted,
   accepted_findings_sha: $findings_sha, accepted_findings: $findings,
   asked_person: $asked,
   verdict: (if $report == null then "unknown" elif $report.verified == true then "verified" else "failed" end),
   criteria: [ ($report.criteria // [])[]? | objects | {criterion: (.criterion // "" | tostring), status: (.status // "" | tostring)} ],
   run_id: $run}') || fail "could not build the prepared evidence"

PASSED=$(jq -r '[.criteria[] | select(.status == "pass")] | length' <<< "${EVIDENCE}")
PERSON=$(jq -r '[.criteria[] | select(.status == "needs_person")] | length' <<< "${EVIDENCE}")
ACCEPTED=$(jq -r '.accepted_unverified | length' <<< "${EVIDENCE}")
SIGNED="no"
[ -z "${SIGNED_OFF_SHA}" ] || SIGNED="yes${SIGNED_HOW}"
LINE="Verified at \`${HEAD_SHA:0:7}\` against \`${BASE_BRANCH}\` \`${PREPARED_BASE:0:7}\`${WORKFLOW_RUN_ID:+ by run \`${WORKFLOW_RUN_ID}\`}: ${PASSED} criteria pass, ${PERSON} need a person"
[ "${ASKED_PERSON}" = "true" ] && LINE="${LINE} (accepted at the gate)"
[ "${ACCEPTED}" -eq 0 ] || LINE="${LINE}, ${ACCEPTED} accepted unverified"
[ "${FINDINGS}" -eq 0 ] || LINE="${LINE}, ${FINDINGS_TEXT} accepted"
LINE="${LINE}, sign-off: ${SIGNED}."

SECTION=$(printf '## Prepared for merge\n\n%s\n\n<!-- conductor:prepared-head %s -->\n<!-- conductor:prepared-base %s -->\n<!-- conductor:prepared-evidence %s -->' \
  "${LINE}" "${HEAD_SHA}" "${PREPARED_BASE}" "$(jq -rn --arg e "${EVIDENCE}" '$e | @base64')")

emit() {
  jq -n --arg head "${HEAD_SHA}" --arg base "${PREPARED_BASE}" --arg ctx "$1" \
    '{markers: ["prepared"], context: $ctx, prepared_head: $head, prepared_base: $base}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would post on PR #${PR_NUMBER}:"
  printf '%s\n' "${SECTION}"
  emit "[dry run] ${HEAD_SHA:0:7} would be recorded as prepared against ${BASE_BRANCH} ${PREPARED_BASE:0:7}."
  exit 0
fi

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "could not resolve the repository"
PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${OWNER_REPO}" --json headRefOid,state) \
  || fail "could not read PR #${PR_NUMBER}"
PR_HEAD=$(jq -r '.headRefOid // ""' <<< "${PR}")
[ "${PR_HEAD}" = "${HEAD_SHA}" ] \
  || refuse "PR #${PR_NUMBER}'s head ${PR_HEAD:0:7} is not the verified head ${HEAD_SHA:0:7}; ${REDO}"
[ "$(jq -r '.state' <<< "${PR}")" = "OPEN" ] || refuse "PR #${PR_NUMBER} is no longer open"

# The record goes in a comment, not the body: the body can be edited by the PR's author or any
# collaborator, so a section there could be forged, while read-prepared.sh only trusts a comment
# whose author is trusted (lib-trusted-review.sh). A newer comment replaces an older one.
BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/prepared_record.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT
printf '%s\n' "${SECTION}" > "${BODY_FILE}"
check_text_before_post "${OWNER_REPO}" "${BODY_FILE}" \
  || refuse "the prepared record names a private registered repo (${CHECK_TEXT_MATCHES}); reword the PR (docs/private-names.md) and ${REDO}"
gh_retry gh pr comment "${PR_NUMBER}" --repo "${OWNER_REPO}" --body-file "${BODY_FILE}" >/dev/null \
  || fail "could not record the prepared head on PR #${PR_NUMBER}"
emit "${HEAD_SHA:0:7} is prepared for merge against ${BASE_BRANCH} ${PREPARED_BASE:0:7}; recorded in a comment on PR #${PR_NUMBER}."

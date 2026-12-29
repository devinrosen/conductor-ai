#!/usr/bin/env bash
# read-prepared.sh — merge-prepared's first step (#4216): reads what prepare-merge recorded on the
# PR (record-prepared.sh's `## Prepared for merge` comment, from a trusted author only) so that the merge can go on without
# verifying again.
#
# Finds the open PR of the checked-out branch, as check-pr-ready does, and reads its three hidden
# markers: prepared-head, prepared-base and the base64 evidence JSON. Refuses (FLOW_STOP) a draft,
# a PR that isn't open and a release/* PR into the default branch, as check-pr-ready does.
#
# A PR with no markers, or with markers it can't read, was never prepared (or its record was
# edited): it emits the marker prepare_again with reason not_prepared, and merge-prepared ends
# without a merge. A PR head that no longer contains prepared-head is left to sync-base.sh, which
# reports it as head_moved.
#
# When GitHub says the PR is CONFLICTING and there is no record for its head (none, an unreadable
# one, or one whose prepared-head isn't the PR head), the reason is conflict instead (#4628), with
# files "": a prepare-merge that saw the PR start to conflict ends without a record
# (conflict-ends-prepare.sh), and the queue sends it back to be prepared again, where
# resolve-base-conflict resolves it. UNKNOWN, MERGEABLE or an unreadable value stays as above, and
# a record for the PR head is left to sync-base, which finds the conflict itself.
#
# Emits pr_number, pr_url, base_branch, prepared_head, prepared_base, head_sha (= prepared_head,
# for sync-base and squash-merge), linked_issues, required_checks, review_withheld,
# signed_off_sha, accepted_unverified, and always prepare_again ("true" or "false"), reason and
# files.
#
# DRY_RUN: the PR is read as without it. A PR with no record is then not refused: its head and
# its merge base with origin/BASE stand in, so that a dry run of verify-and-merge, whose
# prepare-merge records nothing, goes through to squash-merge's dry run.
#
# No refusal here may contain "a person must approve": the queue reads that as a sign-off
# request.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

DRY_RUN="${DRY_RUN:-}"
case "${DRY_RUN}" in *"{{"*) DRY_RUN="" ;; esac

BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo "")
{ [ -n "${BRANCH}" ] && [ "${BRANCH}" != "HEAD" ]; } || fail "not on a named branch"
LIST=$(gh_retry gh pr list --head "${BRANCH}" --state open --json number -q '.[0].number // empty') \
  || fail "could not list PRs for ${BRANCH}"
[[ "${LIST}" =~ ^[0-9]+$ ]] || refuse "no open PR for branch ${BRANCH}"
PR_NUMBER="${LIST}"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --json number,isDraft,state,baseRefName,headRefName,headRefOid,url,mergeable) \
  || fail "could not read PR #${PR_NUMBER}"
pr() { printf '%s' "${PR}" | jq -r "$1"; }
[ "$(pr '.state')" = "OPEN" ] || refuse "PR #${PR_NUMBER} is not open"
[ "$(pr '.isDraft')" = "false" ] || refuse "PR #${PR_NUMBER} is a draft"
BASE_BRANCH=$(pr '.baseRefName')
HEAD_BRANCH=$(pr '.headRefName')
PR_HEAD=$(pr '.headRefOid')
PR_URL=$(pr '.url // ""')
MERGEABLE=$(pr '.mergeable // ""')

DEFAULT_BRANCH=$(gh_retry gh repo view --json defaultBranchRef -q .defaultBranchRef.name) \
  || fail "could not resolve the default branch"
case "${HEAD_BRANCH}" in
  release/*)
    if [ "${BASE_BRANCH}" = "${DEFAULT_BRANCH}" ]; then
      refuse "${HEAD_BRANCH} -> ${DEFAULT_BRANCH} PRs are rebase-merged by hand, then finish.sh"
    fi ;;
esac

# The record is the newest comment from a trusted author (lib-trusted-review.sh) that has a
# prepared-head marker. The PR body isn't read: whoever can edit the PR could forge a record there.
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "could not resolve the repository"
COMMENTS=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments") \
  || fail "could not read the comments of PR #${PR_NUMBER}"
BODY=$(printf '%s' "${COMMENTS}" | jq -rs --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
  [ .[] | if type == "array" then .[] else . end | objects | select(trusted_author($bots))
    | select((.body // "") | test("(^|\n)<!-- conductor:prepared-head ")) ] | last | .body // ""' | tr -d '\r') \
  || fail "could not read the comments of PR #${PR_NUMBER}"
# marker NAME — the value of the last `<!-- conductor:NAME VALUE -->` line, "" without one.
marker() {
  printf '%s\n' "${BODY}" | sed -n -E "s/^<!-- conductor:$1 ([^ ]+) -->[[:space:]]*\$/\\1/p" | tail -n 1
}
PREPARED_HEAD=$(marker prepared-head)
PREPARED_BASE=$(marker prepared-base)
EVIDENCE=$(jq -cn --arg e "$(marker prepared-evidence)" '$e | @base64d | fromjson | objects' 2>/dev/null || true)

# emit PREPARE_AGAIN REASON CONTEXT [EVIDENCE_JSON]
emit() {
  local markers='[]' ev="${4:-}"
  [ "$1" = "false" ] || markers='["prepare_again"]'
  [ -n "${ev}" ] || ev='{}'
  jq -n --argjson markers "${markers}" --arg again "$1" --arg reason "$2" --arg ctx "$3" \
    --argjson ev "${ev}" --arg n "${PR_NUMBER}" --arg url "${PR_URL}" --arg base "${BASE_BRANCH}" \
    --arg head "${PREPARED_HEAD}" --arg pbase "${PREPARED_BASE}" '
    def s: if . == null then "" else tostring end;
    {markers: $markers, context: $ctx, prepare_again: $again, reason: $reason, files: "",
     pr_number: $n, pr_url: $url, base_branch: $base, prepared_head: $head, prepared_base: $pbase,
     head_sha: $head,
     linked_issues: ($ev.linked_issues | s), required_checks: ($ev.required_checks | s),
     review_withheld: (($ev.review_withheld | s) as $w | if $w == "" then "false" else $w end),
     signed_off_sha: ($ev.signed_off_sha | s),
     accepted_unverified: (($ev.accepted_unverified // []) | tojson)}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

SHA_RE='^[0-9a-f]{40}$'
if ! [[ "${PREPARED_HEAD}" =~ ${SHA_RE} && "${PREPARED_BASE}" =~ ${SHA_RE} ]] || [ -z "${EVIDENCE}" ] \
  || [ "$(jq -r '.head // ""' <<< "${EVIDENCE}")" != "${PREPARED_HEAD}" ] \
  || [ "$(jq -r '.base_branch // ""' <<< "${EVIDENCE}")" != "${BASE_BRANCH}" ]; then
  if [ "${DRY_RUN}" = "true" ]; then
    PREPARED_HEAD="${PR_HEAD}"
    git fetch --quiet origin "${BASE_BRANCH}" >/dev/null 2>&1 || true
    PREPARED_BASE=$(git merge-base "${PR_HEAD}" "origin/${BASE_BRANCH}" 2>/dev/null || true)
    emit false "" "dry run: PR #${PR_NUMBER} has no prepared record; using its head ${PR_HEAD:0:7}"
  fi
  PREPARED_HEAD=""
  PREPARED_BASE=""
  [ "${MERGEABLE}" != "CONFLICTING" ] \
    || emit true conflict "PR #${PR_NUMBER} conflicts with its base ${BASE_BRANCH} and has no record of being prepared for its head; prepare it again"
  emit true not_prepared "PR #${PR_NUMBER} has no readable record of being prepared for merge (its base is now ${BASE_BRANCH}); prepare it again"
fi

if [ "${MERGEABLE}" = "CONFLICTING" ] && [ "${PREPARED_HEAD}" != "${PR_HEAD}" ] && [ "${DRY_RUN}" != "true" ]; then
  STALE="${PREPARED_HEAD:0:7}"
  PREPARED_HEAD=""
  PREPARED_BASE=""
  emit true conflict "PR #${PR_NUMBER} conflicts with its base ${BASE_BRANCH}, and its record is for ${STALE}, not its head ${PR_HEAD:0:7}; prepare it again"
fi
emit false "" "PR #${PR_NUMBER} was prepared at ${PREPARED_HEAD:0:7} against ${BASE_BRANCH} ${PREPARED_BASE:0:7}." "${EVIDENCE}"

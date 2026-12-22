#!/usr/bin/env bash
# squash-merge.sh — last step of verify-and-merge (#3407): squash-merges the verified PR.
# Env vars: PR_NUMBER, HEAD_SHA, BASE_BRANCH, LINKED_ISSUES (space-separated numbers),
# DRY_RUN (print the planned commit message only), CLOSE_POLL_INTERVAL (default 15 s)
# and CLOSE_POLL_LIMIT (default 12 polls) for the issue-closing wait; CLOSE_VIEW_FAIL_LIMIT
# (default 3) is how many polling rounds in a row may fail to read an issue before it gives up.
# REVIEW_WITHHELD (check-pr-ready's review_withheld) and SIGNED_OFF_SHA (record-gate-answer's
# signed_off_sha): a PR whose review was withheld is refused unless a person signed it off at the
# gate (#3846). An unset REVIEW_WITHHELD is false: the run's workflow definition is older than it.
# Only a merge into the repo's default branch waits, because GitHub closes the linked issues
# after one. For any other base nothing in GitHub will, so each issue is read once and those
# still open are closed straight away (#3812). When the default branch can't be read, it waits.
# Every gh call passes --repo, resolved once up front: the worktree can be removed under
# the run once the PR merges, and gh would then fail to find the repo from the cwd (#3414).
#
# The commit subject is "<title> (#PR)"; the body is the PR's Summary section minus
# sentences naming a local path (a /Users/ or /home/ directory, a .git/worktrees/ path or
# a PLAN.md path, #3422) and HTML comments (the summary-head marker, #3471), a Closes line per linked issue and the commits' Co-Authored-By
# and Claude-Session trailers, deduplicated. Since #3708 `conductor pipeline commit-message`
# (conductor-core's pipeline::commit_message, conductor 0.29.0 or later) builds both from the
# PR JSON this script reads; when it can't (an older conductor), nothing is merged.
# --match-head-commit means a push after verification is never merged. Just before the
# merge it reads the head's required checks again (lib-pr-checks.sh) and refuses when one is
# failing, cancelled or still running, so checks that registered late are never merged
# untested (#3642). The contexts the base branch's rules require count too: one not registered
# on the head yet is pending (add_unregistered_required, #4269). An empty list merges with a
# warning: the repo may have no required checks or no CI, and
# check-pr-ready has already waited for them to register.
# ON_REFUSED (refuse or report, default refuse; #4269): with report (merge-prepared), required
# checks still pending at that read, or a merge GitHub refuses because "the base branch policy
# prohibits the merge", don't refuse: it emits the marker merge_refused and exits 0 with nothing
# merged, so that merge-prepared can wait for the checks and retry the merge once. A failing
# check still refuses, and any other merge failure still fails. The branch is
# not deleted (it is checked out by this worktree), and neither is the worktree: the
# run is executing in it, so the cleanup command is printed instead (only while the
# worktree is still there).
set -euo pipefail

START_DIR="${PWD}"

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

# A deliberate refusal: the PR is left as it is. The `FLOW_STOP:` marker (as the last stderr
# line, with a non-zero exit) makes the engine end the run `stopped`, with this reason, instead
# of failed (#3747; older conductors read the `conductor-stop:` form). Both helpers
# flatten their message to one line, so embedded command output can neither push the marker off
# the last line nor put a line of its own that starts with it.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# An error (a failed gh/git call, a bad input): no marker, so the run still shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{7,40}$ ]] || fail "no valid head SHA"
REVIEW_WITHHELD="${REVIEW_WITHHELD-false}"
case "${REVIEW_WITHHELD}" in
  true|false) ;;
  *) fail "REVIEW_WITHHELD must be true or false, got '${REVIEW_WITHHELD}'; nothing was merged" ;;
esac
# The refusal must not contain "a person must approve": the queue reads that as a request for
# `queue approve`.
if [ "${REVIEW_WITHHELD}" = "true" ] && ! [[ "${SIGNED_OFF_SHA:-}" =~ ^[0-9a-f]{40}$ ]]; then
  refuse "the review was withheld because the PR changes the review pipeline, and no sign-off at the gate is recorded; run verify-and-merge again to be asked"
fi
for v in BASE_BRANCH LINKED_ISSUES DRY_RUN ON_REFUSED; do
  case "${!v:-}" in *"{{"*) eval "${v}=''" ;; esac
done
ON_REFUSED="${ON_REFUSED:-refuse}"
case "${ON_REFUSED}" in
  refuse|report) ;;
  *) fail "ON_REFUSED must be refuse or report, got '${ON_REFUSED}'; nothing was merged" ;;
esac
# merge_refused REASON — with ON_REFUSED=report, the merge didn't happen but may once the checks
# finish: emit merge_refused and exit 0. Otherwise returns, and the caller refuses or fails.
merge_refused() {
  [ "${ON_REFUSED}" = "report" ] || return 0
  echo "Not merged yet: $1" >&2
  jq -n --arg c "not merged yet: $1; waiting for the required checks and retrying the merge once" \
    '{markers: ["merge_refused"], context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}
ISSUES="${LINKED_ISSUES:-}"

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "could not resolve the repository"

PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${OWNER_REPO}" --json title,body,state,headRefOid,baseRefName,commits) \
  || fail "could not read PR #${PR_NUMBER}"

# A resume after gh pr merge succeeded finds the PR MERGED at the verified head: skip
# the merge and go on to the issue closing.
ALREADY_MERGED=""
if [ "${DRY_RUN:-}" != "true" ]; then
  STATE=$(echo "${PR}" | jq -r '.state')
  [ "$(echo "${PR}" | jq -r '.headRefOid')" = "${HEAD_SHA}" ] \
    || refuse "PR #${PR_NUMBER} head changed since verification; re-run verify-and-merge"
  case "${STATE}" in
    OPEN) ;;
    MERGED) ALREADY_MERGED=1; echo "PR #${PR_NUMBER} is already merged at ${HEAD_SHA:0:7}; resuming after the merge." >&2 ;;
    *) refuse "PR #${PR_NUMBER} is no longer open" ;;
  esac
fi

# The "## Summary" section pr-body.sh writes, else the first paragraph. update-pr-summary.sh
# refreshes it before this step when review or hand fixes changed the code (#3471).
BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/squash_body.XXXXXX")
PR_FILE=$(mktemp "${TMPDIR:-/tmp}/squash_pr.XXXXXX")
trap 'rm -f "${BODY_FILE}" "${BODY_FILE}.merge_err" "${PR_FILE}"' EXIT
printf '%s\n' "${PR}" > "${PR_FILE}"
if ! pipeline_conductor pipeline commit-message --pr-json "${PR_FILE}" \
     --pr-number "${PR_NUMBER}" --issues="${ISSUES}" --format json; then
  if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
    fail "could not create a temp file for the commit message"
  elif pipeline_conductor_unavailable; then
    fail "\`${PC_CMD_TEXT}\` has no \`pipeline commit-message\` (conductor older than 0.29.0); run ./install-cli.sh"
  fi
  fail "could not build the commit message for PR #${PR_NUMBER} (exit ${PC_RC}): $(printf '%s' "${PC_ERR}" | tail -n 3)"
fi
SUBJECT=$(printf '%s' "${PC_OUT}" | jq -r '.subject') \
  && printf '%s' "${PC_OUT}" | jq -j '.body' > "${BODY_FILE}" \
  && [ -n "${SUBJECT}" ] && [ "${SUBJECT}" != "null" ] \
  || fail "could not read the commit message for PR #${PR_NUMBER}"

if [ "${DRY_RUN:-}" = "true" ]; then
  echo "[dry run] would squash-merge PR #${PR_NUMBER} at ${HEAD_SHA} with:"
  echo "Subject: ${SUBJECT}"
  echo "Body:"
  cat "${BODY_FILE}"
  exit 0
fi

# Whether GitHub may close the linked issues itself: it does so only after a merge into the
# default branch. Read before the merge, after which the worktree can disappear.
CLOSE_NOW=""
if [ -n "${ISSUES}" ]; then
  PR_BASE=$(echo "${PR}" | jq -r '.baseRefName // ""')
  DEFAULT_BRANCH=$(gh_retry gh repo view "${OWNER_REPO}" --json defaultBranchRef -q .defaultBranchRef.name) || DEFAULT_BRANCH=""
  if [ -z "${DEFAULT_BRANCH}" ] || [ -z "${PR_BASE}" ]; then
    echo "Warning: could not tell whether PR #${PR_NUMBER} merges into the default branch; waiting for its linked issues to close." >&2
  elif [ "${PR_BASE}" != "${DEFAULT_BRANCH}" ]; then
    CLOSE_NOW=1
  fi
fi

if [ -z "${ALREADY_MERGED}" ]; then
  # The head's required checks must be green (skipped counts as passed).
  read_required_checks "${PR_NUMBER}" "${OWNER_REPO}" || fail "${CHECKS_ERROR}"
  add_unregistered_required "$(echo "${PR}" | jq -r '.baseRefName // ""')" "${OWNER_REPO}"
  FAILING=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket == "fail" or .bucket == "cancel") | .name] | join(", ")')
  [ -z "${FAILING}" ] || refuse "required check failing on ${HEAD_SHA:0:7}: ${FAILING}"
  PENDING=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket == "pending") | .name] | join(", ")')
  if [ -n "${PENDING}" ]; then
    merge_refused "required checks not green on ${HEAD_SHA:0:7}: ${PENDING}"
    refuse "required checks not green on ${HEAD_SHA:0:7}: ${PENDING}; resume after CI passes"
  fi
  if [ "$(printf '%s' "${CHECKS}" | jq 'length')" -eq 0 ]; then
    echo "Warning: ${CHECKS_EMPTY_REASON:-no required checks reported} for PR #${PR_NUMBER}; merging." >&2
  fi
  # The commit message lands on the base branch: check it like any other post (#4176).
  { printf '%s\n\n' "${SUBJECT}"; cat "${BODY_FILE}"; } > "${BODY_FILE}.check" \
    || fail "could not write the commit message to check"
  if ! check_text_before_post "${OWNER_REPO}" "${BODY_FILE}.check"; then
    rm -f "${BODY_FILE}.check"
    refuse "the squash commit message names a private registered repo (${CHECK_TEXT_MATCHES}); reword the PR title or description (docs/private-names.md) and resume"
  fi
  rm -f "${BODY_FILE}.check"
  MERGE_ERR="${BODY_FILE}.merge_err"
  MERGE_RC=0
  gh_retry gh pr merge "${PR_NUMBER}" --repo "${OWNER_REPO}" --squash --match-head-commit "${HEAD_SHA}" \
    --subject "${SUBJECT}" --body-file "${BODY_FILE}" >/dev/null 2>"${MERGE_ERR}" || MERGE_RC=$?
  MERGE_ERR_TEXT=$(cat "${MERGE_ERR}" 2>/dev/null || true)
  rm -f "${MERGE_ERR}"
  [ -z "${MERGE_ERR_TEXT}" ] || printf '%s\n' "${MERGE_ERR_TEXT}" >&2
  if [ "${MERGE_RC}" -ne 0 ]; then
    if grep -qi 'base branch policy prohibits the merge' <<< "${MERGE_ERR_TEXT}"; then
      merge_refused "GitHub refused the merge of ${HEAD_SHA:0:7}: the base branch policy prohibits the merge"
    fi
    fail "gh pr merge failed for PR #${PR_NUMBER}"
  fi
fi

MERGED=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${OWNER_REPO}" --json state,mergeCommit) || fail "could not re-read PR #${PR_NUMBER}"
[ "$(echo "${MERGED}" | jq -r '.state')" = "MERGED" ] || fail "PR #${PR_NUMBER} is not MERGED after gh pr merge"
MERGE_SHA=$(echo "${MERGED}" | jq -r '.mergeCommit.oid // ""')

# GitHub closes the linked issues after a merge into the default branch: give it time, then
# close any left open. After a merge into another branch it doesn't, so read each issue once and
# close the open ones now. A repo's close-linked-issues.yml can run alongside: it skips a closed
# issue, and so do this loop and `gh issue close` (no second comment).
CLOSED_BY_HAND=""
if [ -n "${ISSUES}" ]; then
  interval="${CLOSE_POLL_INTERVAL:-15}"
  limit="${CLOSE_POLL_LIMIT:-12}"
  [ -z "${CLOSE_NOW}" ] || limit=1
  view_fail_limit="${CLOSE_VIEW_FAIL_LIMIT:-3}"
  open_issues="${ISSUES}"
  i=0
  fail_rounds=0
  while [ -n "${open_issues}" ] && [ "${i}" -lt "${limit}" ]; do
    still=""
    round_failed=""
    for n in ${open_issues}; do
      if st=$(gh_retry gh issue view "${n}" --repo "${OWNER_REPO}" --json state -q .state); then
        [ "${st}" = "CLOSED" ] || still="${still} ${n}"
      else
        round_failed=1
        still="${still} ${n}"
      fi
    done
    open_issues=$(echo "${still}" | xargs)
    i=$((i + 1))
    if [ -n "${round_failed}" ]; then
      fail_rounds=$((fail_rounds + 1))
    else
      fail_rounds=0
    fi
    if [ "${fail_rounds}" -ge "${view_fail_limit}" ] && [ -n "${open_issues}" ]; then
      echo "Warning: could not read issue state from GitHub (${fail_rounds} failed polls in a row); stopped waiting." >&2
      break
    fi
    [ -z "${open_issues}" ] || [ "${i}" -ge "${limit}" ] || sleep "${interval}"
  done
  for n in ${open_issues}; do
    if gh_retry gh issue close "${n}" --repo "${OWNER_REPO}" --comment "Closed by #${PR_NUMBER} (squash-merged by verify-and-merge)." >/dev/null; then
      CLOSED_BY_HAND="${CLOSED_BY_HAND} #${n}"
    else
      echo "Warning: could not close issue #${n}; close it by hand." >&2
    fi
  done
fi

echo "Squash-merged PR #${PR_NUMBER} into ${BASE_BRANCH:-the base branch} as ${MERGE_SHA:-<unknown>}."
[ -z "${CLOSED_BY_HAND}" ] || echo "Closed by hand (the merge did not close them):${CLOSED_BY_HAND}."
if [ -d "${START_DIR}" ]; then
  echo "The worktree is still here; remove it with: conductor worktree cleanup (or conductor worktree delete)."
else
  echo "The worktree (${START_DIR}) is already removed; nothing to clean up."
fi
jq -n --arg n "${PR_NUMBER}" --arg sha "${MERGE_SHA}" '{markers: ["merged"], context: "Squash-merged PR #\($n) as \($sha[0:7])."}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

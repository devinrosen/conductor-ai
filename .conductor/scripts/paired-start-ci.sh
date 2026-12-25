#!/usr/bin/env bash
# paired-start-ci.sh — `paired-start`'s ninth step (#4389): waits for the PR's CI with the script
# verify-and-merge uses (wait-for-pr-checks, ON_FAIL=report). Green: no marker. A failing required
# check: the marker ci_failed, and the brief the paired-start-fix-ci agent reads, with each failing
# check and the end of its failed log (`gh run view --log-failed`). The agent has PAIRED_FIX_ROUNDS
# rounds (default 2): the failure after the last one refuses, naming the PR, for a person. The
# failures are counted in paired-start-ci-failures in the worktree's git directory, removed when CI
# is green. The wait's own refusals (a PR head that isn't the local one, unreadable checks) pass
# through as they are. Not in the pipeline base.
#
# Env: PR_NUMBER, HOST_REPO, LINKS (paired_links), DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run),
#      PAIRED_LOG_LINES (the lines of each failed job's log, default 300), PAIRED_FIX_ROUNDS.
# Emits: paired_ci_brief (the brief's path) on a failure.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

PR_NUMBER=$(paired_clean PR_NUMBER)
HOST_REPO=$(paired_clean HOST_REPO)
LINKS=$(paired_clean LINKS)
LOG_LINES=$(paired_clean PAIRED_LOG_LINES)
[[ "${LOG_LINES}" =~ ^[0-9]+$ ]] || LOG_LINES=300
FIX_ROUNDS=$(paired_clean PAIRED_FIX_ROUNDS)
[[ "${FIX_ROUNDS}" =~ ^[0-9]+$ ]] || FIX_ROUNDS=2

if paired_dry_run; then
  paired_emit "[dry run] no CI to wait for."
  exit 0
fi
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || paired_fail "no PR number; paired-start-pr exports it"
[ -n "${HOST_REPO}" ] || paired_fail "no host repository; paired-start-check exports it"
ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
GIT_DIR_WT=$(git rev-parse --absolute-git-dir) || paired_fail "not in a git worktree"
BRIEF="${GIT_DIR_WT}/paired-start-ci-brief.md"
FAILURES="${GIT_DIR_WT}/paired-start-ci-failures"

WAIT_SCRIPT=$(lib_path wait-for-pr-checks) || exit 1
# Its stderr goes through, so its FLOW_STOP line is the last one.
WAITED=$(DRY_RUN=false PR_NUMBER="${PR_NUMBER}" REQUIRED_CHECKS="" ON_FAIL=report lib_run "${WAIT_SCRIPT}") || exit 1
WAITED=$(awk '/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }' <<< "${WAITED}")
FAILED=$(jq -r 'if (.markers | type) != "array" then error("no markers") else (.markers | index("checks_failed")) != null end' \
  <<< "${WAITED:-null}" 2>/dev/null) || paired_fail "could not read the result of the wait for PR #${PR_NUMBER}'s checks"
WHAT=$(jq -r '.context // ""' <<< "${WAITED}")
if [ "${FAILED}" != "true" ]; then
  rm -f "${FAILURES}"
  paired_emit "PR #${PR_NUMBER}'s CI is green: ${WHAT}"
  exit 0
fi
FAILED_BEFORE=0
[ ! -f "${FAILURES}" ] || FAILED_BEFORE=$(cat "${FAILURES}")
[[ "${FAILED_BEFORE}" =~ ^[0-9]+$ ]] || FAILED_BEFORE=0
printf '%s\n' "$((FAILED_BEFORE + 1))" > "${FAILURES}"
if [ "${FAILED_BEFORE}" -ge "${FIX_ROUNDS}" ]; then
  paired_refuse "PR #${PR_NUMBER}'s CI still fails after ${FIX_ROUNDS} fix rounds: ${WHAT}. Fix it on the PR's branch (commit in this worktree, don't push) and resume from paired-start-pr, which pushes it and waits for CI again"
fi

# The failing checks and their logs.
{
  echo "# CI failed on PR #${PR_NUMBER}"
  echo
  echo "${WHAT}"
  echo
  if CHECKS=$(gh_retry gh pr checks "${PR_NUMBER}" --repo "${HOST_REPO}" --json name,bucket,link < /dev/null 2>/dev/null) \
     || [ -n "${CHECKS}" ]; then
    failing=$(jq -r '.[] | select(.bucket == "fail" or .bucket == "cancel") | [.name, (.link // "")] | @tsv' <<< "${CHECKS}" 2>/dev/null)
  else
    failing=""
  fi
  if [ -z "${failing}" ]; then
    echo "(The failing checks couldn't be read; find them with \`gh pr checks ${PR_NUMBER} --json name,state,link\`.)"
  fi
  seen=""
  while IFS=$'\t' read -r name link; do
    [ -n "${name}" ] || continue
    echo "## ${name}"
    echo
    run=$(sed -n -E 's#.*/actions/runs/([0-9]+).*#\1#p' <<< "${link}")
    if [ -z "${run}" ]; then
      echo "(No Actions run in its link: ${link:-none}.)"
    elif case " ${seen} " in *" ${run} "*) true ;; *) false ;; esac; then
      echo "(Its log is with run ${run} above.)"
    elif log=$(gh_retry gh run view "${run}" --repo "${HOST_REPO}" --log-failed < /dev/null 2>/dev/null); then
      seen+=" ${run}"
      echo '```text'
      tail -n "${LOG_LINES}" <<< "${log}"
      echo '```'
    else
      echo "(Could not read the failed log of run ${run}: gh run view ${run} --log-failed.)"
    fi
    echo
  done <<< "${failing}"
  echo "## The blocked-by links"
  echo
  echo "${LINKS:-(None were read.)}"
} > "${BRIEF}" || paired_fail "could not write ${BRIEF}"

paired_emit "PR #${PR_NUMBER}'s CI failed: ${WHAT}. The fix agent's brief is ${BRIEF}." \
  --arg paired_ci_brief "${BRIEF}" --argjson markers '["ci_failed"]'

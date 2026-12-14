#!/usr/bin/env bash
# sync-base.sh — verify-and-merge, between the gate and the merge: brings in a base that moved
# while a person was being asked (#3855). The milestone queue lets other PRs merge during that
# wait, so the branch may no longer contain its base.
#
# Does nothing, and emits head_sha as it is, unless a person was asked (ASKED) or the recheck
# after iterate-pr left a moved base for later (BASE_DEFERRED). Without a gate nothing else
# merged since check-pr-ready looked.
#
# The verification and the answer are for HEAD_SHA. They still cover the PR when all that was
# added since is merges of the base. Any other commit refuses, and so does a rebased head: run
# verify-and-merge again, which verifies the new head and asks again.
#
# Env vars: HEAD_SHA (the verified head, from check-pr-ready), PR_NUMBER, BASE_BRANCH,
# ASKED (merge-gate's asked_person) and BASE_DEFERRED (check-pr-ready's base_deferred), each
# true or false, DRY_RUN.
#
# Emits head_sha, and at most one of
#   base_synced     the base was merged without conflicts, here or by someone else: its checks
#                   have to pass before the merge
#   base_conflicts  the merge needs, or has, hand-made changes: it is reviewed and verified
#                   again. With base_unresolved too when there is no merge commit yet, so an
#                   agent has to make it.
# Safe to run twice: a merge that an interrupted run already made or pushed is found again.
#
# No refusal here may contain "a person must approve": the queue reads that as a sign-off
# request.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)"
# shellcheck source=lib-base-merge.sh
source "$(lib_path lib-base-merge.sh)"

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
case "${BASE_BRANCH:-}" in "" | *"{{"*) fail "no base branch" ;; esac
case "${ASKED:-}" in true | false) ;; *) fail "ASKED must be true or false, got '${ASKED:-}'" ;; esac
case "${BASE_DEFERRED:-}" in true | false) ;; *) fail "BASE_DEFERRED must be true or false, got '${BASE_DEFERRED:-}'" ;; esac

# emit MARKERS(JSON array) SHA CONTEXT
emit() {
  jq -n --argjson markers "$1" --arg sha "$2" --arg ctx "$3" \
    '{markers: $markers, context: $ctx, head_sha: $sha}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

if [ "${ASKED}" = "false" ] && [ "${BASE_DEFERRED}" = "false" ]; then
  emit '[]' "${HEAD_SHA}" "Nobody was asked, so ${BASE_BRANCH} was checked already."
fi
if [ "${DRY_RUN:-}" = "true" ]; then
  emit '[]' "${HEAD_SHA}" "dry run: would merge origin/${BASE_BRANCH} into the branch if it moved"
fi

PR=$(gh_retry gh pr view "${PR_NUMBER}" --json state,headRefName,headRefOid) \
  || fail "could not read PR #${PR_NUMBER}"
PR_HEAD=$(printf '%s' "${PR}" | jq -r '.headRefOid')
HEAD_BRANCH=$(printf '%s' "${PR}" | jq -r '.headRefName')
case "$(printf '%s' "${PR}" | jq -r '.state')" in
  OPEN) ;;
  # An earlier attempt merged it, and squash-merge finishes that.
  MERGED) emit '[]' "${PR_HEAD}" "PR #${PR_NUMBER} is already merged." ;;
  *) refuse "PR #${PR_NUMBER} is no longer open" ;;
esac

[ -z "$(git status --porcelain)" ] \
  || refuse "the worktree has uncommitted changes, so ${BASE_BRANCH} can't be merged into the branch"

FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
  || fail "could not fetch origin/${BASE_BRANCH}: ${FETCH_ERR}"

# Bring the checkout to the PR's head. It is behind when somebody pushed to the PR, and ahead
# when an interrupted run made the base merge but didn't push it.
LOCAL=$(git rev-parse HEAD)
if [ "${LOCAL}" != "${PR_HEAD}" ]; then
  if ! git cat-file -e "${PR_HEAD}^{commit}" 2>/dev/null; then
    FETCH_ERR=$(git fetch --quiet origin "${HEAD_BRANCH}" 2>&1) \
      || fail "could not fetch origin/${HEAD_BRANCH}: ${FETCH_ERR}"
  fi
  if git merge-base --is-ancestor "${LOCAL}" "${PR_HEAD}" 2>/dev/null; then
    FF_ERR=$(git merge --quiet --ff-only "${PR_HEAD}" 2>&1) \
      || fail "could not update the branch to the PR head ${PR_HEAD:0:7}: ${FF_ERR}"
  elif ! git merge-base --is-ancestor "${PR_HEAD}" "${LOCAL}" 2>/dev/null; then
    refuse "PR #${PR_NUMBER} was rebased or force-pushed since it was verified at ${HEAD_SHA:0:7}; run verify-and-merge again to verify it and ask again"
  fi
fi
HEAD=$(git rev-parse HEAD)

EDITED=""
if [ "${HEAD}" != "${HEAD_SHA}" ]; then
  rc=0
  base_merges_since "${HEAD_SHA}" "${HEAD}" "${BASE_BRANCH}" || rc=$?
  case "${rc}" in
    0) ;;
    1)
      # Not the base's own commits, and no more than a few: this is a one-line reason.
      NEW=$(git rev-list "${HEAD_SHA}..${HEAD}" "^origin/${BASE_BRANCH}" | cut -c1-7 | head -5 | paste -sd, - | sed 's/,/, /g')
      refuse "PR #${PR_NUMBER} has new commits since the answer (${NEW}); run verify-and-merge again to verify them and ask again" ;;
    2) refuse "PR #${PR_NUMBER} was rebased or force-pushed since it was verified at ${HEAD_SHA:0:7}; run verify-and-merge again to verify it and ask again" ;;
    *) fail "could not list commits ${HEAD_SHA:0:7}..${HEAD:0:7}: ${BASE_MERGE_ERROR}" ;;
  esac
  # A merge commit can hold edits that neither side has.
  for c in ${BASE_MERGES}; do
    is_clean_base_merge "${c}" || EDITED="${EDITED}${EDITED:+, }${c:0:7}"
  done
fi

CONFLICT=""
if ! git merge-base --is-ancestor "origin/${BASE_BRANCH}" HEAD; then
  if ! MERGE_OUT=$(git merge --no-edit "origin/${BASE_BRANCH}" 2>&1); then
    # Unmerged paths mean a real conflict; anything else keeps git's own message.
    CONFLICT=$(git diff --name-only --diff-filter=U | head -20 | paste -sd, - | sed 's/,/, /g')
    git merge --abort >/dev/null 2>&1 || true
    [ -n "${CONFLICT}" ] \
      || fail "merging origin/${BASE_BRANCH} failed: $(printf '%s' "${MERGE_OUT}" | tr '\n' ' ' | head -c 300)"
  fi
fi
HEAD=$(git rev-parse HEAD)
if [ "${HEAD}" != "${PR_HEAD}" ]; then
  PUSH_OUT=$(git_push_retry origin "HEAD:refs/heads/${HEAD_BRANCH}") \
    || fail "merged ${BASE_BRANCH} into the branch but the push failed: ${PUSH_OUT}"
fi

if [ -n "${CONFLICT}" ]; then
  emit '["base_conflicts", "base_unresolved"]' "${HEAD}" \
    "${BASE_BRANCH} moved while the merge waited, and conflicts with the branch in: ${CONFLICT}"
elif [ -n "${EDITED}" ]; then
  emit '["base_conflicts"]' "${HEAD}" \
    "${BASE_BRANCH} was merged into the branch with changes made by hand (${EDITED}); reviewing and verifying ${HEAD:0:7} again"
elif [ "${HEAD}" != "${HEAD_SHA}" ]; then
  emit '["base_synced"]' "${HEAD}" \
    "${BASE_BRANCH} was merged into the branch without conflicts (new head ${HEAD:0:7}); waiting for its checks"
fi
emit '[]' "${HEAD}" "The branch still contains ${BASE_BRANCH}."

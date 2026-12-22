#!/usr/bin/env bash
# sync-base.sh — merge-prepared's (before #4216 verify-and-merge's, between the gate and the
# merge): brings in a base that moved while a person was being asked (#3855), or since the PR was
# prepared. The milestone queue lets other PRs merge during that wait, so the branch may no
# longer contain its base.
#
# Does nothing, and emits head_sha as it is, unless a person was asked (ASKED) or the recheck
# after iterate-pr left a moved base for later (BASE_DEFERRED). Without a gate nothing else
# merged since check-pr-ready looked.
#
# The verification and the answer are for HEAD_SHA. They still cover the PR when all that was
# added since is merges of the base. Any other commit refuses, and so does a rebased head or one
# that no longer contains HEAD_SHA (commits were force-pushed away): run verify-and-merge again,
# which verifies the new head and asks again.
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
# With either, synced_from is HEAD_SHA, the verified head before the merge (#3980): merge-prepared's
# merged-base-suites step runs the [[test_when]] suites that the merge touches on the new head
# before squash-merge.
# Safe to run twice: a merge that an interrupted run already made or pushed is found again.
#
# PREPARE_AGAIN (true or false, unset is false; #4216) is merge-prepared's mode. Nothing here is
# resolved or reviewed after the gate any more: whatever would need it emits the marker
# prepare_again, with reason and files, and exits 0, so the run ends without a merge and the PR
# goes back to prepare-merge.
#   reason conflict    the base conflicts with the branch (files: the conflicting files; the
#                      merge is aborted and nothing new is pushed), or a merge of the base on the
#                      branch holds changes made by hand (files: those changes)
#   reason head_moved  the PR has new commits that aren't merges of the base, or it was rebased
#                      or force-pushed since HEAD_SHA
# No change and a clean merge emit [] and base_synced as without it, and so does a merged PR.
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
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
case "${BASE_BRANCH:-}" in "" | *"{{"*) fail "no base branch" ;; esac
case "${ASKED:-}" in true | false) ;; *) fail "ASKED must be true or false, got '${ASKED:-}'" ;; esac
case "${BASE_DEFERRED:-}" in true | false) ;; *) fail "BASE_DEFERRED must be true or false, got '${BASE_DEFERRED:-}'" ;; esac
PREPARE_AGAIN="${PREPARE_AGAIN:-false}"
case "${PREPARE_AGAIN}" in *"{{"*) PREPARE_AGAIN=false ;; esac
case "${PREPARE_AGAIN}" in true | false) ;; *) fail "PREPARE_AGAIN must be true or false, got '${PREPARE_AGAIN}'" ;; esac

# emit MARKERS(JSON array) SHA CONTEXT: adds synced_from (HEAD_SHA) with base_synced or
# base_conflicts.
emit() {
  jq -n --argjson markers "$1" --arg sha "$2" --arg ctx "$3" --arg from "${HEAD_SHA}" \
    '{markers: $markers, context: $ctx, head_sha: $sha}
     + (if ($markers | any(. == "base_synced" or . == "base_conflicts")) then {synced_from: $from} else {} end)' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

# prepare_again REASON FILES CONTEXT — with PREPARE_AGAIN, the PR has to be prepared again.
prepare_again() {
  jq -n --arg r "$1" --arg f "$2" --arg ctx "$3" --arg sha "${HEAD_SHA}" \
    '{markers: ["prepare_again"], context: $ctx, head_sha: $sha, prepare_again: "true", reason: $r, files: $f}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}
# head_moved REASON — refuses, or with PREPARE_AGAIN emits prepare_again with reason head_moved.
head_moved() {
  [ "${PREPARE_AGAIN}" = "true" ] || refuse "$1"
  prepare_again head_moved "" "$1"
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
STATE=$(printf '%s' "${PR}" | jq -r '.state')
case "${STATE}" in
  OPEN | MERGED) ;;
  *) refuse "PR #${PR_NUMBER} is no longer open" ;;
esac
REDO="run verify-and-merge again to verify it and ask again"
[ "${PREPARE_AGAIN}" = "false" ] || REDO="prepare it again"
REWRITTEN="PR #${PR_NUMBER} was rebased or force-pushed since it was verified at ${HEAD_SHA:0:7}; ${REDO}"

has_pr_head() { git cat-file -e "${PR_HEAD}^{commit}" 2>/dev/null; }

# Somebody merged it while the run waited. squash-merge finishes the job only for the head it
# is given, so pass on the merged one only when the answer covers it: merges of the base that
# git can redo by itself. Otherwise squash-merge sees another head and refuses.
if [ "${STATE}" = "MERGED" ]; then
  MERGED_HEAD="${HEAD_SHA}"
  if [ "${PR_HEAD}" != "${HEAD_SHA}" ]; then
    FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
      || fail "could not fetch origin/${BASE_BRANCH}: ${FETCH_ERR}"
    # GitHub may have deleted the branch by now.
    has_pr_head || git fetch --quiet origin "${HEAD_BRANCH}" >/dev/null 2>&1 || true
    if has_pr_head; then
      rc=0
      base_merges_since "${HEAD_SHA}" "${PR_HEAD}" "${BASE_BRANCH}" || rc=$?
      [ "${rc}" -ne 3 ] || fail "could not list commits ${HEAD_SHA:0:7}..${PR_HEAD:0:7}: ${BASE_MERGE_ERROR}"
      if [ "${rc}" -eq 0 ]; then
        MERGED_HEAD="${PR_HEAD}"
        for c in ${BASE_MERGES}; do
          is_clean_base_merge "${c}" || MERGED_HEAD="${HEAD_SHA}"
        done
      fi
    fi
  fi
  emit '[]' "${MERGED_HEAD}" "PR #${PR_NUMBER} is already merged."
fi

[ -z "$(git status --porcelain)" ] \
  || refuse "the worktree has uncommitted changes, so ${BASE_BRANCH} can't be merged into the branch: $(dirty_files)"

FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
  || fail "could not fetch origin/${BASE_BRANCH}: ${FETCH_ERR}"
if ! has_pr_head; then
  FETCH_ERR=$(git fetch --quiet origin "${HEAD_BRANCH}" 2>&1) \
    || fail "could not fetch origin/${HEAD_BRANCH}: ${FETCH_ERR}"
fi
# The PR has to still hold everything that was verified. Without this, commits that were
# force-pushed away would be taken from the checkout and pushed back.
rc=0
is_ancestor "${HEAD_SHA}" "${PR_HEAD}" || rc=$?
case "${rc}" in
  0) ;;
  1) head_moved "${REWRITTEN}" ;;
  *) fail "could not compare ${HEAD_SHA:0:7} with the PR head ${PR_HEAD:0:7}: ${BASE_MERGE_ERROR}" ;;
esac

# Bring the checkout to the PR's head. It is behind when somebody pushed to the PR, and ahead
# when an interrupted run made the base merge but didn't push it.
LOCAL=$(git rev-parse HEAD)
if [ "${LOCAL}" != "${PR_HEAD}" ]; then
  if git merge-base --is-ancestor "${LOCAL}" "${PR_HEAD}" 2>/dev/null; then
    FF_ERR=$(git merge --quiet --ff-only "${PR_HEAD}" 2>&1) \
      || fail "could not update the branch to the PR head ${PR_HEAD:0:7}: ${FF_ERR}"
  elif ! git merge-base --is-ancestor "${PR_HEAD}" "${LOCAL}" 2>/dev/null; then
    head_moved "${REWRITTEN}"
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
      NEW=$(git rev-list --max-count=5 "${HEAD_SHA}..${HEAD}" "^origin/${BASE_BRANCH}" | cut -c1-7 | paste -sd, - | sed 's/,/, /g')
      if [ "${PREPARE_AGAIN}" = "true" ]; then
        head_moved "PR #${PR_NUMBER} has new commits since it was prepared (${NEW}); prepare it again"
      fi
      refuse "PR #${PR_NUMBER} has new commits since the answer (${NEW}); run verify-and-merge again to verify them and ask again" ;;
    2) head_moved "${REWRITTEN}" ;;
    *) fail "could not list commits ${HEAD_SHA:0:7}..${HEAD:0:7}: ${BASE_MERGE_ERROR}" ;;
  esac
  # A merge commit can hold edits that neither side has.
  for c in ${BASE_MERGES}; do
    is_clean_base_merge "${c}" || EDITED="${EDITED}${EDITED:+, }${c:0:7}"
  done
  # Nothing after the gate reviews a hand-made change: prepare checks it again.
  if [ -n "${EDITED}" ] && [ "${PREPARE_AGAIN}" = "true" ]; then
    HAND=""
    for c in ${BASE_MERGES}; do
      if hand_changed_files "${c}"; then
        HAND="${HAND}${HAND:+$'\n'}${HAND_CHANGED_FILES}"
      fi
    done
    HAND=$(printf '%s\n' "${HAND}" | awk 'NF && !seen[$0]++' | awk 'NR <= 20' | paste -sd, - | sed 's/,/, /g')
    prepare_again conflict "${HAND}" \
      "${BASE_BRANCH} was merged into the branch with changes made by hand (${EDITED}); prepare it again"
  fi
fi

CONFLICT=""
if ! git merge-base --is-ancestor "origin/${BASE_BRANCH}" HEAD; then
  if ! MERGE_OUT=$(git merge --no-edit "origin/${BASE_BRANCH}" 2>&1); then
    # Unmerged paths mean a real conflict; anything else keeps git's own message.
    CONFLICT=$(git diff --name-only --diff-filter=U | awk 'NR <= 20' | paste -sd, - | sed 's/,/, /g')
    git merge --abort >/dev/null 2>&1 || true
    [ -n "${CONFLICT}" ] \
      || fail "merging origin/${BASE_BRANCH} failed: $(printf '%s' "${MERGE_OUT}" | tr '\n' ' ' | head -c 300)"
  fi
fi
# A conflict goes back to prepare, which resolves and reviews it: push nothing new here.
if [ -n "${CONFLICT}" ] && [ "${PREPARE_AGAIN}" = "true" ]; then
  prepare_again conflict "${CONFLICT}" \
    "${BASE_BRANCH} moved since the PR was prepared, and conflicts with the branch in: ${CONFLICT}"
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

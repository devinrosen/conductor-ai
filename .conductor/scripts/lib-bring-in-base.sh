#!/usr/bin/env bash
# lib-bring-in-base.sh — merges the base into the PR's branch, for check-pr-ready.sh, when the merge
# check decides `bring_in_base` (#4126).
# Source it after lib-path.sh, lib-git-retry.sh, lib-base-merge.sh, lib-review-delivery.sh,
# lib-pr-facts.sh and lib-pr-ready.sh; it defines functions and runs nothing. The caller defines
# is_true, refuse and fail, and sets PR_HEAD, BASE_BRANCH and the step's inputs.
#
# bring_in_base
#   Always ends the script. What it does depends on the merge, which is the authority: GitHub's
#   report of a conflict can lag, and an old git can't tell before.
#   - The base is in the branch already, or left to merge-prepared (DEFER_BASE): nothing reviewed
#     the merges of it, so base_merged for the head as it is (#3452).
#   - It merges: the merge is pushed. With AUTO_REREVIEW=true base_merged, or checks_pending when
#     accepted findings still cover the new head (the decision's review is null, #3853). Otherwise
#     it refuses.
#   - It conflicts: the merge is aborted, so nothing is committed or pushed. With AUTO_REREVIEW=true
#     base_conflicts with conflict_files (at most 20): an agent resolves it and the resolution is
#     reviewed (#3869), since the reviewed commit when the decision has no review because accepted
#     findings covered a plain merge (#4655). Otherwise it refuses.
#
# rereview_scope
#   Prints the scope of the review that the decision names, as review-pr's input has it. Without one
#   it is `resolution`, which is what `[review] rereview_after_conflict` says (#4211), and an unknown
#   value there gives its error and status 1.
#
# find_merged_from
#   Sets MERGED_FROM to the head before the branch's first merge of the base, read from its history,
#   and leaves it as it is when there is none (#3980).
# Bash 3.2 compatible.

MERGED_FROM=""

rereview_scope() {
  local kind
  kind=$(decided '.review.kind // "resolution"')
  if [ "${kind}" = resolution ]; then review_rereview_after_conflict 2>&1; else printf '%s\n' "${kind}"; fi
}

# The first parent of the oldest merge of the base on the branch's own line.
find_merged_from() {
  local out line p rc from_base
  out=$(git rev-list --topo-order --first-parent --merges --parents "origin/${BASE_BRANCH}..HEAD" 2>&1) \
    || fail "could not list the merges of ${BASE_BRANCH} into the branch: ${out}"
  while read -r -a line; do
    [ "${#line[@]}" -ge 3 ] || continue
    from_base=1
    for p in "${line[@]:2}"; do
      rc=0
      is_ancestor "${p}" "origin/${BASE_BRANCH}" || rc=$?
      case "${rc}" in
        0) ;;
        1) from_base="" ;;
        *) fail "could not tell whether ${p:0:7} is on ${BASE_BRANCH}: ${BASE_MERGE_ERROR}" ;;
      esac
    done
    [ -z "${from_base}" ] || MERGED_FROM="${line[1]}"
  done <<<"${out}"
}

bring_in_base() {
  local out new
  if [ "$(fact '.base.kind // ""')" = contained ] || is_true "${DEFER_BASE}"; then
    emit base_merged "${PR_HEAD}" "$(decided '.reasons[0].text')"
    exit 0
  fi
  # The base's rules refuse here; a repo's own must not get a dry run to push.
  ! is_true "${DRY_RUN}" || refuse "branch does not contain origin/${BASE_BRANCH} (dry run: not merging it in)"
  if ! out=$(git merge --no-edit "origin/${BASE_BRANCH}" 2>&1); then _merge_failed "${out}"; fi
  git_push_retry origin HEAD >/dev/null || fail "merged ${BASE_BRANCH} into the branch but the push failed"
  new=$(git rev-parse HEAD)
  local merged="merged ${BASE_BRANCH} into the branch (new head ${new:0:7})"
  if [ "$(decided '.review == null')" = true ]; then
    # Only the new head's checks are missing. The recheck after them sees that the merge is plain.
    if is_true "${AUTO_REREVIEW}" && is_true "${WAIT_FOR_CHECKS}"; then
      emit checks_pending "${new}" "${merged}; the findings accepted at $(fact '.review.commit // "" | .[:7]') still cover it, waiting for its checks"
      exit 0
    fi
    refuse "${merged}; the accepted findings still cover it, so re-run verify-and-merge once its checks pass"
  fi
  is_true "${AUTO_REREVIEW}" \
    || refuse "${merged}; re-review with iterate-pr, then re-run verify-and-merge (or leave auto_rereview on)"
  emit base_merged "${new}" "${merged}; re-reviewing with iterate-pr"
  exit 0
}

# _merge_failed OUTPUT — aborts the merge and ends the script.
_merge_failed() {
  local conflicted files scope since then_review
  # Unmerged paths mean a real conflict; anything else (no git identity, a hook, unrelated
  # histories, a dirty index) keeps git's own message.
  conflicted=$(git ls-files -u | awk 'NR == 1') || conflicted=""
  files=$(git diff --name-only --diff-filter=U | awk 'NR <= 20' | paste -sd, - | sed 's/,/, /g') || files=""
  git merge --abort >/dev/null 2>&1 || true
  [ -n "${conflicted}" ] || fail "merging origin/${BASE_BRANCH} failed: $(printf '%s' "$1" | tr '\n' ' ' | head -c 300)"
  is_true "${AUTO_REREVIEW}" || refuse "branch conflicts with ${BASE_BRANCH}; run rebase-and-fix"
  scope=$(rereview_scope) || fail "${scope}"
  if [ "$(decided '.review == null')" = true ]; then
    since=$(fact '.review.commit // ""')
  else
    since=$(decided '.review.since // ""')
  fi
  since="${since:-${PR_HEAD}}"
  then_review="a review of the resolution and the PR's files changed since ${since:0:7}"
  [ "${scope}" != full ] || then_review="a full review"
  MERGED_FROM="${PR_HEAD}" # unless an earlier merge is in the history
  emit base_conflicts "${PR_HEAD}" "${BASE_BRANCH} conflicts with the branch in: ${files}; resolving it with an agent, then ${then_review}, and one iterate-pr round on a blocking finding" "${since}" "${files}" "${scope}"
  exit 0
}

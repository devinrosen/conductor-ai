#!/usr/bin/env bash
# merge-base-at-approval.sh — ci-at-approval, before the wait for CI (#4417): merges origin/<base>
# into the approved commit when the base has moved, and pushes the merge, so CI runs once, on the
# head prepare-merge will find. Before, CI ran on the approved commit, then check-pr-ready merged
# the base in and pushed, and CI ran a second time.
#
# The merge is the one check-pr-ready makes (`git merge --no-edit`), pushed with the developer's
# identity (the step's `as = "developer"`). The review still counts for the merged head:
# check-pr-ready and review-scope accept a head that differs from the reviewed commit only by plain
# merges of the base. prepare-merge doesn't change: it finds the base in the branch, or brings in
# what merged since.
#
# The step isn't named `push` and never emits pushed_new_commits, so iterate-pr's
# `while push.pushed_new_commits` doesn't start a review round for the merge.
#
# Bringing the base in early must never add a stop, so this step exits 0 on every path but one
# where it can't undo its own merge. It merges and pushes nothing, says why on stderr, and the run
# goes on with the approved commit, when:
#   - it is a dry run (nothing is fetched either);
#   - no base branch is given, or the approved commit isn't the local HEAD;
#   - tracked files have uncommitted changes;
#   - the fetch fails, or origin/<base> doesn't exist;
#   - origin/<base> is already in the branch;
#   - the merge conflicts (it is aborted and the files are named; prepare-merge resolves it, as
#     before) or fails otherwise;
#   - the push is refused or fails (the merge commit is undone with a reset to the approved commit,
#     which is safe because the tracked tree was clean before the merge).
#
# Env vars: FEATURE_BASE_BRANCH, the branch the PR targets; HEAD_SHA, the approved commit (the
# local HEAD when empty or not a SHA); DRY_RUN.
#
# Emits one marker:
#   base_merged             origin/<base> was merged without conflicts and the merge pushed
#   base_up_to_date         origin/<base> is already in HEAD
#   base_conflict_deferred  the merge conflicted and was aborted; HEAD is as it was
#   base_merge_skipped      nothing merged or pushed, for any other reason above
# and, on every path, so that a value from an earlier iterate-pr cycle is never read again:
#   approval_head           the head the rest of ci-at-approval uses: the merge after base_merged,
#                           else the approved commit
#   approval_merged_from    the approved commit after base_merged (the files changed since count
#                           as changed), else empty
# The names are unique on purpose: a child workflow's outputs reach its callers, and prepare-merge
# reads head_sha and merged_from.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"
# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)"

# emit MARKER CONTEXT HEAD FROM
emit() {
  local output
  output=$(jq -n --arg marker "$1" --arg context "$2" --arg head "$3" --arg from "$4" \
    '{"markers": [$marker], "context": $context, "approval_head": $head, "approval_merged_from": $from}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

APPROVED="${HEAD_SHA:-}"
[[ "${APPROVED}" =~ ^[0-9a-f]{7,40}$ ]] || APPROVED=$(git rev-parse HEAD 2>/dev/null || true)
SHORT="${APPROVED:0:7}"

# skip MARKER REASON — say why nothing was merged, and go on with the approved commit.
skip() {
  echo "merge-base-at-approval: $2; waiting for CI on ${SHORT}" >&2
  emit "$1" "Base not merged at the approval: $2" "${APPROVED}" ""
  exit 0
}

[ "${DRY_RUN:-}" != "true" ] || skip base_merge_skipped "dry run"

BASE="${FEATURE_BASE_BRANCH:-}"
case "${BASE}" in "" | *"{{"*) skip base_merge_skipped "no base branch given" ;; esac

LOCAL=$(git rev-parse HEAD 2>/dev/null || true)
[ -n "${APPROVED}" ] || skip base_merge_skipped "could not read the local HEAD"
if [ "$(git rev-parse --verify --quiet "${APPROVED}^{commit}" 2>/dev/null)" != "${LOCAL}" ]; then
  skip base_merge_skipped "the local HEAD ${LOCAL:0:7} is not the approved commit ${SHORT}"
fi
APPROVED="${LOCAL}"

if [ -n "$(git status --porcelain --untracked-files=no 2>/dev/null)" ]; then
  skip base_merge_skipped "uncommitted changes to tracked files: $(dirty_files --untracked-files=no)"
fi

if ! fetch_out=$(git fetch origin "${BASE}" 2>&1); then
  skip base_merge_skipped "git fetch origin ${BASE} failed: $(printf '%s' "${fetch_out}" | tail -n 1)"
fi
if ! git rev-parse --verify --quiet "origin/${BASE}^{commit}" >/dev/null; then
  skip base_merge_skipped "origin/${BASE} does not exist"
fi

if git merge-base --is-ancestor "origin/${BASE}" HEAD 2>/dev/null; then
  skip base_up_to_date "origin/${BASE} is already in the branch"
fi

behind=$(git rev-list --count "HEAD..origin/${BASE}" 2>/dev/null || echo "?")

merge_rc=0
merge_out=$(git merge --no-edit "origin/${BASE}" 2>&1) || merge_rc=$?
if [ "${merge_rc}" -ne 0 ]; then
  conflicts=$(git diff --name-only --diff-filter=U | tr '\n' ' ' | sed 's/ $//')
  if git rev-parse -q --verify MERGE_HEAD >/dev/null 2>&1; then
    if ! git merge --abort; then
      echo "ERROR: git merge --abort failed after merging origin/${BASE}; the worktree may be stuck mid-merge" >&2
      exit 1
    fi
  fi
  if [ -z "${conflicts}" ]; then
    # Not a conflict (an untracked file in the way, a hook): the merge didn't start or was undone.
    skip base_merge_skipped "git merge origin/${BASE} failed (exit ${merge_rc}): $(printf '%s' "${merge_out}" | tail -n 1)"
  fi
  skip base_conflict_deferred "origin/${BASE} conflicts in ${conflicts}; prepare-merge brings it in"
fi

MERGED=$(git rev-parse HEAD)
push_rc=0
push_out=$(git_push_retry origin HEAD) || push_rc=$?
if [ "${push_rc}" -ne 0 ]; then
  if ! git reset --hard --quiet "${APPROVED}"; then
    echo "ERROR: git reset --hard ${SHORT} failed after a refused push of the merge of origin/${BASE}" >&2
    exit 1
  fi
  skip base_merge_skipped "git push of the merge of origin/${BASE} failed (exit ${push_rc}): $(printf '%s' "${push_out}" | tail -n 1)"
fi

line="Merged origin/${BASE} (${behind} commits) into ${SHORT} and pushed it as ${MERGED:0:7}, so CI runs once, on the head prepare-merge will find"
echo "merge-base-at-approval: ${line}" >&2
emit base_merged "${line}" "${MERGED}" "${APPROVED}"
exit 0

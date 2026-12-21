#!/usr/bin/env bash
# merge-base-before-verify.sh — ticket-to-pr, before precheck and verify: merges origin/<base>
# into the worktree when the milestone queue started the ticket while a merge into its base was
# pending (#4188, `[repos.<slug>] start_during_merges`). The run doesn't wait for the merges
# still pending: it merges whatever the base has now.
#
# Starting early must never add a stop, so this step always exits 0, except when it can't undo
# its own merge. On a conflict it aborts the merge, names the files, and the run goes on with the
# older base; verify-and-merge brings the base in and resolves the conflict later, as it does for
# any PR. The merge commit stays local: the PR's push carries it with the implement commits.
#
# Env vars: FEATURE_BASE_BRANCH, the branch the PR targets.
#
# Emits one marker:
#   base_up_to_date         origin/<base> is already in HEAD
#   base_merged             origin/<base> was merged without conflicts
#   base_conflict_deferred  the merge conflicted and was aborted; HEAD is as it was
#   base_merge_skipped      nothing merged: no base, uncommitted tracked changes, or the fetch
#                           failed or found no origin/<base>
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"

emit() {
  local marker="$1" context="$2" output
  output=$(jq -n --arg marker "$marker" --arg context "$context" \
    '{"markers": [$marker], "context": $context}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

# Say why nothing was merged, and go on with the base the worktree has.
skip() {
  echo "merge-base-before-verify: $1; going on with the base the worktree has" >&2
  emit base_merge_skipped "Base not merged before verify: $1"
  exit 0
}

BASE="${FEATURE_BASE_BRANCH:-}"
case "${BASE}" in "" | *"{{"*) skip "no base branch given" ;; esac

if [ -n "$(git status --porcelain --untracked-files=no 2>/dev/null)" ]; then
  skip "uncommitted changes to tracked files: $(dirty_files --untracked-files=no)"
fi

if ! fetch_out=$(git fetch origin "${BASE}" 2>&1); then
  skip "git fetch origin ${BASE} failed: $(printf '%s' "${fetch_out}" | tail -n 1)"
fi
if ! git rev-parse --verify --quiet "origin/${BASE}^{commit}" >/dev/null; then
  skip "origin/${BASE} does not exist"
fi

if git merge-base --is-ancestor "origin/${BASE}" HEAD 2>/dev/null; then
  emit base_up_to_date "origin/${BASE} is already in the branch"
  exit 0
fi

behind=$(git rev-list --count "HEAD..origin/${BASE}" 2>/dev/null || echo "?")

merge_rc=0
merge_out=$(git merge --no-edit "origin/${BASE}" 2>&1) || merge_rc=$?
if [ "${merge_rc}" -eq 0 ]; then
  emit base_merged "Merged origin/${BASE} (${behind} commits) before verify"
  exit 0
fi

conflicts=$(git diff --name-only --diff-filter=U | tr '\n' ' ' | sed 's/ $//')
if git rev-parse -q --verify MERGE_HEAD >/dev/null 2>&1; then
  if ! git merge --abort; then
    echo "ERROR: git merge --abort failed after merging origin/${BASE}; the worktree may be stuck mid-merge" >&2
    exit 1
  fi
fi

if [ -z "${conflicts}" ]; then
  # Not a conflict (an untracked file in the way, a hook): the merge didn't start or was undone.
  skip "git merge origin/${BASE} failed (exit ${merge_rc}): $(printf '%s' "${merge_out}" | tail -n 1)"
fi

line="merge-base-before-verify: origin/${BASE} conflicts in ${conflicts}; going on with the older base, verify-and-merge brings it in"
echo "${line}" >&2
emit base_conflict_deferred "${line}"
exit 0

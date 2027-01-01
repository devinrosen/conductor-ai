#!/usr/bin/env bash
# continue-fix.sh — continues a fix after a failed verification that a run committed and didn't
# push (#4766). fix-failed-verification commits its fix, builds and tests it with verify, and only
# then pushes it (acceptance-fix.sh). A run that ends between the commit and the push leaves the
# worktree ahead of the PR, and the queue's retry (merge again) passes the fix that run recorded
# (check-acceptance-fix's fix_head and fix_commits) as the continue_fix input. Two steps run this
# script:
#
# - continue-fix, the first step of prepare-merge. Emits the continue_fix marker, and prepare-merge
#   calls fix-failed-verification with the recorded inputs and continue_fix, before check-pr-ready
#   would refuse a branch that isn't the PR head.
# - continued-fix, the first step of fix-failed-verification. Emits the continued marker and the
#   recorded fix_report: the fix agent and check-acceptance-fix are skipped, and verify builds and
#   tests the recorded commits, push-acceptance-fix pushes them and review-pr reviews them, as after
#   an uninterrupted fix.
#
# Both emit both markers, with the recorded values: fix_report, fix_head and fix_commits under those
# names (push-acceptance-fix reads {{fix_report}}), and the inputs of the fix run prefixed with
# continue_ (continue_head_sha, continue_pr_number, continue_base_branch, continue_linked_issues,
# continue_first_verification, continue_person_note), so that none of prepare-merge's own
# variables (person_note, which note-fix reads, or head_sha) changes. The call passes
# prepare-merge's own sent_back, the queue's records as they are now.
#
# Without CONTINUE_FIX (empty or blank) it emits no marker. A dry run checks nothing and emits none.
# Otherwise the checkout must still be the recorded fix: HEAD is fix_head, head_sha (the PR head the
# fix was made on) is an ancestor of it, no merge is in progress and the tree is clean. A checkout
# that is already back on head_sha has nothing to continue: no marker, and the run goes on as a
# plain one. Any other state stops the run with the local commits named and a next step; the
# checkout is never reset, since the commits may be a person's.
#
# Env vars: CONTINUE_FIX (JSON: run_id, head_sha, fix_head, pr_number, base_branch, linked_issues,
# first_verification, person_note, fix_report, fix_commits; the queue's
# queue::interrupted_fix writes it), DRY_RUN.
set -euo pipefail

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
stop() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'continue-fix: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

emit() { # JSON — print it as the FLOW_OUTPUT block and exit
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$1"
  exit 0
}

CONTINUE_FIX="${CONTINUE_FIX:-}"
if ! [[ "${CONTINUE_FIX}" =~ [^[:space:]] ]]; then
  emit '{"markers":[],"context":"No interrupted fix to continue."}'
fi
if [ "${DRY_RUN:-}" = "true" ]; then
  emit '{"markers":[],"context":"dry run: would continue the interrupted fix"}'
fi

FIX=$(printf '%s' "${CONTINUE_FIX}" | jq -ce '
  def sha: type == "string" and test("^[0-9a-f]{40}$");
  def text: type == "string";
  select(type == "object"
    and (.head_sha | sha) and (.fix_head | sha)
    and ((.pr_number | tostring) | test("^[0-9]+$"))
    and (.run_id | text) and (.base_branch | text) and (.fix_report | text)
    and ((.linked_issues // "") | text) and ((.first_verification // "") | text)
    and ((.person_note // "") | text)
    and ((.fix_commits // "") | text))' 2>/dev/null) \
  || fail "CONTINUE_FIX is not the recorded fix the queue writes: ${CONTINUE_FIX:0:300}"
field() { printf '%s' "${FIX}" | jq -r --arg k "$1" '.[$k] // "" | tostring'; }
RUN_ID=$(field run_id)
HEAD_SHA=$(field head_sha)
FIX_HEAD=$(field fix_head)
PR_NUMBER=$(field pr_number)

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"

HEAD=$(git rev-parse HEAD) || fail "could not read HEAD"
if [ "${HEAD}" = "${HEAD_SHA}" ]; then
  emit "$(jq -nc --arg run "${RUN_ID}" --arg sha "${HEAD_SHA:0:7}" \
    '{markers: [], context: "The checkout is back on the PR head \($sha), so the fix run \($run) committed is gone: nothing to continue."}')"
fi

# The commits the PR lacks, for a refusal: as many as git can list.
local_commits() {
  local list
  list=$(git log --reverse --format='%h %s' "${HEAD_SHA}..HEAD" 2>/dev/null | head -n 10 | paste -sd ',' - | sed 's/,/, /g') || list=""
  printf '%s' "${list:-none that git can list}"
}
# refuse REASON: stop, naming the commits and the next step; the checkout stays as it is.
refuse() {
  stop "the fix that run ${RUN_ID} committed can't be continued: $*; the local branch (${HEAD:0:7}) is not the PR head (${HEAD_SHA:0:7}), and its commits are: $(local_commits); push them or drop them (\`git reset --hard ${HEAD_SHA}\`) in the worktree, then retry; nothing was pushed, PR #${PR_NUMBER} left open"
}

[ ! -f "$(git rev-parse --git-path MERGE_HEAD)" ] || refuse "a merge is in progress"
git merge-base --is-ancestor "${HEAD_SHA}" HEAD 2>/dev/null \
  || refuse "HEAD does not descend from the PR head the fix was made on"
[ "${HEAD}" = "${FIX_HEAD}" ] \
  || refuse "HEAD is not the fix's last commit ${FIX_HEAD:0:7}, so it has commits the fix didn't make"
DIRTY=$(dirty_files)
[ -z "${DIRTY}" ] || refuse "the worktree has uncommitted changes: ${DIRTY}"

emit "$(printf '%s' "${FIX}" | jq -c '
  ((.fix_commits // "") | (try fromjson catch []) | if type == "array" then length else 0 end) as $n
  | {markers: ["continue_fix", "continued"],
     context: "Continues the fix that run \(.run_id) committed and didn\u0027t push (\($n) commit(s), head \(.fix_head[0:7])): it is built, tested, pushed and reviewed.",
     fix_report: .fix_report, fix_head: .fix_head, fix_commits: (.fix_commits // ""),
     continue_head_sha: .head_sha, continue_pr_number: (.pr_number | tostring),
     continue_base_branch: .base_branch, continue_linked_issues: (.linked_issues // ""),
     continue_first_verification: (.first_verification // ""),
     continue_person_note: (.person_note // "")}')"

#!/usr/bin/env bash
# review-scope.sh — choose what a review-pr run covers. It runs in two modes:
#
# - Caller mode (SCOPE unset): iterate-pr and quick-fix-pr call it as a script step
#   before each review-pr call. Env vars: PR_NUMBER,
#   FORCE_REVIEW (only the exact string "true" forces a re-review of an unchanged HEAD),
#   TRUSTED_REVIEW_BOTS (comma-separated bot logins whose reviews are trusted, e.g. the
#   reviewer GitHub App, which GitHub reports as author_association NONE).
# - review-pr mode (SCOPE set and not an unfilled {{…}}): review-pr's own resolve-scope
#   step, with SCOPE and SINCE being review-pr's scope/since inputs (#3627).
#   `full`, and `incremental` with a commit SHA in SINCE, pass through before any gh
#   call. `auto` (review-pr's default, so a review started by hand), or `incremental`
#   with no valid SINCE, are chosen as below, except that nothing is reused: when HEAD
#   is the commit the last review covered, the PR is reviewed in full, as with
#   FORCE_REVIEW=true. Any other SCOPE fails the step. This mode also emits `scope` and
#   `since`, which overwrite review-pr's inputs, so every later step, hook and the
#   shared reviewer prompt see the resolved value rather than `auto`. It also emits
#   `review_head`, the local HEAD the reviewers diff ("" when it can't be read), which
#   review-pr passes to submit-review as REVIEW_HEAD: the commit the review is recorded
#   against, and the one submit-review compares with the PR head at submit time (#3860).
#   `resolution` is the re-review after an agent resolved a base conflict (#4211): with a
#   SINCE that is an ancestor of HEAD (the last conductor review's commit, or the PR head
#   before the merge) and BASE_BRANCH, it resolves to `incremental` since SINCE, limited to
#   `scope_paths`: the PR's files now, the PR's files at SINCE (a change the resolution
#   dropped by taking the base's side) and the files a merge since SINCE made differ from
#   every parent (hand edits beyond the conflict), kept only where they changed since
#   SINCE. A PR file the base didn't touch shows no change, so it isn't reviewed again, and
#   the base's own files are outside the list. Without a usable SINCE or BASE_BRANCH, when
#   a git call fails, or when the list is empty, it resolves to `full` with a note.
#   PATHS (review-pr's paths input) is a JSON array that an explicit `incremental` passes
#   through as scope_paths, so a re-review of a reused resolution review keeps its limit.
#   Every review-pr-mode branch emits `scope_paths`, `[]` when there is no limit.
#
# Emits `review_scope` ("full" or "incremental") and `review_since` (a commit
# SHA, or "") as FLOW_OUTPUT fields, exposed to later steps as
# {{review_scope}} / {{review_since}}, and `reuse_review_id` ({{reuse_review_id}},
# empty unless reusing; every branch emits it because output variables persist
# across loop iterations), and `review_paths` ({{review_paths}}, a JSON array: the
# reused review's `paths`, `[]` otherwise), which the caller passes to review-pr's
# paths input. In review-pr mode every branch also emits `scope`, `since` and
# `scope_paths` with the same values, and `reuse_review_id` is always empty.
#
# A repo that overrides this script should keep both modes: honour SCOPE/SINCE and emit
# `scope`/`since` when SCOPE is set, or review-pr's reviewers see the literal `auto`
# (the detect scripts and submit-review then treat the review as full). It should emit
# `review_head` too: without it, submit-review reads the reviewed commit at submit time
# and warns. It must also take SCOPE=resolution, or the re-review after a base conflict
# fails the step; a repo that can't sets `[review] rereview_after_conflict = "full"`
# (#4211). Without `scope_paths`, every consumer treats the review as unlimited.
#
# - incremental, since <sha>: the most recent conductor review on this PR was
#   submitted on <sha>, and <sha> is still an ancestor of HEAD. The next review
#   covers <sha>..HEAD, i.e. every commit pushed since the last review, however
#   many there are (address-reviews, fmt and lint commits).
# - reuse (marker `reuse_review`): HEAD is the commit the latest conductor review
#   was submitted on, so re-reviewing identical code only produces new,
#   non-deterministic findings (#3307). The review is reused when it isn't
#   DISMISSED, its author is OWNER/MEMBER/COLLABORATOR
#   or a bot listed in TRUSTED_REVIEW_BOTS (lib-trusted-review.sh) and its body carries a
#   readable conductor-review-data payload (see submit-review.sh). The scope
#   fields then carry that review's own scope, for a pushback-only re-review.
#   FORCE_REVIEW=true, or any failed check, gives a full review instead. So does a review with
#   a sign-off finding (a removed or flipped test) whose findings a person accepted at HEAD
#   (#4312): reusing it would raise the accepted tests again, and a new review doesn't. That
#   needs WORKFLOW_RUN_ID, the run that asks; without it the review is reused.
# The reviews are formal PR reviews or, with `[review] delivery = "comment"`, marked review
# comments (lib-review-delivery.sh, #3626): a folded comment counts as DISMISSED, its commit
# comes from its conductor-review-commit marker and reuse_review_id is the comment's id.
# - full: no earlier conductor review, its commit is no longer in HEAD's
#   history (rebase, force-push), or anything here fails. The first review of a
#   PR always covers the whole PR, whatever the commit layout.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"

# review-pr mode: SCOPE is review-pr's scope input. An unfilled placeholder counts as unset.
REVIEW_PR_MODE=false
REQUESTED_SINCE=""
REQUESTED_PATHS="[]"
if [ -n "${SCOPE:-}" ] && [[ "${SCOPE}" != *"{{"* ]]; then
  REVIEW_PR_MODE=true
  if [ -n "${SINCE:-}" ] && [[ "${SINCE}" != *"{{"* ]]; then
    REQUESTED_SINCE="${SINCE}"
  fi
  # PATHS: a JSON array of strings, else no limit.
  if [ -n "${PATHS:-}" ] && [[ "${PATHS}" != *"{{"* ]] \
    && printf '%s' "${PATHS}" | jq -e 'type == "array" and all(.[]; type == "string")' >/dev/null 2>&1; then
    REQUESTED_PATHS=$(printf '%s' "${PATHS}" | jq -c '[.[] | select(. != "")]')
  fi
fi

# review-pr mode: the commit the reviewers diff (their diff ends at local HEAD), captured
# before any reviewer runs, so submit-review records what they read (#3860).
REVIEW_HEAD=""
if [ "${REVIEW_PR_MODE}" = "true" ]; then
  REVIEW_HEAD=$(git rev-parse HEAD 2>/dev/null || true)
  [[ "${REVIEW_HEAD}" =~ ^[0-9a-fA-F]{40}$ ]] || REVIEW_HEAD=""
fi

emit() {
  # $1 = scope, $2 = since, $3 = context, $4 = reused review id (optional),
  # $5 = the paths that limit the review, a JSON array (optional, default [])
  # The paths travel as a JSON string, like check-pr-ready's withheld_files: output fields
  # become string variables.
  jq -cn --arg scope "$1" --arg since "$2" --arg context "$3" --arg reuse "${4:-}" \
    --arg paths "${5:-[]}" --arg mode "${REVIEW_PR_MODE}" --arg head "${REVIEW_HEAD}" \
    '{markers: (if $reuse != "" then ["reuse_review"] else [] end), context: $context,
      review_scope: $scope, review_since: $since, reuse_review_id: $reuse}
     + (if $mode == "true" then {scope: $scope, since: $since, review_head: $head, scope_paths: $paths}
        else {review_paths: $paths} end)' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# nul_list_json — NUL-separated names on stdin -> a JSON array of them.
nul_list_json() {
  jq -Rsc 'split("\u0000") | map(select(. != ""))'
}

# resolution_paths SINCE BASE — the JSON array scope `resolution` limits the review to (see
# the header): the candidates, kept where they changed in SINCE..HEAD. Fails when a git
# call fails.
resolution_paths() {
  local since="$1" base="$2" now at merged="[]" merges changed merge files
  now=$(git diff --name-only -z --no-renames "origin/${base}...HEAD" | nul_list_json) || return 1
  at=$(git diff --name-only -z --no-renames "origin/${base}...${since}" | nul_list_json) || return 1
  merges=$(git rev-list --merges "${since}..HEAD") || return 1
  for merge in ${merges}; do
    files=$(git diff-tree -r --cc --name-only --no-commit-id -z "${merge}" | nul_list_json) || return 1
    merged=$(jq -cn --argjson a "${merged}" --argjson b "${files}" '$a + $b')
  done
  changed=$(git diff --name-only -z --no-renames "${since}" HEAD | nul_list_json) || return 1
  jq -cn --argjson now "${now}" --argjson at "${at}" --argjson merged "${merged}" \
    --argjson changed "${changed}" \
    '($now + $at + $merged | unique) as $cand | [$changed[] | select(. as $f | $cand | index([$f]))] | unique'
}

# sign_offs_accepted PAYLOAD HEAD — whether the review data has a sign-off finding and a person
# accepted the review's findings at HEAD, with the acceptance posted on the PR (#4312). No on any
# doubt.
sign_offs_accepted() {
  printf '%s' "$1" | jq -e 'any((.blocking_findings // [])[]; type == "object" and .sign_off == true)' >/dev/null 2>&1 \
    || return 1
  [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] || return 1
  if ! pipeline_conductor pipeline review-acceptance --for-run "${WORKFLOW_RUN_ID}" --pr "${PR_NUMBER}" --head "$2"; then
    echo "Note: could not look up whether the review's findings were accepted (exit ${PC_RC}); reusing the review." >&2
    return 1
  fi
  printf '%s' "${PC_OUT}" | jq -e '.accepted == true and .recorded == true' >/dev/null 2>&1
}

if [ "${REVIEW_PR_MODE}" = "true" ]; then
  case "${SCOPE}" in
    full)
      emit full "" "Scope full requested; reviewing the full PR."
      exit 0
      ;;
    incremental)
      if [[ "${REQUESTED_SINCE}" =~ ^[0-9a-f]{7,40}$ ]]; then
        if [ "${REQUESTED_PATHS}" != "[]" ]; then
          emit incremental "${REQUESTED_SINCE}" "Scope incremental requested; reviewing the commits since ${REQUESTED_SINCE:0:8} in $(printf '%s' "${REQUESTED_PATHS}" | jq 'length') file(s)." "" "${REQUESTED_PATHS}"
          exit 0
        fi
        emit incremental "${REQUESTED_SINCE}" "Scope incremental requested; reviewing the commits since ${REQUESTED_SINCE:0:8}."
        exit 0
      fi
      # No usable commit: choose from the last review, as auto does.
      ;;
    resolution)
      # The re-review after a base conflict was resolved (#4211). Any doubt reviews the
      # whole PR: that is the safe direction.
      BASE="${BASE_BRANCH:-}"
      [[ "${BASE}" != *"{{"* ]] || BASE=""
      if ! [[ "${REQUESTED_SINCE}" =~ ^[0-9a-f]{7,40}$ ]] \
        || ! git merge-base --is-ancestor "${REQUESTED_SINCE}" HEAD 2>/dev/null; then
        emit full "" "Scope resolution requested, but '${REQUESTED_SINCE}' is not a commit in HEAD's history; reviewing the full PR."
        exit 0
      fi
      if [ -z "${BASE}" ]; then
        emit full "" "Scope resolution requested without a base branch; reviewing the full PR."
        exit 0
      fi
      if ! RES_PATHS=$(resolution_paths "${REQUESTED_SINCE}" "${BASE}") || [ -z "${RES_PATHS}" ]; then
        emit full "" "Scope resolution requested, but the files changed since ${REQUESTED_SINCE:0:8} could not be listed; reviewing the full PR."
        exit 0
      fi
      if [ "${RES_PATHS}" = "[]" ]; then
        emit full "" "Scope resolution requested, but no PR file changed since ${REQUESTED_SINCE:0:8}; reviewing the full PR."
        exit 0
      fi
      emit incremental "${REQUESTED_SINCE}" "Scope resolution: reviewing the base merge and its resolution since ${REQUESTED_SINCE:0:8} in $(printf '%s' "${RES_PATHS}" | jq 'length') PR file(s): $(printf '%s' "${RES_PATHS}" | jq -r 'join(", ")')." "" "${RES_PATHS}"
      exit 0
      ;;
    auto) ;;
    *)
      echo "review-scope.sh: unknown review scope '${SCOPE}' (expected auto, full, incremental or resolution)" >&2
      exit 1
      ;;
  esac
fi

# pr_number is injected only when the branch has a PR; not a declared input (#3454).
if [ -z "${PR_NUMBER:-}" ] || [[ "${PR_NUMBER}" == *"{{"* ]]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit full "" "No PR number; reviewing the full PR."
  exit 0
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
if [ -z "${OWNER_REPO}" ] \
  || ! REVIEWS=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}"); then
  emit full "" "Could not read earlier reviews; reviewing the full PR."
  exit 0
fi

LATEST=$(echo "${REVIEWS}" | jq -c '
  [.[] | select((.body // "") | contains("<!-- conductor-review -->"))]
  | sort_by(.submitted_at) | last // {}')
SINCE=$(echo "${LATEST}" | jq -r '.commit_id // empty')

if [ -z "${SINCE}" ]; then
  emit full "" "No earlier conductor review on PR #${PR_NUMBER}; reviewing the full PR."
  exit 0
fi
if ! git merge-base --is-ancestor "${SINCE}" HEAD 2>/dev/null; then
  emit full "" "Last reviewed commit ${SINCE:0:8} is not in HEAD's history (rebase or force-push); reviewing the full PR."
  exit 0
fi
if [ "$(git rev-parse HEAD)" = "$(git rev-parse "${SINCE}")" ]; then
  if [ "${FORCE_REVIEW:-}" = "true" ]; then
    emit full "" "No commits since the last review (${SINCE:0:8}) but force_review is set; reviewing the full PR."
    exit 0
  fi
  if [ "${REVIEW_PR_MODE}" = "true" ]; then
    emit full "" "No commits since the last review (${SINCE:0:8}) and a review was requested; reviewing the full PR."
    exit 0
  fi
  REVIEW_ID=$(echo "${LATEST}" | jq -r '.id // empty')
  if [ "$(echo "${LATEST}" | jq -r '.state // ""')" = "DISMISSED" ]; then
    emit full "" "The last conductor review (${SINCE:0:8}) was dismissed; reviewing the full PR."
    exit 0
  fi
  if ! echo "${LATEST}" | jq -e --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq) trusted_author(\$bots)" >/dev/null; then
    emit full "" "The last conductor review (${SINCE:0:8}) is not from a trusted author; reviewing the full PR."
    exit 0
  fi
  PAYLOAD=$(echo "${LATEST}" | jq -c "$(review_payload_jq)" 2>/dev/null || true)
  if [ -z "${REVIEW_ID}" ] || [ -z "${PAYLOAD}" ]; then
    emit full "" "The last conductor review (${SINCE:0:8}) has no reusable review data; reviewing the full PR."
    exit 0
  fi
  if sign_offs_accepted "${PAYLOAD}" "$(git rev-parse HEAD)"; then
    emit full "" "A person accepted the removed or flipped tests of the last conductor review (${SINCE:0:8}); reviewing the full PR, which doesn't ask about them again."
    exit 0
  fi
  R_SCOPE=$(echo "${PAYLOAD}" | jq -r '.scope // "full"')
  R_SINCE=$(echo "${PAYLOAD}" | jq -r '.since // ""')
  # The reused review's path limit (a resolution review, #4211), [] without one.
  R_PATHS=$(echo "${PAYLOAD}" | jq -c 'if (.paths | type) == "array" then [.paths[] | strings | select(. != "")] else [] end' 2>/dev/null || echo "[]")
  if [ "${R_SCOPE}" != "incremental" ] || [ -z "${R_SINCE}" ] \
    || ! git merge-base --is-ancestor "${R_SINCE}" HEAD 2>/dev/null; then
    R_SCOPE="full"
    R_SINCE=""
    R_PATHS="[]"
  fi
  emit "${R_SCOPE}" "${R_SINCE}" "HEAD is the commit the last conductor review covered (${SINCE:0:8}); reusing review ${REVIEW_ID} instead of re-reviewing (#3307)." "${REVIEW_ID}" "${R_PATHS}"
  exit 0
fi

COUNT=$(git rev-list --count "${SINCE}..HEAD")
emit incremental "${SINCE}" "Reviewing ${COUNT} commit(s) since the last review (${SINCE:0:8})."

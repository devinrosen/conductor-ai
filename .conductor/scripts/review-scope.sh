#!/usr/bin/env bash
# review-scope.sh — choose what a review-pr run covers. It runs in two modes:
#
# - Caller mode (SCOPE unset): iterate-pr and quick-fix-pr call it as a script step
#   before each review-pr call. Env vars: PR_NUMBER,
#   FORCE_REVIEW (only the exact string "true" forces a re-review of an unchanged HEAD),
#   TRUSTED_REVIEW_BOTS (comma-separated bot logins whose reviews are trusted, e.g. the
#   reviewer GitHub App, which GitHub reports as author_association NONE).
# - review-pr mode (SCOPE set): review-pr's own resolve-scope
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
#   dismissed and its data is readable. The scope
#   fields then carry that review's own scope, for a pushback-only re-review.
#   FORCE_REVIEW=true, or any failed check, gives a full review instead. So does a review with
#   a sign-off finding (a removed or flipped test) whose findings a person accepted at HEAD
#   (#4312): reusing it would raise the accepted tests again, and a new review doesn't. That
#   needs WORKFLOW_RUN_ID, the run that asks; without it the review is reused.
#
# Those choices are made by `conductor pipeline review-scope` (#4125) from the PR's reviews, the
# git history and, for an accepted sign-off finding, `conductor pipeline review-acceptance`; this
# script fetches the reviews and passes the answer on. Only the reviews of an
# OWNER/MEMBER/COLLABORATOR or of a bot listed in TRUSTED_REVIEW_BOTS count: anyone can post the
# marker, so a review by anyone else is ignored.
# The reviews are formal PR reviews or, with `[review] delivery = "comment"`, marked review
# comments (lib-review-delivery.sh, #3626): a folded comment counts as dismissed, its commit
# comes from its commit marker and reuse_review_id is the comment's id.
# - full: no earlier conductor review, its commit is no longer in HEAD's
#   history (rebase, force-push), or anything here fails. The first review of a
#   PR always covers the whole PR, whatever the commit layout.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"

# review-pr mode: SCOPE is review-pr's scope input. Empty counts as unset.
REVIEW_PR_MODE=false
REQUESTED_SINCE=""
REQUESTED_PATHS="[]"
if [ -n "${SCOPE:-}" ]; then
  REVIEW_PR_MODE=true
  if [ -n "${SINCE:-}" ]; then
    REQUESTED_SINCE="${SINCE}"
  fi
  # PATHS: a JSON array of strings, else no limit.
  if [ -n "${PATHS:-}" ] \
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

# ask_scope ARGS... — run `conductor pipeline review-scope` with SCOPE_ARGS and ARGS, and set ANSWER
# to its answer. When it fails, ANSWER stays as it is.
ANSWER=""
ask_scope() {
  local rc=0
  pipeline_conductor pipeline review-scope "${SCOPE_ARGS[@]}" "$@" || rc=1
  [ -z "${PC_ERR}" ] || printf '%s\n' "${PC_ERR}" >&2
  [ "${rc}" -ne 0 ] || ANSWER="${PC_OUT}"
  return "${rc}"
}

answer() { jq -r "$1" <<< "${ANSWER}"; }

# emit_answer [CONTEXT] — emit ANSWER, with its own reason as the context by default. A reused
# review hands on its own scope.
emit_answer() {
  local covers='(.next.scope // .next)'
  emit "$(answer "${covers}.kind")" "$(answer "${covers}.since // \"\"")" \
    "${1:-$(answer '.reason.text')}" "$(answer '.next.review_id // ""')" \
    "$(answer "${covers}.paths // [] | tojson")"
  exit 0
}

# scope_failed — the command gave no answer: the whole PR is the safe choice.
scope_failed() {
  emit full "" "Could not work out what to review (conductor pipeline review-scope, exit ${PC_RC}); reviewing the full PR."
  exit 0
}

SCOPE_ARGS=("--requested=${SCOPE:-auto}")
[ "${FORCE_REVIEW:-}" != "true" ] || SCOPE_ARGS+=(--force)
if [ "${REVIEW_PR_MODE}" = "true" ]; then
  SCOPE_ARGS+=("--since=${REQUESTED_SINCE}" "--paths=${REQUESTED_PATHS}" "--base=${BASE_BRANCH:-}")
  case "${SCOPE}" in
    auto) ;;
    full | incremental | resolution)
      # Asked without the reviews first: an explicit scope needs no gh call. An incremental one
      # without a usable commit is chosen from the last review, as auto is.
      ask_scope || scope_failed
      case "$(answer '.reason.code')" in requested | resolution) emit_answer ;; esac
      ;;
    *)
      echo "review-scope.sh: unknown review scope '${SCOPE}' (expected auto, full, incremental or resolution)" >&2
      exit 1
      ;;
  esac
else
  SCOPE_ARGS+=(--allow-reuse)
fi

# pr_number is injected only when the branch has a PR; not a declared input (#3454).
if [ -z "${PR_NUMBER:-}" ]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit full "" "No PR number; reviewing the full PR."
  exit 0
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
if [ -z "${OWNER_REPO}" ] \
  || ! posted_reviews "${OWNER_REPO}" "${PR_NUMBER}"; then
  emit full "" "Could not read earlier reviews; reviewing the full PR."
  exit 0
fi

WORK=$(mktemp -d "${TMPDIR:-/tmp}/review-scope.XXXXXX")
trap 'rm -rf "${WORK}"' EXIT
printf '%s\n' "${POSTED}" > "${WORK}/reviews.json"
SCOPE_ARGS+=("--reviews=${WORK}/reviews.json")
ask_scope || scope_failed

# A review with a sign-off finding isn't reused once a person accepted its findings at HEAD
# (#4312). On any doubt it is.
if [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] \
  && jq -se '.[0].next.review_id as $id
      | any(.[1].reviews[] | select(.id == $id) | .data.blocking_findings[]?;
            type == "object" and .sign_off == true)' \
    >/dev/null <<< "${ANSWER}${POSTED}"; then
  if pipeline_conductor pipeline review-acceptance --for-run "${WORKFLOW_RUN_ID}" --pr "${PR_NUMBER}" --head "$(git rev-parse HEAD)"; then
    printf '%s\n' "${PC_OUT}" > "${WORK}/acceptance.json"
    ask_scope "--acceptance=${WORK}/acceptance.json" || true
  else
    echo "Note: could not look up whether the review's findings were accepted (exit ${PC_RC}); reusing the review." >&2
  fi
fi

if [ "$(answer '.reason.code')" = "first_review" ]; then
  emit_answer "No earlier conductor review on PR #${PR_NUMBER}; reviewing the full PR."
fi
emit_answer

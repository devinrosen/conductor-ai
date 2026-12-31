#!/usr/bin/env bash
# submit-review.sh — file off-diff issues, post the review, then dismiss or fold the earlier one.
#
# Runs as a script step after review-aggregator. `conductor pipeline review-body` (#4729) builds
# the review's text, picks the event and names the issues to file: which findings count, what each
# section says and why a review is only a comment are documented there and in pipeline/README.md,
# "Review delivery". This script does what the command can't: it asks GitHub, runs the repo's hook,
# keeps private repo names out (docs/private-names.md) and posts. The delivery, a formal review or
# a marked PR comment, is `[review] delivery` in .conductor/pipeline.toml (#3626).
#
# Env:
#   PRIOR_OUTPUT    review-aggregator's output
#   PR_NUMBER       the PR; empty: the current branch's
#   BASE_BRANCH     the PR's base (resolve-pr-base); empty: asked from GitHub
#   DRY_RUN         "true": print what would be posted; nothing is posted or filed
#   FILE_OFF_DIFF   "false": list off-diff findings and warnings in the review, file no issue (#3090)
#   SCOPE, SINCE    what review-pr covered: "full" (the default) or "incremental" since a commit
#   SCOPE_PATHS     a JSON array of the only files an incremental review covered (#4211)
#   REVIEW_HEAD     the commit the reviewers read (#3860), which the review is anchored to. When the
#                   PR head has moved or can't be read, the review never approves. Empty (an older
#                   review-pr.wf or review-scope.sh override): the PR head read here, with a warning
#   PRIOR_CONTEXTS  (or PRIOR_CONTEXTS_FILE, #4413) for fetch-previous-round's output, which gives
#                   the "Since the last review" section
#   REVIEW_NOTICE, REVIEW_NOTICE_WITHHOLD  from review-pr's pipeline-notice step (#3641). When the
#                   flag isn't "true" or "false", lib-review-notice.sh computes both here
#
# Order (#4176, #4213): everything is built and checked before anything changes on the PR, so a
# refusal leaves it as it was; then the issues, the post, and only then the earlier review.
#
# Hook: a repo's review-body-sections.sh (found through lib_path; the base ships none) runs with
# PR_NUMBER, BASE_BRANCH, SCOPE, SINCE, SCOPE_PATHS, REVIEWED_SHA, OVERALL_APPROVED, DELIVERY and
# REVIEW_DATA_FILE (the filtered aggregate). Its stdout goes in the body before the findings (#3665).
#
# FLOW_OUTPUT: pipeline/review-result.schema.json. review-stop.sh checks and records it (#3853).
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-review-pipeline.sh
source "$(lib_path lib-review-pipeline.sh)"
# shellcheck source=lib-pin-change.sh
source "$(lib_path lib-pin-change.sh)"
# shellcheck source=lib-review-notice.sh
source "$(lib_path lib-review-notice.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# shellcheck source=lib-review-issues.sh
source "$(lib_path lib-review-issues.sh)"
# shellcheck source=lib-review-post.sh
source "$(lib_path lib-review-post.sh)"

# Labels a finding's issue may carry: a reviewer that read the PR names them (#3539). Keep in step
# with the reviewer label map in aggregate-reviews.sh (plus its critical -> bug rule);
# test-submit-review.sh fails when a label there is missing here.
# shellcheck disable=SC2034  # used by lib-review-issues.sh
OFF_DIFF_LABEL_ALLOWLIST="refactor security enhancement bug documentation"

# --- 1. What was reviewed ------------------------------------------------------------------
if [ -z "${PR_NUMBER:-}" ]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if [ -z "${PR_NUMBER}" ]; then
  echo "PR_NUMBER is unset and no open PR found — skipping review submission."
  exit 0
fi
if ! [[ "${PR_NUMBER}" =~ ^[0-9]+$ ]]; then
  echo "PR_NUMBER is not a valid number: '${PR_NUMBER}' — aborting."
  exit 1
fi
if ! DELIVERY=$(review_delivery); then
  echo "Could not read the review delivery setting — aborting." >&2
  exit 1
fi
# GitHub's clock and this one can differ, so the lookup of the posted review starts two minutes
# early. Earlier reviews are from previous rounds, longer ago than that.
# shellcheck disable=SC2034  # used by lib-review-post.sh
POSTED_SINCE=$(($(date +%s) - 120))
WORK=$(mktemp -d "${TMPDIR:-/tmp}/conductor_review.XXXXXXXXXX")
trap 'rm -rf "${WORK}"' EXIT

if [ -z "${BASE_BRANCH:-}" ]; then
  BASE_BRANCH=$(gh pr view "${PR_NUMBER}" --json baseRefName -q .baseRefName 2>/dev/null || true)
fi
SCOPE="${SCOPE:-full}"
SINCE="${SINCE:-}"
PATHS="[]"
if [ "${SCOPE}" = "incremental" ] && [ -n "${SCOPE_PATHS:-}" ]; then
  PATHS=$(jq -ce 'if type == "array" and all(.[]; type == "string") then map(select(. != "")) else error end' \
    2>/dev/null <<< "${SCOPE_PATHS}") || {
    echo "Warning: SCOPE_PATHS is not a JSON array of paths; treating the review as unlimited." >&2
    PATHS="[]"
  }
fi

SKIPPED_REVIEWERS=$(review_setting skipped_reviewers true)
# run_detector NAME — the FLOW_OUTPUT JSON of a detect-* script, null (reason on stderr) when it
# can't be run or read. They run again here, outside the engine's marker plumbing: a lost marker
# once made a review that skipped its reviewers read as a pass (#3665).
run_detector() {
  local script out
  if [ "${SKIPPED_REVIEWERS}" != "true" ]; then
    : # nothing asks
  elif [ -z "${BASE_BRANCH}" ]; then
    echo "submit-review: could not run $1 (BASE_BRANCH is empty)" >&2
  elif script=$(lib_path "$1"); then
    if ! out=$(BASE_BRANCH="${BASE_BRANCH}" SCOPE="${SCOPE}" SINCE="${SINCE}" SCOPE_PATHS="${PATHS}" lib_run "${script}"); then
      echo "submit-review: $1 exited non-zero" >&2
    elif sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' <<< "${out}" | sed '1d;$d' \
      | jq -ce 'if type == "object" then . else error end' 2>/dev/null; then
      return 0
    else
      echo "submit-review: no readable FLOW_OUTPUT block in $1's output" >&2
    fi
  fi
  echo null
}

# The previous round, from fetch-previous-round's latest entry (iterate-pr's loop has several).
if ! { env_value PRIOR_CONTEXTS > "${WORK}/contexts.json" \
  && jq -c "${FINDINGS_JQ_DEFS}"'if type == "array"
      then ([ run_entries[] | select(.step == "fetch-previous-round") ] | last | .o?) // null
      else null end' "${WORK}/contexts.json" > "${WORK}/previous.json"; }; then
  echo "Warning: could not read the previous round from PRIOR_CONTEXTS; leaving out the 'Since the last review' section" >&2
  echo null > "${WORK}/previous.json"
fi
[ -s "${WORK}/previous.json" ] || echo null > "${WORK}/previous.json"

# commit TEXT — TEXT as a lower-case commit, or nothing when it isn't one.
commit() { tr 'A-F' 'a-f' <<< "$1" | grep -xE '[0-9a-f]{40}' || true; }
REVIEWED_SHA=$(commit "${REVIEW_HEAD:-}")
OWN_PR="false"
if [ "${DRY_RUN:-false}" = "true" ]; then
  REVIEWED_SHA="${REVIEWED_SHA:-$(commit "$(git rev-parse HEAD 2>/dev/null)")}"
  PR_HEAD="${REVIEWED_SHA}"
else
  PR_HEAD=$(commit "$(gh_retry gh pr view "${PR_NUMBER}" --json headRefOid -q .headRefOid 2>/dev/null)")
  if [ -z "${REVIEWED_SHA}" ]; then
    echo "Warning: REVIEW_HEAD is not set (an older review-pr.wf or review-scope.sh override?); recording the PR head read now as the reviewed commit, which may include commits pushed while the reviewers ran (#3860)." >&2
    REVIEWED_SHA="${PR_HEAD:-$(commit "$(git rev-parse HEAD 2>/dev/null)")}"
    PR_HEAD="${REVIEWED_SHA}"
  fi
  refuse_unpushed_commit
  if ! [[ "${REVIEW_NOTICE_WITHHOLD:-}" =~ ^(true|false)$ ]]; then
    review_notice "${BASE_BRANCH}"
  fi
  [ "${DELIVERY}" = "comment" ] || find_own_pr
fi

# --- 2. The review ---------------------------------------------------------------------------
printf '%s\n' "${PRIOR_OUTPUT}" > "${WORK}/aggregate.json"
jq -n --slurpfile aggregate "${WORK}/aggregate.json" --slurpfile previous "${WORK}/previous.json" \
  --slurpfile files <(run_detector detect-file-types) --slurpfile workflows <(run_detector detect-workflow-changes) \
  --arg delivery "${DELIVERY}" --argjson own_pr "${OWN_PR}" --arg base "${BASE_BRANCH}" \
  --arg reviewed "${REVIEWED_SHA}" --arg head "${PR_HEAD}" \
  --arg scope "${SCOPE}" --arg since "${SINCE}" --argjson paths "${PATHS}" \
  --argjson skipped "${SKIPPED_REVIEWERS}" --argjson coverage "$(review_setting coverage true)" \
  --argjson since_last "$(review_setting since_last_review true)" \
  --arg notice "${REVIEW_NOTICE:-}" --arg withhold "${REVIEW_NOTICE_WITHHOLD:-}" --arg file "${FILE_OFF_DIFF:-}" '
  def known: if . == "" then null else . end;
  def has_marker($m): if . == null then null else ((.markers // []) | index($m)) != null end;
  {aggregate: $aggregate[0], delivery: $delivery, own_pr: $own_pr, base: ($base | known),
   reviewed_commit: ($reviewed | known), pr_head: ($head | known),
   scope: (if $scope == "incremental" then {kind: $scope, since: $since, paths: $paths} else {kind: "full"} end),
   previous_round: $previous[0],
   detected: {code: ($files[0] | has_marker("has_code_changes")), security: ($files[0] | has_marker("has_security_changes")),
              workflow: ($workflows[0] | has_marker("has_workflow_changes")), context: ($files[0].context // null)},
   sections: {skipped_reviewers: $skipped, coverage: $coverage, since_last_review: $since_last},
   pipeline_notice: (if $notice == "" and $withhold != "true" then null else {text: $notice, withhold_approval: ($withhold == "true")} end),
   repo_sections: null, file_issues: ($file != "false"), filed: []}' > "${WORK}/input.json"

# build_review [FIELD FILE] — the review for input.json, with FIELD set to FILE's JSON, in
# review.json and body.md. It runs up to three times, so a message is printed only once.
SAID=""
build_review() {
  local line
  if [ "$#" -gt 0 ]; then
    jq --arg field "$1" --slurpfile value "$2" '.[$field] = $value[0]' "${WORK}/input.json" > "${WORK}/input.new"
    mv "${WORK}/input.new" "${WORK}/input.json"
  fi
  if ! PC_STDIN_FILE="${WORK}/input.json" pipeline_conductor pipeline review-body; then
    echo "Could not build the review: ${PC_ERR:-\`${PC_CMD_TEXT} pipeline review-body\` failed (exit ${PC_RC})}" >&2
    if pipeline_conductor_unavailable; then echo "This step needs conductor 0.53.0 or later." >&2; fi
    echo "No review was posted on PR #${PR_NUMBER} and no earlier review was dismissed." >&2
    exit 1
  fi
  while IFS= read -r line; do
    case "${SAID}" in *"${line}"*) ;; *) printf '%s\n' "${line}" >&2 ;; esac
  done <<< "${PC_ERR}"
  SAID="${SAID}${PC_ERR}"
  printf '%s\n' "${PC_OUT}" > "${WORK}/review.json"
  jq -r '.body' "${WORK}/review.json" > "${WORK}/body.md"
}
build_review
jq -r '(.dropped | group_by(.why)[]
    | "Dropped \(length) " + (if .[0].why == "already_blocking"
        then "off-diff finding(s) on lines this PR changed that a blocking finding already covers:"
        else "finding(s) in files outside the PR'"'"'s diff:" end), (.[] | tojson)),
  (.aggregate.in_pr_off_diff_findings | select(length > 0)
    | "Listing \(length) off-diff finding(s) on lines this PR changed as review notes, not issues.")' "${WORK}/review.json"

if [ "${DRY_RUN:-false}" = "true" ]; then
  echo "DRY_RUN=true — would submit formal GitHub review for PR #${PR_NUMBER}."
  echo "TICKET_SOURCE_ID: ${TICKET_SOURCE_ID:-<not set>}, CONDUCTOR_REPO: ${CONDUCTOR_REPO:-<not set>}"
  jq -r --arg delivery "${DELIVERY}" '"delivery: \($delivery), event: \(.event) \(.comment_reasons | join(", "))",
    (.aggregate as $a | "reviewed_by:", ($a.reviewed_by // ""),
      ("carried_reviewers", "blocking_findings", "answered_findings", "decided_findings", "off_diff_findings",
       "in_pr_off_diff_findings", "off_diff_duplicates", "nonblocking_warnings", "unverified_findings", "resolved_findings"
       | "\(.):", ($a[.] // [] | tojson))),
    "body:", .body' "${WORK}/review.json"
  exit 0
fi

# --- 3. Checks, before anything changes on the PR ----------------------------------------------
OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner)
UNCHANGED="No earlier review was dismissed and no issue was filed."
# Every text the review or an issue can be built from, not a chosen few that could drift from
# what is posted (#4176). The check of the whole body below covers what is added to it.
if ! check_text_string_before_post "${OWNER_REPO}" "$(jq -r '[.aggregate | .. | strings] | join("\n")' "${WORK}/review.json")"; then
  echo "No review was posted on PR #${PR_NUMBER}: the findings name a private registered repo (${CHECK_TEXT_MATCHES}). Reword them (docs/private-names.md) and resume. ${UNCHANGED}" >&2
  exit 1
fi
list_earlier_reviews

if HOOK=$(lib_path review-body-sections 2>&1); then # lib_path-optional
  jq '.aggregate' "${WORK}/review.json" > "${WORK}/data.json"
  echo "Running the repo's review body sections hook: ${HOOK}"
  if PR_NUMBER="${PR_NUMBER}" BASE_BRANCH="${BASE_BRANCH}" SCOPE="${SCOPE}" SINCE="${SINCE}" SCOPE_PATHS="${PATHS}" \
    REVIEWED_SHA="${REVIEWED_SHA}" OVERALL_APPROVED="$(jq -r '.overall_approved' "${WORK}/review.json")" \
    DELIVERY="${DELIVERY}" REVIEW_DATA_FILE="${WORK}/data.json" lib_run "${HOOK}" > "${WORK}/hook.txt"; then
    jq -Rs . "${WORK}/hook.txt" > "${WORK}/hook.json"
    [ ! -s "${WORK}/hook.txt" ] || build_review repo_sections "${WORK}/hook.json"
  else
    echo "Warning: review-body-sections.sh exited non-zero; its sections are left out of the review." >&2
  fi
elif [[ "${HOOK}" != *"review-body-sections not found"* ]]; then
  echo "Warning: the review-body-sections hook did not run; its sections are left out of the review. ${HOOK}" >&2
fi
if ! check_text_before_post "${OWNER_REPO}" "${WORK}/body.md"; then
  echo "No review was posted on PR #${PR_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}). Reword the findings (docs/private-names.md) and resume. ${UNCHANGED}" >&2
  exit 1
fi

# --- 4. File the issues, post the review, retire the earlier one -------------------------------
if [ "${FILE_OFF_DIFF:-}" = "false" ]; then
  jq -r '.aggregate | (.off_diff_findings // [] | length | select(. > 0) | "\(.) off-diff finding(s)"),
      (.nonblocking_warnings // [] | length | select(. > 0) | "\(.) non-blocking warning(s)")
    | "file_off_diff=false — listing \(.) in the review body without filing issues."' "${WORK}/review.json"
fi
file_review_issues "${WORK}/review.json" "${WORK}/filed.json"
if jq -e 'length > 0' "${WORK}/filed.json" >/dev/null; then
  build_review filed "${WORK}/filed.json"
fi
EVENT=$(jq -r '.event | ascii_upcase' "${WORK}/review.json")
post_review "${EVENT}" "$(jq -r '.comment_reasons[0] // ""' "${WORK}/review.json")" "${WORK}/body.md"
retire_earlier_reviews
find_posted_review

# --- 5. Record it (#3092) ------------------------------------------------------------------------
if [ -z "${REVIEW_URL}" ]; then
  echo "Warning: could not look up the URL of the review just posted on PR #${PR_NUMBER}; it is not recorded." >&2
fi
echo "<<<FLOW_OUTPUT>>>"
jq -c --arg id "${REVIEW_ID}" --arg url "${REVIEW_URL}" --arg event "${EVENT}" --arg pr "${PR_NUMBER}" --arg sha "${REVIEWED_SHA}" '
  {markers: [],
   context: ("Submitted \($event) review for PR #\($pr)"
     + (if $url != "" then ": \($url)" else " (its URL could not be looked up)" end)
     + (if .incomplete then " The review is incomplete: a reviewer that should have run didn'"'"'t; re-run review-pr." else "" end)
     + (if .stale then " The PR head moved while the review ran; this review covers \($sha[0:7]) only." else "" end)),
   review_id: ($id | tonumber? // null), review_url: (if $url == "" then null else $url end),
   event: $event, reviewed_sha: $sha, incomplete, stale, overall_approved}' "${WORK}/review.json"
echo "<<<END_FLOW_OUTPUT>>>"

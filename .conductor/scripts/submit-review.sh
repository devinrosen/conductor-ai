#!/usr/bin/env bash
# submit-review.sh — file off-diff issues, submit formal review, then dismiss the earlier conductor
# review (#4213)
# (or, with `[review] delivery = "comment"` in .conductor/pipeline.toml, post the review as a
# marked PR issue comment and fold the earlier ones; see lib-review-delivery.sh, #3626)
# Called as a script step after review-aggregator. Env vars: PRIOR_OUTPUT, PR_NUMBER, DRY_RUN,
# FILE_OFF_DIFF ("false" lists off-diff findings in the review body instead of filing issues),
# BASE_BRANCH (the PR's base from resolve-pr-base, falling back to `gh pr view`; used by the off-diff
# filter and, without REVIEW_NOTICE_WITHHOLD, to detect a PR that changes the review pipeline itself),
# REVIEW_NOTICE / REVIEW_NOTICE_WITHHOLD (from review-pr's pipeline-notice step, #3641: the
# self-review notice, with #3596's pin-change section, appended to the body; "true" withholds the
# approval. When the flag isn't "true" or "false", lib-review-notice.sh computes both here).
# SCOPE / SINCE (the scope review-pr ran with; "full" and "" when unset).
# SCOPE_PATHS (review-scope.sh's scope_paths, #4211: a JSON array of files an incremental review
# was limited to, the re-review after a base conflict; empty, [], unreadable or a placeholder: no
# limit). The scope line counts only those files and reads "the base merge and its resolution",
# the detectors re-run within them, and the payload records them as `paths`.
# PRIOR_CONTEXTS (review-pr's prior_contexts: fetch-previous-round's entry gives the previous
# round's blocking findings and head for "Since the last review"; unset or a placeholder: no
# such section).
# REVIEW_HEAD (review-scope.sh's review_head: the local HEAD the reviewers diffed, captured
# before they ran, #3860). It is the reviewed commit: the commit marker, the hook's
# REVIEWED_SHA, FLOW_OUTPUT's reviewed_sha and the formal review's commit_id. The PR head is
# read again here; when it moved while the reviewers ran, or can't be read, the review is
# stale: it is still posted, anchored to REVIEW_HEAD, with a "Stale review" section, never as
# an approval, and FLOW_OUTPUT has stale: true. When the PR head is behind REVIEW_HEAD (an
# ancestor of it), the reviewed commit was never pushed: the step fails before dismissing,
# filing or posting anything (#4170). Unset or a placeholder (an older review-pr.wf or
# review-scope.sh override): the PR head read here is recorded, as before, with a warning.
#
# Body sections (#3665, lib-review-sections.sh), each switched by `[review]` in
# .conductor/pipeline.toml (lib-review-delivery.sh's review_setting; all default to true):
#   skipped_reviewers  a "Skipped reviewers" section and a heading that says when the review is
#                      partial (conditional reviewers the diff didn't need) or Incomplete (one
#                      that should have run didn't, from re-running the detect-* scripts). An
#                      Incomplete review never posts an approval, and its payload has
#                      incomplete: true, which check-pr-ready.sh refuses.
#   coverage           a "**Scope:**" line: the full PR or the commits since the last review,
#                      with commit and file counts.
#   since_last_review  how each blocking finding of the previous round ended: still open,
#                      answered, decided at the plan gate, fixed in a commit, or resolved.
# Always on: an off-diff finding on a line the PR itself added or changed is listed as a note,
# not filed as an issue (a duplicate of a blocking finding is dropped).
# Non-blocking warnings (#3722): with `[review] warnings_block = false`, aggregate-reviews.sh
# puts warning findings in nonblocking_warnings instead of blocking_findings. They go through the
# same diff filter as blocking findings, are listed in a "Warnings (not blocking)" section and
# carried in the review data, and, unless FILE_OFF_DIFF is "false", each is filed as a follow-up
# issue labelled conductor-review-warning, with the same (file:line) dedup as off-diff findings.
# Hook: a repo's review-body-sections.sh (found through lib_path; the base ships none) runs
# with PR_NUMBER, BASE_BRANCH, SCOPE, SINCE, SCOPE_PATHS, REVIEWED_SHA, OVERALL_APPROVED, DELIVERY and
# REVIEW_DATA_FILE (the final aggregate JSON). Its stdout goes in the body before the
# findings; a failing hook is only a warning.
#
# Sign-off findings (#3986): when the review doesn't approve and a posted blocking finding has
# `sign_off: true` (an uncited removed or flipped test, which only a person can clear), the review
# gets a "Needs a person's sign-off" section listing them and the ways to clear them. When every
# posted blocking finding is one, it is posted as a COMMENT, not REQUEST_CHANGES; other blocking
# findings keep the usual event. The payload stays not approved.
# Findings in accepted_sign_offs, about tests a person accepted earlier (#4312), are listed as
# "Accepted by a person" and don't block.
#
# Any "<!--" in the visible text (findings, replies, reasons, hook output) is defused to
# "&lt;!--", so that text can't plant a conductor marker; the real markers come after it (#3787).
#
# The review body ends with a hidden payload, <!-- conductor-review-data:v1 BASE64 -->,
# holding the final verdict, findings and scope. review-scope.sh and reuse-review.sh
# read it back so iterate-pr can triage this review instead of re-reviewing the
# same commit (#3307). It is left out when the body would near GitHub's size cap.
# The body also carries <!-- conductor-review-commit: SHA --> (the commit it reviewed), which is
# where the readers take a review comment's commit from (a formal review has commit_id).
# The formal review is posted through the reviews API with commit_id = that commit, not with
# `gh pr review`, which always takes the PR head at the moment it posts (#3860).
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
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-review-sections.sh
source "$(lib_path lib-review-sections.sh)"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

# ---------------------------------------------------------------------------
# 1. Resolve PR_NUMBER (fall back to gh pr view if not injected)
# ---------------------------------------------------------------------------
if [ -z "${PR_NUMBER:-}" ] || [[ "${PR_NUMBER}" == *"{{"* ]]; then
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

# How the review is posted: a formal PR review or a marked issue comment (#3626).
if ! DELIVERY=$(review_delivery); then
  echo "Could not read the review delivery setting — aborting." >&2
  exit 1
fi

# Which optional body sections this repo wants (#3665). A bad value only warns.
SHOW_SKIPPED_REVIEWERS=$(review_setting skipped_reviewers true)
SHOW_SINCE_LAST_REVIEW=$(review_setting since_last_review true)
SHOW_COVERAGE=$(review_setting coverage true)

# The scope review-pr ran with; an unsubstituted placeholder counts as unset.
REVIEW_SCOPE_VAL="${SCOPE:-full}"
REVIEW_SINCE_VAL="${SINCE:-}"
[[ "${REVIEW_SCOPE_VAL}" == *"{{"* ]] && REVIEW_SCOPE_VAL="full"
[[ "${REVIEW_SINCE_VAL}" == *"{{"* ]] && REVIEW_SINCE_VAL=""
# The files an incremental review was limited to (#4211): a JSON array, "[]" for no limit.
REVIEW_PATHS_VAL="[]"
if [ "${REVIEW_SCOPE_VAL}" = "incremental" ] && [ -n "${SCOPE_PATHS:-}" ] && [[ "${SCOPE_PATHS}" != *"{{"* ]]; then
  if printf '%s' "${SCOPE_PATHS}" | jq -e 'type == "array" and all(.[]; type == "string")' >/dev/null 2>&1; then
    REVIEW_PATHS_VAL=$(printf '%s' "${SCOPE_PATHS}" | jq -c '[.[] | select(. != "")]')
  else
    echo "Warning: SCOPE_PATHS is not a JSON array of paths; treating the review as unlimited." >&2
  fi
fi

# When this step started, for finding the review it posts (step 7, #3331).
# GitHub's submitted_at is server time and the local clock can drift, so the
# lookup accepts reviews from POSTED_REVIEW_CLOCK_SKEW seconds earlier. Earlier
# conductor reviews come from previous review rounds, minutes apart, so a
# two-minute allowance can't pick one up.
STEP_STARTED_EPOCH=$(date +%s)
POSTED_REVIEW_CLOCK_SKEW=120

# Only the exact string "false" turns filing off. An unset or unsubstituted
# value keeps the default behaviour (#3090).
FILE_OFF_DIFF_ENABLED="true"
[ "${FILE_OFF_DIFF:-true}" = "false" ] && FILE_OFF_DIFF_ENABLED="false"

# ---------------------------------------------------------------------------
# 1a. Security findings always block.
#
# The aggregator may set aside findings that a PR reply already answered
# (answered_findings). A bot's reply never clears a Security finding; only a person's
# does (the aggregator sets answered_by_person after checking the reply's author), so
# move any other answered Security finding back into blocking_findings. review-stop.sh shows
# the same set at the gate (posted_blocking, lib-findings.sh).
# ---------------------------------------------------------------------------
PRIOR_OUTPUT=$(echo "${PRIOR_OUTPUT}" | jq "${FINDINGS_JQ_DEFS}"'
  if any((.answered_findings // [])[]; reblocks) then
    .blocking_findings = [ posted_blocking ]
    | .answered_findings = ((.answered_findings // []) | map(select(reblocks | not)))
  else . end
')

# ---------------------------------------------------------------------------
# 1b. Filter hallucinated off-diff entries from blocking_findings.
#
# Reviewers occasionally emit findings that cite files outside the PR's diff
# (recognized pattern from training data, not actual code in this PR). The
# safety net: drop any blocking_findings whose `file` is not in the diff.
# off_diff_findings are intentionally off-diff and not filtered here.
# ---------------------------------------------------------------------------
# One base for both the off-diff filter and the self-review check (#3293):
# review-pr passes it in from resolve-pr-base; ask GitHub only when it's
# missing or still an unsubstituted placeholder.
if [ -z "${BASE_BRANCH:-}" ] || [[ "${BASE_BRANCH}" == *"{{"* ]]; then
  BASE_BRANCH=$(gh pr view "${PR_NUMBER}" --json baseRefName -q .baseRefName 2>/dev/null || true)
fi
if [ -z "${BASE_BRANCH}" ]; then
  echo "Warning: could not resolve PR base branch for PR #${PR_NUMBER} — skipping off-diff filter." >&2
  echo "         Findings will pass through unfiltered (not silently filtered against the wrong base)." >&2
  DIFF_FILE_COUNT=0
else
  DIFF_FILES_JSON=$(git diff --name-only "origin/${BASE_BRANCH}...HEAD" 2>/dev/null \
    | jq -R -s 'split("\n") | map(select(length > 0))' || echo "[]")
  DIFF_FILE_COUNT=$(echo "${DIFF_FILES_JSON}" | jq 'length')
fi

if [ "${DIFF_FILE_COUNT}" -eq 0 ]; then
  echo "Warning: git diff returned no files for origin/${BASE_BRANCH:-<unresolved>}...HEAD — skipping off-diff filter to avoid silently dropping legitimate findings." >&2
else
  PRIOR_OUTPUT_FILTERED=$(echo "${PRIOR_OUTPUT}" | jq --argjson diff "${DIFF_FILES_JSON}" '
    ((.blocking_findings // []) | length) as $before
    | .blocking_findings = ((.blocking_findings // []) | map(select(((.file // "") == "") or (.file as $f | $diff | index($f)))))
    | .blocking_findings_dropped = ($before - (.blocking_findings | length))
    # Non-blocking warnings (#3722) get the same filter, so no issue is filed for a file outside
    # the diff. They do not count in blocking_findings_dropped.
    | if has("nonblocking_warnings") then
        .nonblocking_warnings = ((.nonblocking_warnings // []) | map(select(((.file // "") == "") or (.file as $f | $diff | index($f)))))
      else . end
  ')

  DROPPED_COUNT=$(echo "${PRIOR_OUTPUT_FILTERED}" | jq -r '.blocking_findings_dropped // 0')
  if [ "${DROPPED_COUNT}" -gt 0 ]; then
    echo "Dropped ${DROPPED_COUNT} hallucinated off-diff blocking finding(s) from review:"
    echo "${PRIOR_OUTPUT}" | jq -c --argjson diff "${DIFF_FILES_JSON}" '
      .blocking_findings // []
      | map(select(((.file // "") != "") and (.file as $f | $diff | index($f) | not)))
      | .[] | {file, line, severity, reviewer, message: (.message // "")}
    '
  fi

  # Use the filtered output for everything downstream.
  PRIOR_OUTPUT="${PRIOR_OUTPUT_FILTERED}"
fi

# ---------------------------------------------------------------------------
# 1c. Off-diff findings on the PR's own lines become notes (#3665, ios-app#640).
#
# An incremental re-review sees only the commits since the last review, so code an
# earlier commit of this PR added looks unchanged to it, and a reviewer reports it as
# off-diff. Check each off-diff finding against the PR's whole diff: drop one a blocking
# finding already covers, and list the rest as notes in the review instead of filing
# issues for the PR's own code. Each fallback leaves them off-diff and says why on stderr.
# ---------------------------------------------------------------------------
IN_PR_OFF_DIFF=""
PRIOR_OUTPUT=$(echo "${PRIOR_OUTPUT}" | jq '.in_pr_off_diff_findings = [] | .off_diff_duplicates = []')
if [ "$(echo "${PRIOR_OUTPUT}" | jq '.off_diff_findings // [] | length')" -gt 0 ]; then
  CHANGED_LINES_JSON=""
  if [ -z "${BASE_BRANCH}" ]; then
    echo "Warning: PR base branch unresolved — off-diff findings are not checked against the PR's own lines." >&2
  elif ! CHANGED_LINES_JSON=$(pr_changed_lines_json "origin/${BASE_BRANCH}") || [ -z "${CHANGED_LINES_JSON}" ]; then
    echo "Warning: git diff origin/${BASE_BRANCH}...HEAD failed — off-diff findings are not checked against the PR's own lines." >&2
    CHANGED_LINES_JSON=""
  elif [ "$(echo "${CHANGED_LINES_JSON}" | jq 'length')" -eq 0 ]; then
    echo "Warning: origin/${BASE_BRANCH}...HEAD adds or changes no lines — off-diff findings are not checked against the PR's own lines." >&2
    CHANGED_LINES_JSON=""
  fi
  if [ -n "${CHANGED_LINES_JSON}" ]; then
    PRIOR_OUTPUT=$(split_off_diff_findings "${PRIOR_OUTPUT}" "${CHANGED_LINES_JSON}")
    if [ "$(echo "${PRIOR_OUTPUT}" | jq '.off_diff_duplicates | length')" -gt 0 ]; then
      echo "Dropped $(echo "${PRIOR_OUTPUT}" | jq '.off_diff_duplicates | length') off-diff finding(s) on lines this PR changed that a blocking finding already covers:"
      echo "${PRIOR_OUTPUT}" | jq -c '.off_diff_duplicates[] | {file, line, reviewer, title}'
    fi
    IN_PR_OFF_DIFF=$(echo "${PRIOR_OUTPUT}" | jq -r '
      .in_pr_off_diff_findings[]
      | "- **\(.severity)** `\(.file):\(.line)` (\(.reviewer)) — \(.title // ""): \(.message // .body // "")"
    ')
    if [ -n "${IN_PR_OFF_DIFF}" ]; then
      echo "Listing $(echo "${PRIOR_OUTPUT}" | jq '.in_pr_off_diff_findings | length') off-diff finding(s) on lines this PR changed as review notes, not issues."
    fi
  fi
fi

# ---------------------------------------------------------------------------
# 1d. Reviewers that didn't run (#3665, ios-app#452, #519).
#
# review-pr gates the conditional reviewers on the detect-* steps' markers. If a marker is
# lost on the way (a renamed output block once made the engine record markers: []), they
# are skipped as if the diff didn't need them and the review reads as a pass. Re-run the
# detectors here, outside the engine's marker plumbing, and compare with who reported.
# A detector that fails gives "unknown", which makes a missing reviewer count as Incomplete.
# ---------------------------------------------------------------------------
# run_detector SCRIPT — prints the detector's FLOW_OUTPUT JSON; returns 1 (reason on stderr)
# when it can't be run or read.
run_detector() {
  local script out json
  if [ -z "${BASE_BRANCH}" ]; then
    echo "submit-review: could not run $1 (BASE_BRANCH is empty)" >&2
    return 1
  fi
  script=$(lib_path "$1") || return 1
  if ! out=$(BASE_BRANCH="${BASE_BRANCH}" SCOPE="${REVIEW_SCOPE_VAL}" SINCE="${REVIEW_SINCE_VAL}" \
      SCOPE_PATHS="${REVIEW_PATHS_VAL}" lib_run "${script}"); then
    echo "submit-review: $1 exited non-zero" >&2
    return 1
  fi
  json=$(printf '%s\n' "${out}" | sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' | sed '1d;$d')
  if [ -z "${json}" ] || ! printf '%s' "${json}" | jq -e 'type == "object"' >/dev/null 2>&1; then
    echo "submit-review: no readable FLOW_OUTPUT block in $1's output" >&2
    return 1
  fi
  printf '%s\n' "${json}"
}

# has_marker JSON MARKER — "true" or "false"; "unknown" when JSON is empty.
has_marker() {
  [ -n "$1" ] || { echo unknown; return 0; }
  printf '%s' "$1" | jq -r --arg m "$2" 'if ((.markers // []) | index($m)) != null then "true" else "false" end' 2>/dev/null \
    || echo unknown
}

REVIEW_SKIPPED_SECTION=""
REVIEW_SKIPPED_COUNT=0
REVIEW_REVIEWER_TOTAL=0
REVIEW_INCOMPLETE="false"
if [ "${SHOW_SKIPPED_REVIEWERS}" = "true" ]; then
  FILE_TYPES_JSON=$(run_detector detect-file-types) || FILE_TYPES_JSON=""
  WORKFLOW_JSON=$(run_detector detect-workflow-changes) || WORKFLOW_JSON=""
  DETECT_CONTEXT=""
  [ -n "${FILE_TYPES_JSON}" ] && DETECT_CONTEXT=$(printf '%s' "${FILE_TYPES_JSON}" | jq -r '.context // ""' 2>/dev/null || true)
  review_skipped_reviewers "$(echo "${PRIOR_OUTPUT}" | jq -r '.reviewed_by // ""')" \
    "$(has_marker "${FILE_TYPES_JSON}" has_code_changes)" \
    "$(has_marker "${FILE_TYPES_JSON}" has_security_changes)" \
    "$(has_marker "${WORKFLOW_JSON}" has_workflow_changes)" \
    "${DETECT_CONTEXT}"
fi

# ---------------------------------------------------------------------------
# 2. No-op on dry run
# ---------------------------------------------------------------------------
# Dry runs must never file issues: this exit has to stay before step 4 (#3090).
if [ "${DRY_RUN:-false}" = "true" ]; then
  echo "DRY_RUN=true — would submit formal GitHub review for PR #${PR_NUMBER}."
  echo "TICKET_SOURCE_ID: ${TICKET_SOURCE_ID:-<not set>}"
  echo "CONDUCTOR_REPO:   ${CONDUCTOR_REPO:-<not set>}"
  echo "file_off_diff:    ${FILE_OFF_DIFF_ENABLED}"
  echo "delivery:         ${DELIVERY}"
  echo "reviewed_by:"
  echo "${PRIOR_OUTPUT}" | jq -r '.reviewed_by // ""'
  echo "carried_reviewers:"
  echo "${PRIOR_OUTPUT}" | jq -c '.carried_reviewers // []'
  echo "blocking_findings:"
  echo "${PRIOR_OUTPUT}" | jq '.blocking_findings // []'
  echo "answered_findings:"
  echo "${PRIOR_OUTPUT}" | jq '.answered_findings // []'
  echo "decided_findings:"
  echo "${PRIOR_OUTPUT}" | jq '.decided_findings // []'
  echo "off_diff_findings:"
  echo "${PRIOR_OUTPUT}" | jq '.off_diff_findings // []'
  echo "in_pr_off_diff_findings:"
  echo "${PRIOR_OUTPUT}" | jq '.in_pr_off_diff_findings // []'
  echo "off_diff_duplicates:"
  echo "${PRIOR_OUTPUT}" | jq '.off_diff_duplicates // []'
  echo "nonblocking_warnings:"
  echo "${PRIOR_OUTPUT}" | jq '.nonblocking_warnings // []'
  echo "unverified_findings:"
  echo "${PRIOR_OUTPUT}" | jq '.unverified_findings // []'
  echo "skipped_reviewers: ${SHOW_SKIPPED_REVIEWERS} (${REVIEW_SKIPPED_COUNT} of ${REVIEW_REVIEWER_TOTAL} skipped, incomplete: ${REVIEW_INCOMPLETE})"
  printf '%s' "${REVIEW_SKIPPED_SECTION}"
  echo "since_last_review: ${SHOW_SINCE_LAST_REVIEW}"
  echo "coverage:          ${SHOW_COVERAGE}"
  exit 0
fi

# ---------------------------------------------------------------------------
# 2a. The reviewed commit and the PR head, and a reviewed commit that was never pushed (#4170)
# ---------------------------------------------------------------------------
# REVIEW_HEAD is the commit the reviewers diffed (#3860); PR_HEAD_NOW is read once here and
# reused by the stale check before step 6. When the PR head is a strict ancestor of the reviewed
# commit, the local branch is ahead of the PR: the reviewers read commits that were never pushed
# (iterate-pr's post-rebase lint-fix did this before #4170). GitHub refuses a review anchored to
# a commit the PR doesn't have, so fail here, before dismissing the earlier review or filing
# off-diff issues for a review that is never posted. Both deliveries. A PR head that is newer
# than the reviewed commit, unrelated to it or unreadable keeps the stale path below.
REVIEW_HEAD_VAL="${REVIEW_HEAD:-}"
[[ "${REVIEW_HEAD_VAL}" =~ ^[0-9a-fA-F]{40}$ ]] || REVIEW_HEAD_VAL=""
REVIEW_HEAD_VAL=$(printf '%s' "${REVIEW_HEAD_VAL}" | tr 'A-F' 'a-f')
PR_HEAD_NOW=$(gh_retry gh pr view "${PR_NUMBER}" --json headRefOid -q .headRefOid 2>/dev/null || true)
[[ "${PR_HEAD_NOW}" =~ ^[0-9a-fA-F]{40}$ ]] || PR_HEAD_NOW=""
PR_HEAD_NOW=$(printf '%s' "${PR_HEAD_NOW}" | tr 'A-F' 'a-f')
if [ -n "${REVIEW_HEAD_VAL}" ] && [ -n "${PR_HEAD_NOW}" ] && [ "${PR_HEAD_NOW}" != "${REVIEW_HEAD_VAL}" ] \
  && git cat-file -e "${PR_HEAD_NOW}^{commit}" 2>/dev/null \
  && git merge-base --is-ancestor "${PR_HEAD_NOW}" "${REVIEW_HEAD_VAL}" 2>/dev/null; then
  ahead=$(git rev-list --count "${PR_HEAD_NOW}..${REVIEW_HEAD_VAL}" 2>/dev/null || echo "?")
  echo "Unpushed review: the reviewed commit ${REVIEW_HEAD_VAL:0:7} was never pushed; the PR head ${PR_HEAD_NOW:0:7} is behind it (${ahead} commit(s))." >&2
  echo "No review was posted: GitHub refuses a review anchored to a commit the PR doesn't have. No earlier review was dismissed and no issue was filed." >&2
  echo "To continue: push the branch, then resume the root run (conductor_resume_run, from_step) with --from-step set to its own step that was running when it stopped: the outermost call that led here. A plain resume fails again here." >&2
  echo "  for example: --from-step workflow:iterate-pr (inside iterate-pr), --from-step workflow:review-pr (a run that called review-pr itself)" >&2
  exit 1
fi

# ---------------------------------------------------------------------------
# 3. List the earlier conductor reviews, dismissed after the new one is posted in step 6b
#    (comment delivery: the earlier review comments, folded after the post in step 6a)
# ---------------------------------------------------------------------------
OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner)

# Check every text this run will post before anything changes on the PR (#4176). The review
# body and the off-diff and warning issues are built from the whole of PRIOR_OUTPUT (findings,
# summary, answered replies, decided and unverified findings, suggestions), so every string in
# it is checked, not a chosen few that could drift from what is posted. This check stops a
# refused run before any issue is filed: no earlier review dismissed, no issue filed, no review
# posted. The check of the built body at step 6, which also covers the text this script adds
# (carried, coverage, since-last-review and hook lines), gates the post. The earlier review is
# dismissed only after the post (step 6b, #4213), so a refusal there leaves it standing.
PRE_CHECK_TEXT=$(echo "${PRIOR_OUTPUT}" | jq -r '[.. | strings] | join("\n")')
if ! check_text_string_before_post "${OWNER_REPO:-}" "${PRE_CHECK_TEXT}"; then
  echo "No review was posted on PR #${PR_NUMBER}: the findings name a private registered repo (${CHECK_TEXT_MATCHES}). Reword them (docs/private-names.md) and resume. No earlier review was dismissed and no issue was filed." >&2
  exit 1
fi

EARLIER_COMMENT_IDS=""
if [ "${DELIVERY}" = "comment" ]; then
  # Only trusted, not yet folded conductor comments: anyone can post the marker, and folding
  # someone else's comment isn't this step's business.
  if EARLIER_JSON=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}"); then
    EARLIER_COMMENT_IDS=$(printf '%s' "${EARLIER_JSON}" | jq -r --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
      .[] | select(.state != "DISMISSED") | select(trusted_author($bots)) | .node_id // empty' 2>/dev/null || true)
  else
    echo "Warning: could not list conductor review comments on PR #${PR_NUMBER}; earlier ones are not folded" >&2
  fi
fi

# Only APPROVED and CHANGES_REQUESTED reviews can be dismissed. GitHub rejects
# DISMISSED ones ("Can not dismiss a dismissed pull request review") and
# COMMENTED ones, so skip them rather than log an expected error every round.
# They are listed here, before the post, so the new review (same marker, same states) is never
# in the list: the `gh pr review` fallback gives no id to leave out. Step 6b dismisses them
# after the post (#4213), so a refused or failed post leaves the earlier review standing.
# A failed listing or dismissal doesn't stop the new review from being posted,
# but it's reported: a stale CHANGES_REQUESTED review left on the PR can block
# the merge. gh_retry writes gh's error to stderr.
REVIEW_IDS=""
if [ "${DELIVERY}" = "comment" ]; then
  :
elif ! REVIEW_IDS=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews" \
  --jq '.[] | select((.body | contains("<!-- conductor-review -->"))
                     and (.state == "APPROVED" or .state == "CHANGES_REQUESTED")) | .id'); then
  echo "Warning: could not list conductor reviews on PR #${PR_NUMBER}; earlier reviews are not dismissed" >&2
  REVIEW_IDS=""
fi

# ---------------------------------------------------------------------------
# 4. File off-diff issues, and the non-blocking warnings (#3722)
# ---------------------------------------------------------------------------
OFF_DIFF_FINDINGS=$(echo "${PRIOR_OUTPUT}" | jq -c '.off_diff_findings // []')
FINDING_COUNT=$(echo "${OFF_DIFF_FINDINGS}" | jq 'length')
# A warning has no title: take the message's first sentence, without the suggested fix, cut to
# 80 characters.
NONBLOCKING_WARNINGS=$(echo "${PRIOR_OUTPUT}" | jq -c '
  [ (.nonblocking_warnings // [])[]? | objects
    | . + {title: ((.message // "") | tostring | sub(" Suggested fix: .*$"; "")
                   | (capture("^(?<s>.*?[.!?])(\\s|$)").s // .)
                   | if length > 80 then .[0:79] + "…" else . end
                   | if . == "" then "Review warning" else . end)} ]')
WARNING_COUNT=$(echo "${NONBLOCKING_WARNINGS}" | jq 'length')

# Everything the review body says is known before an issue is filed, except the links to the
# issues filed below. Count what step 4 won't file and list the off-diff findings it won't file
# now, so step 5 builds the body first (#4213).
UNFILED_NO_LOCATION=0
if [ "${FILE_OFF_DIFF_ENABLED}" = "true" ] && [ "${WARNING_COUNT}" -gt 0 ]; then
  UNFILED_NO_LOCATION=$(echo "${NONBLOCKING_WARNINGS}" | jq '[.[] | select((.file // "") == "")] | length')
fi
UNFILED_OFF_DIFF=""
if [ "${FILE_OFF_DIFF_ENABLED}" != "true" ] && [ "${FINDING_COUNT}" -gt 0 ]; then
  UNFILED_OFF_DIFF=$(echo "${OFF_DIFF_FINDINGS}" | jq -r '
    .[] | "- **\(.severity)** `\(.file):\(.line)` (\(.reviewer)) — \(.title): \(.message)"
  ')
fi
FILED_ISSUES=""
FILED_WARNINGS=""

# ---------------------------------------------------------------------------
# 5. Build complete review body programmatically
# ---------------------------------------------------------------------------
# Approve only when nothing blocking survives the off-diff filter (step 1b)
# AND the aggregator didn't block for a reason the filter can't see. A
# finding with no file (a reviewer with unreadable output, or one that didn't
# approve but listed nothing) is never dropped as off-diff (#3299): it used to
# be, and an unreadable reviewer then produced an APPROVE.
#
# The filter can still legitimately drop every finding (all hallucinated
# off-diff files); then the aggregator's overall_approved is stale, and the
# filtered count wins, as before.
HAS_BLOCKING_CHECK=$(echo "${PRIOR_OUTPUT}" | jq -r 'if (.blocking_findings // [] | length) > 0 then "true" else "false" end')
DROPPED_ALL=$(echo "${PRIOR_OUTPUT}" | jq -r 'if (.blocking_findings_dropped // 0) > 0 and (.blocking_findings // [] | length) == 0 then "true" else "false" end')
AGGREGATOR_APPROVED=$(echo "${PRIOR_OUTPUT}" | jq -r 'if .overall_approved == true then "true" else "false" end')
if [ "${HAS_BLOCKING_CHECK}" = "true" ]; then
  OVERALL_APPROVED="false"
elif [ "${AGGREGATOR_APPROVED}" = "true" ] || [ "${DROPPED_ALL}" = "true" ]; then
  OVERALL_APPROVED="true"
else
  # The aggregator blocked but listed no finding at all: never approve.
  OVERALL_APPROVED="false"
  echo "Warning: the aggregator reported overall_approved=false with no blocking findings; not approving." >&2
fi

if [ "${SHOW_SKIPPED_REVIEWERS}" = "true" ]; then
  HEADING=$(review_heading "${OVERALL_APPROVED}" "${REVIEW_INCOMPLETE}" "${REVIEW_SKIPPED_COUNT}" "${REVIEW_REVIEWER_TOTAL}")
elif [ "${OVERALL_APPROVED}" = "true" ]; then
  HEADING="## Conductor Review Swarm — All Clear"
else
  HEADING="## Conductor Review Swarm — Changes Requested"
fi

# Build compact reviewed-by line. A disputed-only re-review (#3720) marks the reviewers the
# aggregator carried from the previous review; the payload below keeps the plain list.
REVIEWED_BY=$(echo "${PRIOR_OUTPUT}" | jq -r '
  [ (.carried_reviewers // [])[]? | strings ] as $c
  | (.reviewed_by // "") | tostring
  | if ($c | length) == 0 then .
    else split(", ") | map(. as $n | if ($c | index($n)) != null then $n + " (carried)" else $n end)
         | join(", ") end')
CARRIED_LINE=$(echo "${PRIOR_OUTPUT}" | jq -r '
  [ (.carried_reviewers // [])[]? | strings ] as $c
  | if ($c | length) == 0 then ""
    else "**Carried from the previous review** (\((.carried_from.head // "") | tostring | .[0:8]), same commit, not re-run): \($c | join(", "))"
    end')

REVIEW_BODY="${HEADING}

**Reviewed by:** ${REVIEWED_BY}"
if [ -n "${CARRIED_LINE}" ]; then
  REVIEW_BODY="${REVIEW_BODY}
${CARRIED_LINE}"
fi

# What this review covered (#3665, ios-app#581): the whole PR, or the commits since the
# last review, with the commit and file counts. A review limited to some files (#4211) counts
# only those, so the base's own files don't swell the count.
if [ "${SHOW_COVERAGE}" = "true" ]; then
  SCOPE_COMMITS=""
  SCOPE_FILES=""
  SCOPE_PATHSPEC=()
  SCOPE_LIMITED=""
  if [ "${REVIEW_PATHS_VAL}" != "[]" ]; then
    SCOPE_LIMITED="paths"
    while IFS= read -r -d '' scope_path; do
      SCOPE_PATHSPEC+=(":(literal)${scope_path}")
    done < <(printf '%s' "${REVIEW_PATHS_VAL}" | jq -j '.[] | . + "\u0000"')
  fi
  if [ "${REVIEW_SCOPE_VAL}" = "incremental" ]; then
    if [[ "${REVIEW_SINCE_VAL}" =~ ^[0-9a-fA-F]{7,40}$ ]]; then
      # A failed git call leaves the count empty (left out of the Scope line), never "0".
      if ! SCOPE_COMMITS=$(git rev-list --count "${REVIEW_SINCE_VAL}..HEAD"); then
        echo "Warning: could not count the commits since ${REVIEW_SINCE_VAL}" >&2
        SCOPE_COMMITS=""
      fi
      if ! scope_names=$(git diff --name-only "${REVIEW_SINCE_VAL}" HEAD ${SCOPE_PATHSPEC[@]+-- "${SCOPE_PATHSPEC[@]}"}); then
        echo "Warning: could not count the files since ${REVIEW_SINCE_VAL}" >&2
        SCOPE_FILES=""
      else
        SCOPE_FILES=$(printf '%s\n' "${scope_names}" | grep -c . || true)
      fi
    fi
  elif [ -n "${BASE_BRANCH}" ]; then
    SCOPE_FILES="${DIFF_FILE_COUNT}"
  fi
  SCOPE_LINE=$(review_scope_line "${REVIEW_SCOPE_VAL}" "${REVIEW_SINCE_VAL}" "${SCOPE_COMMITS}" "${SCOPE_FILES}" "${SCOPE_LIMITED}")
  if [ -n "${SCOPE_LINE}" ]; then
    REVIEW_BODY="${REVIEW_BODY}
${SCOPE_LINE}"
  fi
fi

# How each blocking finding of the previous round ended (#3665, ios-app#641). The previous
# round comes from fetch-previous-round's entry in PRIOR_CONTEXTS, picked as
# aggregate-reviews.sh picks it (the latest one: inside iterate-pr's loop the contexts hold
# every earlier iteration). Too large for the environment, the history arrives as
# PRIOR_CONTEXTS_FILE (#4413); a file that can't be read leaves the section out, as unreadable
# JSON does.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || {
  echo "Warning: could not read the previous round from PRIOR_CONTEXTS_FILE; leaving out the 'Since the last review' section" >&2
  PRIOR_CONTEXTS=""
}
if [ "${SHOW_SINCE_LAST_REVIEW}" = "true" ] && [ -n "${PRIOR_CONTEXTS:-}" ] \
    && [[ "${PRIOR_CONTEXTS}" != *"{{"* ]] \
    && jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  PREV_ROUND=$(jq -c '
    def json_obj: strings | try fromjson catch empty | objects;
    def parsed:
      ((.structured_output // empty) | json_obj)
      // ((.context // empty) | json_obj)
      // null;
    . as $all
    | ([ $all[] | select(.step == "fetch-previous-round") ] | last // null | if . == null then {} else (parsed // {}) end) as $pf
    | (if ($pf.previous_available // "") == "true" and (($pf.previous_blocking // null) | type) == "array"
       then [ $pf.previous_blocking[] | objects | select(((.file // "") | tostring) != "") ] else [] end) as $prev
    | {findings: $prev, head: (($pf.previous_head // "") | tostring)}' <<< "${PRIOR_CONTEXTS}") || {
    echo "Warning: could not read the previous round from PRIOR_CONTEXTS; leaving out the 'Since the last review' section" >&2
    PREV_ROUND=""
  }
  if [ -n "${PREV_ROUND}" ] && [ "$(echo "${PREV_ROUND}" | jq '.findings | length')" -gt 0 ]; then
    PREV_HEAD=$(echo "${PREV_ROUND}" | jq -r '.head')
    SINCE_SECTION=""
    while IFS= read -r finding; do
      SINCE_SECTION="${SINCE_SECTION}$(since_review_entry "${finding}" "${PRIOR_OUTPUT}" "${PREV_HEAD}")
"
    done < <(echo "${PREV_ROUND}" | jq -c '.findings[] | del(.diff, .head_excerpt)')
    REVIEW_BODY="${REVIEW_BODY}

### Since the last review
${SINCE_SECTION}"
  fi
fi

# Say who was skipped and why, so a partial review never reads as a full pass
if [ -n "${REVIEW_SKIPPED_SECTION}" ]; then
  INCOMPLETE_NOTE=""
  if [ "${REVIEW_INCOMPLETE}" = "true" ]; then
    INCOMPLETE_NOTE="
This review is incomplete: do not treat it as approval. Fix the cause and re-run review-pr.
"
  fi
  REVIEW_BODY="${REVIEW_BODY}

### Skipped reviewers
${REVIEW_SKIPPED_SECTION}${INCOMPLETE_NOTE}"
fi

# A PR that changes the review pipeline was reviewed by its own changes; such a review gets a
# notice and isn't counted as an approval (#3293). review-pr's pipeline-notice step computes the
# notice (lib-review-notice.sh) and passes it in as REVIEW_NOTICE / REVIEW_NOTICE_WITHHOLD, so an
# overriding submit-review.sh gets it too (#3641). Compute it here only when the flag is missing
# or a placeholder: an older review-pr.wf override that doesn't pass it.
if [ "${REVIEW_NOTICE_WITHHOLD:-}" = "true" ] || [ "${REVIEW_NOTICE_WITHHOLD:-}" = "false" ]; then
  REVIEW_NOTICE="${REVIEW_NOTICE:-}"
else
  review_notice "${BASE_BRANCH:-}"
fi
WITHHOLD_APPROVAL="${REVIEW_NOTICE_WITHHOLD}"
if [ -n "${REVIEW_NOTICE}" ]; then
  REVIEW_BODY="${REVIEW_BODY}

${REVIEW_NOTICE}"
fi

# The commit this review covers: REVIEW_HEAD, the commit the reviewers diffed, captured by
# review-scope.sh before they ran (#3860). The formal review is posted with it as commit_id
# (step 6); a review comment has no commit_id, so the readers take it from the marker appended
# below (lib-review-delivery.sh, #3626). Carried in both deliveries. REVIEW_HEAD_VAL and
# PR_HEAD_NOW are read in step 2a.
REVIEW_STALE="false"
REVIEW_STALE_REASON=""
if [ -n "${REVIEW_HEAD_VAL}" ]; then
  REVIEWED_SHA="${REVIEW_HEAD_VAL}"
  if [ -z "${PR_HEAD_NOW}" ]; then
    # Fail closed, like the self-review notice (#3293): an unconfirmed head never gets an approval.
    REVIEW_STALE="true"
    REVIEW_STALE_REASON="could not confirm the PR head when the review was posted"
  elif [ "${PR_HEAD_NOW}" != "${REVIEW_HEAD_VAL}" ]; then
    REVIEW_STALE="true"
    REVIEW_STALE_REASON="the PR head moved from ${REVIEW_HEAD_VAL:0:7} to ${PR_HEAD_NOW:0:7} while the reviewers ran"
  fi
else
  # An older review-pr.wf or review-scope.sh override that doesn't pass review_head.
  echo "Warning: REVIEW_HEAD is not set (an older review-pr.wf or review-scope.sh override?); recording the PR head read now as the reviewed commit, which may include commits pushed while the reviewers ran (#3860)." >&2
  REVIEWED_SHA="${PR_HEAD_NOW}"
  if [ -z "${REVIEWED_SHA}" ]; then
    REVIEWED_SHA=$(git rev-parse HEAD 2>/dev/null || true)
  fi
  [[ "${REVIEWED_SHA}" =~ ^[0-9a-fA-F]{40}$ ]] || REVIEWED_SHA=""
fi

# stale_review_section SHA REASON — the visible notice on a stale review (#3860).
stale_review_section() {
  printf '### Stale review\nThis review covers `%s` only: %s. It is not an approval; the commits after it need a review.\n' \
    "${1:0:7}" "$2"
}
if [ "${REVIEW_STALE}" = "true" ]; then
  echo "Stale review: ${REVIEW_STALE_REASON}. Posting it anchored to ${REVIEWED_SHA:0:7}, never as an approval." >&2
  REVIEW_BODY="${REVIEW_BODY}

$(stale_review_section "${REVIEWED_SHA}" "${REVIEW_STALE_REASON}")"
fi

# A repo's own sections (#3665): review-body-sections.sh in the repo's scripts (the base ships
# none), for what only the repo knows, such as the result of its hook-before-review check.
# Its stdout goes here, before the findings; output past HOOK_MAX_CHARS is cut. Like all visible
# text, it is defused below, before the markers. A failing hook is a warning, never a failure, and
# so is a lookup that fails for any reason but the hook not being there (two files for it).
HOOK_MAX_CHARS=20000
if HOOK_SCRIPT=$(lib_path review-body-sections 2>&1); then # lib_path-optional
  REVIEW_DATA_FILE=$(mktemp "${TMPDIR:-/tmp}/conductor_review_data.XXXXXXXXXX")
  echo "${PRIOR_OUTPUT}" > "${REVIEW_DATA_FILE}"
  echo "Running the repo's review body sections hook: ${HOOK_SCRIPT}"
  if HOOK_OUT=$(PR_NUMBER="${PR_NUMBER}" BASE_BRANCH="${BASE_BRANCH}" SCOPE="${REVIEW_SCOPE_VAL}" \
      SINCE="${REVIEW_SINCE_VAL}" SCOPE_PATHS="${REVIEW_PATHS_VAL}" REVIEWED_SHA="${REVIEWED_SHA}" OVERALL_APPROVED="${OVERALL_APPROVED}" \
      DELIVERY="${DELIVERY}" REVIEW_DATA_FILE="${REVIEW_DATA_FILE}" lib_run "${HOOK_SCRIPT}"); then
    if [ "${#HOOK_OUT}" -gt "${HOOK_MAX_CHARS}" ]; then
      echo "Warning: review-body-sections.sh printed ${#HOOK_OUT} characters; keeping the first ${HOOK_MAX_CHARS}." >&2
      HOOK_OUT="${HOOK_OUT:0:${HOOK_MAX_CHARS}}"
    fi
    if [ -n "${HOOK_OUT}" ]; then
      REVIEW_BODY="${REVIEW_BODY}

${HOOK_OUT}"
    fi
  else
    echo "Warning: review-body-sections.sh exited non-zero; its sections are left out of the review." >&2
  fi
  rm -f "${REVIEW_DATA_FILE}"
elif [[ "${HOOK_SCRIPT}" != *"review-body-sections not found"* ]]; then
  # On failure HOOK_SCRIPT holds lib_path's message.
  echo "Warning: the review-body-sections hook did not run; its sections are left out of the review. ${HOOK_SCRIPT}" >&2
fi

# Findings only a person can clear (#3986): an uncited removed or flipped test. This section says
# how to clear them; when nothing else blocks, the review is a COMMENT (step 6).
SIGN_OFF_COUNT=$(echo "${PRIOR_OUTPUT}" | jq "${FINDINGS_JQ_DEFS}"'(open_blocking | map(select(is_sign_off))) | length' 2>/dev/null || echo 0)
[[ "${SIGN_OFF_COUNT}" =~ ^[0-9]+$ ]] || SIGN_OFF_COUNT=0
NEEDS_SIGN_OFF="false"  # true when only sign-off findings block
if [ "${OVERALL_APPROVED}" != "true" ] && [ "${SIGN_OFF_COUNT}" -gt 0 ]; then
  OTHER_COUNT=$(echo "${PRIOR_OUTPUT}" | jq "${FINDINGS_JQ_DEFS}"'(open_blocking | map(select(is_sign_off | not))) | length' 2>/dev/null || echo 1)
  if [ "${OTHER_COUNT}" = "0" ]; then
    NEEDS_SIGN_OFF="true"
    SIGN_OFF_NOTE="This is a decision for a person, not a defect, so the review is a comment, not a change request."
  else
    SIGN_OFF_NOTE="This is a decision for a person; the other blocking findings are separate and still need fixing."
  fi
  SIGN_OFF_SECTION=$(echo "${PRIOR_OUTPUT}" | jq -r --arg note "${SIGN_OFF_NOTE}" "${FINDINGS_JQ_DEFS}"'
    "\n### Needs a person'"'"'s sign-off (\((open_blocking | map(select(is_sign_off))) | length))\n",
    "This PR removes or flips these tests, and nothing cites the decision that the behaviour they pinned goes. \($note) Agents do not add citations.\n",
    ((open_blocking | map(select(is_sign_off)))[] | "- \(where): \(.message // "" | short)"),
    "\nTo clear them, a person either:",
    "- cites, in the PR description, the issue or commit that decided each behaviour goes, then re-runs review-pr;",
    "- replies on the PR naming the test file, to accept the removal;",
    "- or approves at iterate-pr'"'"'s review gate, which accepts these findings at this commit.",
    "\nA test accepted by a reply or at the gate is not asked about again on this PR while it stays removed or flipped."
  ')
  REVIEW_BODY="${REVIEW_BODY}
${SIGN_OFF_SECTION}"
fi

# Append blocking findings section if any
if [ "${HAS_BLOCKING_CHECK}" = "true" ]; then
  BLOCKING_SECTION=$(echo "${PRIOR_OUTPUT}" | jq -r '
    "\n### Blocking findings (\(.blocking_findings // [] | length))\n",
    (
      [(.blocking_findings // []) | group_by(.reviewer)[] |
        . as $group |
        "<details>\n<summary><b>\($group[0].reviewer)</b> — \($group | length) \(if ($group | length) == 1 then "issue" else "issues" end)</summary>\n",
        ($group[] | "- **\(.severity)** \(if (.file // "") == "" then "" else "`\(.file):\(.line)` — " end)\(.message)\(if (.also_raised_by // []) | length > 0 then " (also raised by \(.also_raised_by | join(", ")))" else "" end)"),
        "</details>"
      ] | .[]
    )
  ')
  REVIEW_BODY="${REVIEW_BODY}
${BLOCKING_SECTION}"
fi

# Append findings set aside because a PR reply already answered them
if [ "$(echo "${PRIOR_OUTPUT}" | jq '.answered_findings // [] | length')" -gt 0 ]; then
  ANSWERED_SECTION=$(echo "${PRIOR_OUTPUT}" | jq -r '
    "\n### Previously answered (\(.answered_findings | length), not blocking)\n",
    ((.answered_findings)[] | "- **\(.severity)** `\(.file):\(.line)` (\(.reviewer)) — \(.message)\n  - Answered by \(.answered_by): \(.reply)")
  ')
  REVIEW_BODY="${REVIEW_BODY}
${ANSWERED_SECTION}"
fi

# Sign-off findings about tests a person accepted earlier on this PR (#4312).
if [ "$(echo "${PRIOR_OUTPUT}" | jq '.accepted_sign_offs // [] | length')" -gt 0 ]; then
  ACCEPTED_SECTION=$(echo "${PRIOR_OUTPUT}" | jq -r "${FINDINGS_JQ_DEFS}"'
    "\n### Accepted by a person (\(.accepted_sign_offs | length), not blocking)\n",
    ((.accepted_sign_offs)[] | .line = lineno
      | "- \(where): \(.message // "" | short)\n  - Accepted by \(.accepted_by) at \(.accepted_commit)")
  ')
  REVIEW_BODY="${REVIEW_BODY}
${ACCEPTED_SECTION}"
fi

# Previous-round findings review-reply-check couldn't confirm fixed, in a file that changed or
# with the fix possibly in another file (#3783), that the reviewer which raised them didn't raise
# again this round (#3749). The aggregator never
# puts a Security or critical finding here.
if [ "$(echo "${PRIOR_OUTPUT}" | jq '.unverified_findings // [] | length')" -gt 0 ]; then
  UNVERIFIED_SECTION=$(echo "${PRIOR_OUTPUT}" | jq -r '
    "\n### Possibly fixed, not re-raised (\(.unverified_findings | length), not blocking)\n",
    ((.unverified_findings)[] | "- **\(.severity)** `\(.file):\(.line)` (\(.reviewer)) — \(.message)"
      + (if ((.reason // "") | tostring) != "" then "\n  - Reply check: \(.reason)" else "" end))
  ')
  REVIEW_BODY="${REVIEW_BODY}
${UNVERIFIED_SECTION}"
fi

# Findings that only dispute a decision the user made at the plan gate (#3484). No Security
# re-promotion as for answered findings: a gate decision is the user's, a PR reply is untrusted.
if [ "$(echo "${PRIOR_OUTPUT}" | jq '.decided_findings // [] | length')" -gt 0 ]; then
  DECIDED_SECTION=$(echo "${PRIOR_OUTPUT}" | jq -r '
    "\n### Disputes a decision made at the plan gate (\(.decided_findings | length), not blocking)\n",
    ((.decided_findings)[] | "- **\(.severity)** `\(.file):\(.line)` (\(.reviewer), decision \(.decision)) — \(.message)")
  ')
  REVIEW_BODY="${REVIEW_BODY}
${DECIDED_SECTION}"
fi


# finish_review_body — completes REVIEW_BODY (everything built above) with the warnings and issue
# sections, the markers and the data payload, and writes it to REVIEW_BODY_FILE. It runs twice
# (#4213): before step 4, with no issue filed yet, to check the whole body; and after it, with the
# links to the filed issues. The filed issues' titles and messages are in PRIOR_OUTPUT, which the
# first check covers, and each is checked on its own before it is created.
REVIEW_BODY_HEAD="${REVIEW_BODY}"
finish_review_body() {
REVIEW_BODY="${REVIEW_BODY_HEAD}"


# Warnings that don't block under `[review] warnings_block = false` (#3722); a filed one links its
# issue.
if [ "${WARNING_COUNT}" -gt 0 ]; then
  WARNINGS_SECTION="
### Warnings (not blocking) (${WARNING_COUNT})
"'`[review] warnings_block = false` in this repo: these do not block approval.'"
$(echo "${NONBLOCKING_WARNINGS}" | jq -r '.[]
  | "- **warning** \(if (.file // "") == "" then "" else "`\(.file):\(.line)` " end)(\(.reviewer)) — \(.message)\(if (.also_raised_by // []) | length > 0 then " (also raised by \(.also_raised_by | join(", ")))" else "" end)"')"
  if [ -n "${FILED_WARNINGS}" ]; then
    WARNINGS_SECTION="${WARNINGS_SECTION}

Filed as follow-up issues:
${FILED_WARNINGS}"
  fi
  if [ "${UNFILED_NO_LOCATION}" -gt 0 ]; then
    WARNINGS_SECTION="${WARNINGS_SECTION}

Not filed as issues (no file location): ${UNFILED_NO_LOCATION}"
  fi
  REVIEW_BODY="${REVIEW_BODY}
${WARNINGS_SECTION}"
fi

if [ -n "${FILED_ISSUES}" ]; then
  REVIEW_BODY="${REVIEW_BODY}

### Off-diff findings (filed as issues, not blocking this PR)
${FILED_ISSUES}"
fi

if [ -n "${UNFILED_OFF_DIFF}" ]; then
  REVIEW_BODY="${REVIEW_BODY}

### Off-diff findings (not filed as issues, not blocking this PR)
${UNFILED_OFF_DIFF}"
fi

if [ -n "${IN_PR_OFF_DIFF}" ]; then
  REVIEW_BODY="${REVIEW_BODY}

### Notes on code this PR added (reported as off-diff, not filed, not blocking)
${IN_PR_OFF_DIFF}"
fi

# All visible text goes above this line; only conductor markers go below it. The text comes from
# agents, PR replies and the repo's hook, so "<!--" is defused once over the whole body: a marker
# forged in any of it can't pass for one of the real ones (#3787). LC_ALL=C: BSD sed fails on an
# invalid byte in a UTF-8 locale.
REVIEW_BODY=$(printf '%s' "${REVIEW_BODY}" | LC_ALL=C sed 's/<!--/\&lt;!--/g')

REVIEW_BODY="${REVIEW_BODY}

<!-- conductor-review -->"

if [ -n "${REVIEWED_SHA}" ]; then
  REVIEW_BODY="${REVIEW_BODY}

<!-- conductor-review-commit: ${REVIEWED_SHA} -->"
else
  echo "Warning: could not resolve the reviewed commit; the review carries no commit marker." >&2
fi

# Machine-readable payload for review reuse (#3307). Built from the final,
# post-adjustment findings so it matches what this review says. base64 keeps a
# "-->" inside a message from closing the comment. Never fails the step.
if REVIEW_PAYLOAD=$(echo "${PRIOR_OUTPUT}" | jq -r \
  --arg scope "${REVIEW_SCOPE_VAL}" --arg since "${REVIEW_SINCE_VAL}" --argjson paths "${REVIEW_PATHS_VAL}" \
  --argjson approved "${OVERALL_APPROVED}" --argjson incomplete "${REVIEW_INCOMPLETE}" '
  {v: 1, scope: $scope, since: $since, paths: $paths, overall_approved: $approved, incomplete: $incomplete,
   reviewed_by: (.reviewed_by // ""), summary: (.summary // ""),
   blocking_findings: (.blocking_findings // []),
   answered_findings: (.answered_findings // []),
   decided_findings: (.decided_findings // []),
   nonblocking_warnings: (.nonblocking_warnings // []),
   unverified_findings: (.unverified_findings // [])}
  | tojson | @base64' 2>/dev/null) && [ -n "${REVIEW_PAYLOAD}" ]; then
  PAYLOAD_LINE="<!-- conductor-review-data:v1 ${REVIEW_PAYLOAD} -->"
  if [ $(( ${#REVIEW_BODY} + ${#PAYLOAD_LINE} )) -gt 60000 ]; then
    echo "Warning: review body plus review data would exceed GitHub's size cap; leaving the data out, so the next iterate-pr does a full review." >&2
  else
    REVIEW_BODY="${REVIEW_BODY}

${PAYLOAD_LINE}"
  fi
else
  echo "Warning: could not build the review data payload; the next iterate-pr does a full review." >&2
fi

echo "${REVIEW_BODY}" > "${REVIEW_BODY_FILE}"
}

REVIEW_BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/conductor_review_body.XXXXXXXXXX")
REVIEW_REQUEST_FILE=""
trap 'rm -f "${REVIEW_BODY_FILE}" ${REVIEW_REQUEST_FILE:+"${REVIEW_REQUEST_FILE}"}' EXIT

# The whole review is checked before anything changes on the PR (#4176, #4213): text naming a
# private registered repo never goes to a public repo. A refusal, or a check that fails closed,
# leaves the PR as it was: no earlier review dismissed, no issue filed, no review posted.
finish_review_body
if ! check_text_before_post "${OWNER_REPO:-}" "${REVIEW_BODY_FILE}"; then
  echo "No review was posted on PR #${PR_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}). Reword the findings (docs/private-names.md) and resume. No earlier review was dismissed and no issue was filed." >&2
  exit 1
fi


# Labels an off-diff finding may carry. Keep in step with the reviewer label map
# in aggregate-reviews.sh (plus its critical -> bug rule); test-submit-review.sh
# fails when a label there is missing here.
OFF_DIFF_LABEL_ALLOWLIST="refactor security enhancement bug documentation"

# Create a label if it doesn't exist. Failures other than "already exists" are
# logged, not hidden (#3081) — labelling is best-effort and never fails the step.
ensure_label() {
  local name="$1" color="$2" description="${3:-}" err
  if err=$(gh label create "${name}" --color "${color}" --description "${description}" 2>&1); then
    return 0
  fi
  case "${err}" in
    *"already exists"*) ;;
    *) echo "Warning: could not create label ${name}: ${err}" >&2 ;;
  esac
  return 0
}

# file_review_issue KIND_LABEL KIND FINDING — files FINDING (file, line, severity, title, message,
# reviewer, labels) as an issue labelled KIND_LABEL plus its allowlisted labels, unless an open
# issue (EXISTING_ISSUES) already has its "(file:line)" title suffix. KIND names the finding in
# messages ("off-diff"). On success it sets FILED_LINE (a markdown list line), adds the issue to
# EXISTING_ISSUES and returns 0; it returns 1 when the finding is skipped or the create fails.
file_review_issue() {
  local kind_label="$1" kind="$2" finding="$3"
  local FILE LINE SEVERITY TITLE MESSAGE REVIEWER FILE_LINE_REF ALREADY_EXISTS ISSUE_BODY
  local ISSUE_URL ISSUE_NUMBER APPLIED_LABELS MISSING_CSV LABEL_ERR UPSERT_LABELS label ok allowed
  local -a REQUESTED_LABELS LABEL_ARGS MISSING_LABELS
  FILED_LINE=""
  FILE=$(echo "${finding}" | jq -r '.file')
  LINE=$(echo "${finding}" | jq -r '.line')
  SEVERITY=$(echo "${finding}" | jq -r '.severity')
  TITLE=$(echo "${finding}" | jq -r '.title')
  MESSAGE=$(echo "${finding}" | jq -r '.message')
  REVIEWER=$(echo "${finding}" | jq -r '.reviewer')

  # Skip suggestion-severity findings — they appear in PR review body but are not filed as tracked issues
  if [ "${SEVERITY}" = "suggestion" ]; then
    echo "Skipping suggestion-severity ${kind} finding: ${FILE}:${LINE} (not filed as issue)"
    return 1
  fi

  FILE_LINE_REF="${FILE}:${LINE}"

  # Skip if already tracked. Match the parenthesised ref so foo.rs:3 doesn't match foo.rs:38.
  ALREADY_EXISTS=$(echo "${EXISTING_ISSUES}" | jq -r \
    --arg ref "(${FILE_LINE_REF})" \
    '[.[] | select(.title | contains($ref))] | length')

  if [ "${ALREADY_EXISTS}" -gt 0 ]; then
    echo "Skipping already-tracked ${kind} finding: ${FILE_LINE_REF}"
    return 1
  fi

  # Requested labels: the kind label plus the finding's own, each ensured to exist
  REQUESTED_LABELS=("${kind_label}")
  LABEL_ARGS=(--label "${kind_label}")
  while IFS= read -r label; do
    [ -z "${label}" ] && continue
    # Labels come from reviewer agents that read PR content: only allowlisted
    # names are created or applied (#3539). Exact match, no globbing.
    allowed=false
    for ok in ${OFF_DIFF_LABEL_ALLOWLIST}; do
      if [ "${label}" = "${ok}" ]; then allowed=true; break; fi
    done
    if [ "${allowed}" != "true" ]; then
      echo "Warning: ignoring ${kind} label ${label} (not in the allowlist)" >&2
      continue
    fi
    ensure_label "${label}" "ededed"
    REQUESTED_LABELS+=("${label}")
    LABEL_ARGS+=(--label "${label}")
  done < <(echo "${finding}" | jq -r '(.labels // []) | .[]')

  ISSUE_BODY="**Severity:** ${SEVERITY}
**Location:** ${FILE_LINE_REF}
**Found by:** ${REVIEWER}

${MESSAGE}"

  # Text naming a private registered repo isn't filed in a public repo (#4176).
  if ! check_text_string_before_post "${OWNER_REPO:-}" "${TITLE} (${FILE_LINE_REF})
${ISSUE_BODY}"; then
    echo "Warning: did not file ${kind} issue for ${FILE_LINE_REF}: it names a private registered repo (${CHECK_TEXT_MATCHES}) — skipping." >&2
    return 1
  fi
  if ! ISSUE_URL=$(gh issue create \
    --title "${TITLE} (${FILE_LINE_REF})" \
    "${LABEL_ARGS[@]}" \
    --body "${ISSUE_BODY}"); then
    echo "Warning: could not file ${kind} issue for ${FILE_LINE_REF} — skipping." >&2
    return 1
  fi
  ISSUE_URL=$(echo "${ISSUE_URL}" | tail -n 1)

  ISSUE_NUMBER=$(echo "${ISSUE_URL}" | grep -o '[0-9]*$' || true)
  echo "Filed ${kind} issue: ${ISSUE_URL}"

  # Same-run dedup: later findings at this location must not be filed again
  EXISTING_ISSUES=$(echo "${EXISTING_ISSUES}" | jq -c \
    --arg title "${TITLE} (${FILE_LINE_REF})" --arg url "${ISSUE_URL}" \
    '. + [{title: $title, url: $url}]')

  # GitHub silently drops labels on create when the caller lacks push access.
  # Read them back, retry the missing ones, and warn if that fails too (#3081).
  if [ -n "${ISSUE_NUMBER}" ]; then
    APPLIED_LABELS=$(gh issue view "${ISSUE_NUMBER}" --json labels -q '[.labels[].name] | .[]' 2>/dev/null || true)
    MISSING_LABELS=()
    for label in "${REQUESTED_LABELS[@]}"; do
      if ! grep -qxF -- "${label}" <<< "${APPLIED_LABELS}"; then
        MISSING_LABELS+=("${label}")
      fi
    done
    if [ "${#MISSING_LABELS[@]}" -gt 0 ]; then
      MISSING_CSV=$(IFS=,; echo "${MISSING_LABELS[*]}")
      if LABEL_ERR=$(gh issue edit "${ISSUE_NUMBER}" --add-label "${MISSING_CSV}" 2>&1); then
        echo "Applied labels ${MISSING_CSV} to #${ISSUE_NUMBER} after create dropped them"
      else
        echo "Warning: issue #${ISSUE_NUMBER} was created without labels [${MISSING_CSV}]: ${LABEL_ERR}" >&2
        echo "         The reviewer identity likely lacks permission to label issues." >&2
      fi
    fi
  fi

  FILED_LINE="- [#${ISSUE_NUMBER} — ${TITLE}](${ISSUE_URL}) — \`${FILE_LINE_REF}\` (${SEVERITY})"

  # Upsert as a conductor ticket and link to source ticket (best-effort)
  if [ -n "${TICKET_SOURCE_ID:-}" ] && [ -n "${CONDUCTOR_REPO:-}" ] \
      && [[ "${TICKET_SOURCE_ID}" != *"{{"* ]] \
      && [[ "${CONDUCTOR_REPO}" != *"{{"* ]]; then
    UPSERT_LABELS=$(IFS=,; echo "${REQUESTED_LABELS[*]}")

    conductor tickets upsert "${CONDUCTOR_REPO}" \
      --source-type github \
      --source-id "${ISSUE_NUMBER}" \
      --title "${TITLE} (${FILE_LINE_REF})" \
      --state open \
      --body "${ISSUE_BODY}" \
      --url "${ISSUE_URL}" \
      --labels "${UPSERT_LABELS}" \
      --parent "${TICKET_SOURCE_ID}" \
      2>/dev/null || echo "Warning: conductor ticket upsert failed for issue #${ISSUE_NUMBER} (non-fatal)" >&2
  fi
  return 0
}

if [ "${FILE_OFF_DIFF_ENABLED}" = "true" ] && { [ "${FINDING_COUNT}" -gt 0 ] || [ "${WARNING_COUNT}" -gt 0 ]; }; then
  # Fetch ALL open issues for dedup, matching on the "(file:line)" title suffix.
  # Deliberately not filtered by label: the reviewer identity can create issues
  # that GitHub then drops labels from, so a label filter never finds them (#3081).
  if ! EXISTING_ISSUES=$(gh issue list --state open --limit 1000 --json title,url); then
    echo "Warning: could not list open issues for dedup — already-tracked findings may be filed again." >&2
    EXISTING_ISSUES="[]"
  fi

  if [ "${FINDING_COUNT}" -gt 0 ]; then
    ensure_label conductor-off-diff "0075ca" "Finding in unchanged/removed code, not blocking the PR"
    while IFS= read -r finding; do
      if file_review_issue conductor-off-diff off-diff "${finding}"; then
        FILED_ISSUES="${FILED_ISSUES}${FILED_LINE}
"
      fi
    done < <(echo "${OFF_DIFF_FINDINGS}" | jq -c '.[]')
  fi

  if [ "${WARNING_COUNT}" -gt 0 ]; then
    ensure_label conductor-review-warning "fbca04" "Warning from a conductor review, not blocking the PR"
    while IFS= read -r finding; do
      # A warning with no file would share the "(:0)" dedup suffix with every other one, so only
      # the first would be filed. Leave it listed in the section and say so (#3722).
      if [ -z "$(echo "${finding}" | jq -r '.file // ""')" ]; then
        echo "Warning: not filing a warning with no file location." >&2
        continue
      fi
      if file_review_issue conductor-review-warning "non-blocking warning" "${finding}"; then
        FILED_WARNINGS="${FILED_WARNINGS}${FILED_LINE}
"
      fi
    done < <(echo "${NONBLOCKING_WARNINGS}" | jq -c '.[]')
  fi
fi
if [ "${FILE_OFF_DIFF_ENABLED}" != "true" ] && [ "${FINDING_COUNT}" -gt 0 ]; then
  echo "file_off_diff=false — listing ${FINDING_COUNT} off-diff finding(s) in the review body without filing issues."
fi
if [ "${FILE_OFF_DIFF_ENABLED}" != "true" ] && [ "${WARNING_COUNT}" -gt 0 ]; then
  echo "file_off_diff=false — listing ${WARNING_COUNT} non-blocking warning(s) in the review body without filing issues."
fi

# Rebuild the body with the links to the issues just filed. A body that is unchanged was checked.
finish_review_body


# post_formal_review EVENT — post the formal review (APPROVE, REQUEST_CHANGES or COMMENT),
# anchored to REVIEWED_SHA through the reviews API's commit_id (#3860): `gh pr review` always
# takes the PR head at the moment it posts, which may be a commit no reviewer read. The request
# goes in a file, not stdin, so gh_retry can send it again. The response (id, html_url) is kept
# in POSTED_REVIEW_JSON for step 7. GitHub rejects a commit_id that isn't on the PR with a 422,
# which isn't retried and fails the step. A reviewed commit ahead of the PR head (never pushed)
# already failed in step 2a with its own message (#4170); the 422 remains for a commit the PR
# can't reach otherwise. Without a commit or a repo, it falls back to `gh pr review`, as before.
POSTED_REVIEW_JSON=""
post_formal_review() {
  local event="$1" flag
  if [ -n "${REVIEWED_SHA}" ] && [ -n "${OWNER_REPO:-}" ]; then
    REVIEW_REQUEST_FILE=$(mktemp "${TMPDIR:-/tmp}/conductor_review_request.XXXXXXXXXX")
    jq -n --rawfile body "${REVIEW_BODY_FILE}" --arg commit "${REVIEWED_SHA}" --arg event "${event}" \
      '{commit_id: $commit, event: $event, body: $body}' > "${REVIEW_REQUEST_FILE}"
    POSTED_REVIEW_JSON=$(gh_retry gh api --method POST "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews" \
      --input "${REVIEW_REQUEST_FILE}")
    return
  fi
  case "${event}" in
    APPROVE)         flag="--approve" ;;
    REQUEST_CHANGES) flag="--request-changes" ;;
    *)               flag="--comment" ;;
  esac
  echo "Warning: no reviewed commit or repo; posting with gh pr review, which records the PR head as the reviewed commit." >&2
  gh_retry gh pr review "${PR_NUMBER}" "${flag}" --body-file "${REVIEW_BODY_FILE}"
}

# ---------------------------------------------------------------------------
# 6. Submit formal review (comment delivery: post a marked issue comment)
# ---------------------------------------------------------------------------
POSTED_OUT=""
if [ "${DELIVERY}" = "comment" ]; then
  # A comment carries no approval, so the own-PR and withheld-approval cases don't arise:
  # the verdict lives in the heading and the data payload.
  echo "Posting the review as a PR comment on PR #${PR_NUMBER} (review delivery: comment)…"
  EVENT="COMMENT"
  POSTED_OUT=$(gh_retry gh pr comment "${PR_NUMBER}" --body-file "${REVIEW_BODY_FILE}")
  echo "Review submitted successfully."

  # 6a. Fold the earlier conductor review comments, after the post, so a failed post never
  # leaves the PR without a review. A failed fold is only a warning.
  if [ -n "${EARLIER_COMMENT_IDS}" ]; then
    while IFS= read -r node_id; do
      [ -z "${node_id}" ] && continue
      echo "Folding earlier conductor review comment ${node_id}…"
      if ! min_err=$(minimize_review_comment "${node_id}" 2>&1); then
        echo "Warning: could not fold earlier conductor review comment ${node_id}: ${min_err}" >&2
      fi
    done <<< "${EARLIER_COMMENT_IDS}"
  fi
else
  # GitHub disallows REQUEST_CHANGES on your own PR — detect and fall back to COMMENT.
  # Retried: a lookup lost to a network blip would send REQUEST_CHANGES on an own PR.
  # gh_retry's retry notes and the final gh error go to the step log (stderr).
  PR_AUTHOR=$(gh_retry gh pr view "${PR_NUMBER}" --json author -q .author.login || true)
  CURRENT_USER=$(gh_retry gh api user -q .login || true)
  if [ -z "${PR_AUTHOR}" ]; then
    echo "Warning: could not resolve the PR author; assuming this is not your own PR." >&2
  elif [ -z "${CURRENT_USER}" ]; then
    # Expected under the conductor-ai-reviewer App token (#3331): the App never
    # authors the PR, so REQUEST_CHANGES is the right event.
    echo "gh api user is unavailable (a GitHub App token?); treating this as not your own PR."
  fi
  IS_OWN_PR="false"
  if [ -n "${PR_AUTHOR}" ] && [ -n "${CURRENT_USER}" ] && [ "${PR_AUTHOR}" = "${CURRENT_USER}" ]; then
    IS_OWN_PR="true"
  fi

  # Posting the review is retried on transient gh failures (#3239): one network
  # blip here used to fail the whole run after every reviewer had finished.
  if [ "${OVERALL_APPROVED}" = "true" ] && [ "${WITHHOLD_APPROVAL}" = "true" ]; then
    echo "Approval withheld (review pipeline changed or unchecked) — submitting a COMMENT review so a person must approve (#3293)…"
    EVENT="COMMENT"
    post_formal_review COMMENT
  elif [ "${OVERALL_APPROVED}" = "true" ] && [ "${REVIEW_STALE}" = "true" ]; then
    # The reviewers didn't read the PR head (#3860): their All Clear covers the reviewed commit
    # only, so it must not read as an approval of the commits after it.
    echo "Stale review (${REVIEW_STALE_REASON}) — submitting a COMMENT review on ${REVIEWED_SHA:0:7}, not an approval…"
    EVENT="COMMENT"
    post_formal_review COMMENT
  elif [ "${OVERALL_APPROVED}" = "true" ] && [ "${REVIEW_INCOMPLETE}" = "true" ]; then
    # A reviewer that should have run didn't (#3665): nothing for iterate-pr to fix, but the
    # review must not read as an approval. A person re-runs review-pr.
    echo "Review incomplete (a reviewer that should have run didn't) — submitting a COMMENT review, not an approval…"
    EVENT="COMMENT"
    post_formal_review COMMENT
  elif [ "${OVERALL_APPROVED}" = "true" ]; then
    echo "Submitting APPROVE review for PR #${PR_NUMBER}…"
    EVENT="APPROVE"
    post_formal_review APPROVE
  elif [ "${NEEDS_SIGN_OFF}" = "true" ]; then
    # An uncited removed or flipped test (#3986): a decision for a person, not a change for the
    # author, so a COMMENT; the review stays not approved.
    echo "${SIGN_OFF_COUNT} finding(s) need a person's sign-off (removed or flipped tests) — submitting a COMMENT review, not REQUEST_CHANGES…"
    EVENT="COMMENT"
    post_formal_review COMMENT
  elif [ "${IS_OWN_PR}" = "true" ]; then
    echo "PR author matches current user — submitting COMMENT review (GitHub disallows REQUEST_CHANGES on own PRs)…"
    EVENT="COMMENT"
    post_formal_review COMMENT
  else
    echo "Submitting REQUEST CHANGES review for PR #${PR_NUMBER}…"
    EVENT="REQUEST_CHANGES"
    post_formal_review REQUEST_CHANGES
  fi

  echo "Review submitted successfully."

  # 6b. Dismiss the earlier conductor reviews listed in step 3, after the post (#4213), so a
  # refused or failed post never leaves the PR without a standing review. A failed post has
  # already ended the step: set -e, and gh_retry returns gh's failure. A failed dismissal is only
  # a warning.
  if [ -n "${REVIEW_IDS}" ]; then
    while IFS= read -r review_id; do
      [ -z "${review_id}" ] && continue
      echo "Dismissing earlier conductor review ${review_id}…"
      if ! dismiss_err=$(gh api --method PUT \
        "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews/${review_id}/dismissals" \
        -f message="Superseded by new conductor review run." 2>&1 >/dev/null); then
        echo "Warning: could not dismiss conductor review ${review_id}: ${dismiss_err}" >&2
      fi
    done <<< "${REVIEW_IDS}"
  fi
fi

# ---------------------------------------------------------------------------
# 7. Record the posted review (#3092)
#
# Comment delivery takes the URL `gh pr comment` prints (#3626). Review delivery: the id and
# html_url from the reviews API's response (#3860). When that can't be read (or the review went
# through `gh pr review`, which prints no URL), look up the review just posted: the newest
# conductor review submitted since this step started, preferring one by the
# current gh user, else by a bot. Pipeline reviews are posted by the
# conductor-ai-reviewer App, where `gh api user` fails, so the lookup must not
# depend on the user (#3331). `conductor workflow review-show` and the
# conductor_get_review MCP tool read it from this step's output. Best-effort:
# the review is already posted, so a failed lookup leaves the URL null, says so
# in the FLOW_OUTPUT context (stderr isn't kept, #3310) and never fails the step.
# reviewed_sha and incomplete go with it: review-stop.sh records them with what its gate
# shows, so that approving the gate accepts this review's findings at this commit (#3853).
# ---------------------------------------------------------------------------
REVIEW_ID=""
REVIEW_URL=""
if [ "${DELIVERY}" = "comment" ]; then
  # `gh pr comment` prints the comment's URL. Without one, look for the newest marker comment
  # carrying this review's commit marker, posted since this step started.
  REVIEW_URL=$(printf '%s\n' "${POSTED_OUT}" | grep -oE 'https://[^[:space:]]+#issuecomment-[0-9]+' | tail -n 1 || true)
  if [ -n "${REVIEW_URL}" ]; then
    REVIEW_ID="${REVIEW_URL##*#issuecomment-}"
  elif LOOKUP_JSON=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}"); then
    LOOKUP=$(printf '%s' "${LOOKUP_JSON}" | jq -r --arg commit "${REVIEWED_SHA}" \
      --argjson since "$((STEP_STARTED_EPOCH - POSTED_REVIEW_CLOCK_SKEW))" '
      [.[] | select(($commit == "" or .commit_id == $commit)
                    and (.submitted_at != null)
                    and ((.submitted_at | fromdateiso8601? // 0) >= $since))]
      | sort_by(.submitted_at, .id) | last // empty
      | "\(.id)\t\(.html_url)"' 2>/dev/null || true)
    if [ -n "${LOOKUP}" ]; then
      REVIEW_ID="${LOOKUP%%$'\t'*}"
      REVIEW_URL="${LOOKUP#*$'\t'}"
    fi
  fi
elif POSTED_LOOKUP=$(printf '%s' "${POSTED_REVIEW_JSON}" \
    | jq -er 'select((.id // null) != null and ((.html_url // "") | tostring) != "")
              | "\(.id)\t\(.html_url)"' 2>/dev/null) && [ -n "${POSTED_LOOKUP}" ]; then
  REVIEW_ID="${POSTED_LOOKUP%%$'\t'*}"
  REVIEW_URL="${POSTED_LOOKUP#*$'\t'}"
elif REVIEWS_JSON=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews"); then
  # --paginate emits one JSON array per page; slurp and flatten them.
  LOOKUP=$(printf '%s' "${REVIEWS_JSON}" | jq -rs --arg user "${CURRENT_USER}" \
    --argjson since "$((STEP_STARTED_EPOCH - POSTED_REVIEW_CLOCK_SKEW))" '
    [.[][]?
     | select(((.body // "") | contains("<!-- conductor-review -->"))
              and (.submitted_at != null)
              and ((.submitted_at | fromdateiso8601? // 0) >= $since))
     | . + {_rank: (if $user != "" and .user.login == $user then 2
                    elif .user.type == "Bot" then 1 else 0 end)}]
    | sort_by(._rank, .submitted_at, .id) | last // empty
    | "\(.id)\t\(.html_url)"' 2>/dev/null || true)
  if [ -n "${LOOKUP}" ]; then
    REVIEW_ID="${LOOKUP%%$'\t'*}"
    REVIEW_URL="${LOOKUP#*$'\t'}"
  fi
fi
LOOKUP_NOTE=""
INCOMPLETE_NOTE_CTX=""
if [ "${REVIEW_INCOMPLETE}" = "true" ]; then
  INCOMPLETE_NOTE_CTX=" The review is incomplete: a reviewer that should have run didn't; re-run review-pr."
fi
STALE_NOTE_CTX=""
if [ "${REVIEW_STALE}" = "true" ]; then
  STALE_NOTE_CTX=" The PR head moved while the review ran; this review covers ${REVIEWED_SHA:0:7} only."
fi
if [ -z "${REVIEW_URL}" ]; then
  echo "Warning: could not look up the URL of the review just posted on PR #${PR_NUMBER}; it is not recorded." >&2
  LOOKUP_NOTE=" (its URL could not be looked up)"
fi

if FLOW_JSON=$(jq -nc \
  --arg id "${REVIEW_ID}" --arg url "${REVIEW_URL}" --arg event "${EVENT}" \
  --arg pr "${PR_NUMBER}" --arg note "${LOOKUP_NOTE}" --argjson approved "${OVERALL_APPROVED}" \
  --arg incomplete "${INCOMPLETE_NOTE_CTX}" --argjson is_incomplete "${REVIEW_INCOMPLETE}" \
  --arg sha "${REVIEWED_SHA}" --arg stale "${STALE_NOTE_CTX}" --argjson is_stale "${REVIEW_STALE}" '
  {markers: [],
   context: ("Submitted \($event) review for PR #\($pr)" + (if $url != "" then ": \($url)" else $note end) + $incomplete + $stale),
   review_id: (if $id == "" then null else ($id | tonumber? // null) end),
   review_url: (if $url == "" then null else $url end),
   event: $event,
   reviewed_sha: $sha,
   incomplete: $is_incomplete,
   stale: $is_stale,
   overall_approved: $approved}' 2>/dev/null); then
  echo "<<<FLOW_OUTPUT>>>"
  echo "${FLOW_JSON}"
  echo "<<<END_FLOW_OUTPUT>>>"
else
  echo "Warning: could not build the review's FLOW_OUTPUT; the posted review is not recorded." >&2
fi

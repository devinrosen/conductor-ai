#!/usr/bin/env bash
# fetch-pr-replies.sh — collect PR replies posted since the last conductor review
# Called as a script step before review-reply-check and review-aggregator.
# Env vars: PR_NUMBER, TRUSTED_REVIEW_BOTS (comma-separated bot logins whose
# reviews count as conductor reviews, besides OWNER/MEMBER/COLLABORATOR authors),
# PREVIOUS_NEEDS_CHECK (fetch-previous-round's previous_needs_check, #3587).
# Sets the has_replies marker when there are replies, and needs_reply_check when there are
# replies or any file changed since a previous-round finding was raised (so review-reply-check
# must judge whether it was fixed, there or in another file, #3783). The DSL has no `||`, hence the combined marker.
#
# Emits a FLOW_OUTPUT block whose `replies` field (read by review-reply-check
# as structured_output) lists issue comments, review bodies and inline review
# comments posted after the most recent conductor review, excluding the
# conductor reviews themselves (a trusted author's marked review, or with comment
# delivery the marked review comments). It never filters by the reviewer's login:
# with no separate reviewer App, that login is the person whose replies this step
# collects (#4164). Other posts by the reviewer's login, a bot's included, are
# returned; each carries author/author_type, and a reader that must ignore bots or
# conductor's own posts (check-pr-ready's sign_off_replied) filters them itself.
# It never reads findings from earlier reviews:
# GitHub returns dismissed reviews too, and triaging stale findings is the trap
# triage-reviews guards against. Only the latest review's timestamp is used.
# A review carrying the marker counts only when its author is trusted
# (lib-trusted-review.sh): anyone can post the marker, and an untrusted one
# would otherwise set the window and hide or inject replies. It is treated as an
# ordinary reply instead.
#
# With `[review] delivery = "comment"` (lib-review-delivery.sh, #3626) the conductor reviews are
# marked issue comments, usually posted under the user's own identity: the replies then exclude
# those review comments. The login's other comments (the user's answers, the [Pushback on …]
# comments of triage and of address-reviews, which posts one for a partly fixed finding) are what
# this step is for, with either delivery.
#
# Also emits `replies_review_commit`: the commit of that review ("" when there is none or it isn't
# known). A reply that accepts removed tests covers the ones listed at that commit (#4312,
# accepted-tests.sh).
#
# Failures are non-fatal: with no replies, every finding stays blocking.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"

MAX_REPLIES=40
MAX_BODY_CHARS=2000

NEEDS_PREV=false
[ "${PREVIOUS_NEEDS_CHECK:-}" = "true" ] && NEEDS_PREV=true

REVIEW_COMMIT=""

emit() {
  # $1 = context string, $2 = replies JSON array
  jq -cn --arg context "$1" --argjson replies "$2" --argjson prev "${NEEDS_PREV}" --arg commit "${REVIEW_COMMIT}" \
    '{markers: ((if ($replies | length) > 0 then ["has_replies"] else [] end)
                + (if ($replies | length) > 0 or $prev then ["needs_reply_check"] else [] end)),
      context: $context, replies: $replies, replies_review_commit: $commit}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# pr_number is injected only when the branch has a PR; not a declared input (#3454).
if [ -z "${PR_NUMBER:-}" ] || [[ "${PR_NUMBER}" == *"{{"* ]]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit "No PR number; no replies fetched." "[]"
  exit 0
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
if [ -z "${OWNER_REPO}" ]; then
  emit "Could not resolve the repository; no replies fetched." "[]"
  exit 0
fi

DELIVERY=$(review_delivery) || DELIVERY=""
if [ -z "${DELIVERY}" ] || ! REVIEWS=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}"); then
  emit "Could not fetch reviews for PR #${PR_NUMBER}; no replies fetched." "[]"
  exit 0
fi

# Most recent conductor review: its timestamp bounds the window. Its author is not
# excluded, since that login often belongs to the person whose replies we collect (#4164).
LAST_REVIEW=$(echo "${REVIEWS}" | jq -c --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
  [.[] | select((.body // "") | contains("<!-- conductor-review -->"))
       | select(trusted_author($bots))]
  | sort_by(.submitted_at) | last // empty')
if [ -z "${LAST_REVIEW}" ]; then
  emit "No earlier conductor review on PR #${PR_NUMBER}; no replies to consider." "[]"
  exit 0
fi
SINCE=$(echo "${LAST_REVIEW}" | jq -r '.submitted_at')
REVIEW_COMMIT=$(echo "${LAST_REVIEW}" | jq -r '.commit_id // ""')

if ! ISSUE_COMMENTS=$(gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments" --jq '.[]' | jq -s '.'); then
  echo "Note: could not read the PR comments on PR #${PR_NUMBER}; continuing without them." >&2
  ISSUE_COMMENTS="[]"
fi
# Comment delivery: the reviews are issue comments (already in REVIEWS), so drop the marked ones
# from the comments below. Formal delivery drops the trusted marked reviews in the filter below.
if [ "${DELIVERY}" = "comment" ]; then
  ISSUE_COMMENTS=$(echo "${ISSUE_COMMENTS}" | jq -c '[.[] | select((.body // "") | contains("<!-- conductor-review -->") | not)]')
fi
if ! INLINE_COMMENTS=$(gh api --paginate "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/comments" --jq '.[]' | jq -s '.'); then
  echo "Note: could not read the inline comments on PR #${PR_NUMBER}; continuing without them." >&2
  INLINE_COMMENTS="[]"
fi

REPLIES=$(jq -cn \
  --argjson reviews "${REVIEWS}" \
  --argjson issue "${ISSUE_COMMENTS}" \
  --argjson inline "${INLINE_COMMENTS}" \
  --arg since "${SINCE}" \
  --argjson max "${MAX_REPLIES}" \
  --arg bots "${TRUSTED_REVIEW_BOTS:-}" \
  --argjson maxchars "${MAX_BODY_CHARS}" "$(trusted_author_jq)"'
  def trim_body: if length > $maxchars then .[0:$maxchars] + " [truncated]" else . end;
  [
    ($issue[] | {kind: "comment", id: .id, url: .html_url, author: .user.login, author_type: .user.type, author_association: (.author_association // "NONE"),
                 at: .created_at, body: (.body // "")}),
    ($reviews[] | select((.body // "") != "")
                | select(((.body | contains("<!-- conductor-review -->")) and trusted_author($bots)) | not)
                | {kind: "review", id: .id, url: .html_url, author: .user.login, author_type: .user.type, author_association: (.author_association // "NONE"),
                   at: .submitted_at, body: .body}),
    ($inline[] | {kind: "inline", id: .id, url: .html_url, author: .user.login, author_type: .user.type, author_association: (.author_association // "NONE"),
                  at: .created_at, path: .path, line: (.line // .original_line),
                  body: (.body // "")})
  ]
  | map(select(.at > $since))
  | map(.body |= trim_body)
  | sort_by(.at) | .[-$max:]')

COUNT=$(echo "${REPLIES}" | jq 'length')
emit "${COUNT} replies on PR #${PR_NUMBER} since the last conductor review (${SINCE})." "${REPLIES}"

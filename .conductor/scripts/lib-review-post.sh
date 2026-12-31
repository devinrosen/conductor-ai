#!/usr/bin/env bash
# lib-review-post.sh — submit-review.sh's calls to GitHub about the review itself: whose PR it is,
# the post, the earlier reviews it replaces, and the id and URL of what was posted.
# Source this file: source "$(lib_path lib-review-post.sh)", after lib-gh-retry.sh and
# lib-review-delivery.sh.
#
# refuse_unpushed_commit    Exits 1 when the PR head is behind the reviewed commit (#4170)
# find_own_pr               Sets OWN_PR: whether the account that posts opened the PR
# list_earlier_reviews      Sets EARLIER: what this review replaces. Call it before the post, so the
#                           new review is never in it
# post_review EVENT REASON FILE   Posts FILE; fails when GitHub refuses it
# retire_earlier_reviews    Dismisses EARLIER or, with comment delivery, folds it. After the post,
#                           so that a failed one never leaves the PR without a review (#4213); a
#                           failure here is only a warning
# find_posted_review        Sets REVIEW_ID and REVIEW_URL, "" when they can't be found. Never fails:
#                           the review is posted (#3331)
#
# They read PR_NUMBER, OWNER_REPO, DELIVERY, REVIEWED_SHA, PR_HEAD, POSTED_SINCE (epoch seconds)
# and WORK, a folder for scratch files.
# Bash 3.2 compatible.

EARLIER=""
CURRENT_USER=""
POST_OUT=""

# The local branch is then ahead of the PR: the reviewers read commits that were never pushed, and
# GitHub refuses a review of a commit the PR doesn't have.
refuse_unpushed_commit() {
  local ahead
  [ -n "${PR_HEAD}" ] && [ -n "${REVIEWED_SHA}" ] && [ "${PR_HEAD}" != "${REVIEWED_SHA}" ] || return 0
  git merge-base --is-ancestor "${PR_HEAD}" "${REVIEWED_SHA}" 2>/dev/null || return 0
  ahead=$(git rev-list --count "${PR_HEAD}..${REVIEWED_SHA}" 2>/dev/null || echo "?")
  echo "Unpushed review: the reviewed commit ${REVIEWED_SHA:0:7} was never pushed; the PR head ${PR_HEAD:0:7} is behind it (${ahead} commit(s))." >&2
  echo "No review was posted: GitHub refuses a review anchored to a commit the PR doesn't have. No earlier review was dismissed and no issue was filed." >&2
  echo "To continue: push the branch, then resume the root run (conductor_resume_run, from_step) with --from-step set to its own step that was running when it stopped: the outermost call that led here. A plain resume fails again here." >&2
  echo "  for example: --from-step workflow:iterate-pr (inside iterate-pr), --from-step workflow:review-pr (a run that called review-pr itself)" >&2
  exit 1
}

# Retried: a lookup lost to a network blip would request changes on one's own PR, which GitHub
# refuses.
find_own_pr() {
  local author
  author=$(gh_retry gh pr view "${PR_NUMBER}" --json author -q .author.login || true)
  CURRENT_USER=$(gh_retry gh api user -q .login || true)
  if [ -z "${author}" ]; then
    echo "Warning: could not resolve the PR author; assuming this is not your own PR." >&2
  elif [ -z "${CURRENT_USER}" ]; then
    # Expected with a GitHub App's token (#3331). An app never opens the PR it reviews.
    echo "gh api user is unavailable (a GitHub App token?); treating this as not your own PR."
  fi
  OWN_PR="false"
  if [ -n "${author}" ] && [ "${author}" = "${CURRENT_USER}" ]; then OWN_PR="true"; fi
}

# _own_reviews dismissable|posted — of the PR's formal reviews with conductor's marker, the ids that
# can be dismissed, or "id<tab>url" of the one this step just posted: the newest since
# POSTED_SINCE, by the current user, else by a bot, else by anyone.
#
# Every marked review counts here, whoever wrote it: an earlier review may be by an account the
# repo no longer trusts, and the one just posted is this step's own. `posted-reviews` gives only
# trusted authors' reviews, so it gets a copy in which every author is the OWNER. That copy must
# never decide whether a review counts: it stays in this function, which prints only ids and a URL.
_own_reviews() {
  gh_retry gh api --paginate "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews" > "${WORK}/pages.json" || return 1
  jq -c '.[] | .author_association = "OWNER"' "${WORK}/pages.json" > "${WORK}/marked.json" || return 1
  if ! PC_STDIN_FILE="${WORK}/marked.json" pipeline_conductor pipeline posted-reviews --delivery review; then
    echo "could not read the PR's reviews: ${PC_ERR}" >&2
    return 1
  fi
  jq -r --arg want "$1" --arg user "${CURRENT_USER}" --argjson since "${POSTED_SINCE}" \
    --slurpfile posts "${WORK}/marked.json" '
    (reduce $posts[] as $p ({}; .[$p.id | tostring] = $p.user)) as $users
    | if $want == "dismissable" then
        # GitHub refuses to dismiss any other state.
        .reviews[] | select(.state == "approved" or .state == "changes_requested") | .id
      else
        [ .reviews[] | select((.posted_at // "" | fromdateiso8601? // 0) >= $since)
          | $users[.id | tostring] as $by
          | . + {rank: (if $user != "" and $by.login == $user then 2 elif $by.type == "Bot" then 1 else 0 end)} ]
        | sort_by(.rank, .posted_at, .id) | last // empty | "\(.id)\t\(.url // "")"
      end' <<< "${PC_OUT}"
}

list_earlier_reviews() {
  EARLIER=""
  if [ "${DELIVERY}" != "comment" ]; then
    EARLIER=$(_own_reviews dismissable) || {
      echo "Warning: could not list conductor reviews on PR #${PR_NUMBER}; earlier reviews are not dismissed" >&2
      EARLIER=""
    }
  # Only trusted comments that aren't folded yet: anyone can post the marker, and folding someone
  # else's comment isn't this step's business.
  elif posted_reviews "${OWNER_REPO}" "${PR_NUMBER}"; then
    EARLIER=$(printf '%s\n%s\n' "${POSTED}" "${POSTED_RAW}" | jq -rs '
      [.[0].reviews[] | select(.state != "dismissed") | .id] as $ids
      | .[1][] | select(.databaseId as $id | any($ids[]; . == $id)) | .id // empty' 2>/dev/null || true)
  else
    echo "Warning: could not list conductor review comments on PR #${PR_NUMBER}; earlier ones are not folded" >&2
  fi
}

post_review() {
  local event="$1" file="$3" flag
  case "$2" in
    "") echo "Submitting ${event} review for PR #${PR_NUMBER}…" ;;
    delivery) echo "Posting the review as a PR comment on PR #${PR_NUMBER} (review delivery: comment)…" ;;
    pipeline_changed) echo "Approval withheld (review pipeline changed or unchecked) — submitting a COMMENT review so a person must approve (#3293)…" ;;
    stale) echo "Stale review — submitting a COMMENT review on ${REVIEWED_SHA:0:7}, not an approval…" ;;
    incomplete) echo "Review incomplete (a reviewer that should have run didn't) — submitting a COMMENT review, not an approval…" ;;
    needs_sign_off) echo "Only findings that need a person's sign-off (removed or flipped tests) — submitting a COMMENT review, not REQUEST_CHANGES…" ;;
    own_pr) echo "PR author matches current user — submitting COMMENT review (GitHub disallows REQUEST_CHANGES on own PRs)…" ;;
    *) echo "Submitting a COMMENT review ($2)…" ;;
  esac
  if [ "${DELIVERY}" = "comment" ]; then
    POST_OUT=$(gh_retry gh pr comment "${PR_NUMBER}" --body-file "${file}")
  elif [ -n "${REVIEWED_SHA}" ] && [ -n "${OWNER_REPO}" ]; then
    # `gh pr review` takes the PR head at the moment it posts, which may be a commit no reviewer
    # read, so the review is anchored to its commit through the API (#3860). The request is a file,
    # so that gh_retry can send it again (#3239).
    jq -n --rawfile body "${file}" --arg commit "${REVIEWED_SHA}" --arg event "${event}" \
      '{commit_id: $commit, event: $event, body: $body}' > "${WORK}/request.json"
    POST_OUT=$(gh_retry gh api --method POST "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews" --input "${WORK}/request.json")
  else
    case "${event}" in
      APPROVE) flag="--approve" ;;
      REQUEST_CHANGES) flag="--request-changes" ;;
      *) flag="--comment" ;;
    esac
    echo "Warning: no reviewed commit or repo; posting with gh pr review, which records the PR head as the reviewed commit." >&2
    gh_retry gh pr review "${PR_NUMBER}" "${flag}" --body-file "${file}"
  fi
  echo "Review submitted successfully."
}

retire_earlier_reviews() {
  local id err
  while IFS= read -r id; do
    [ -n "${id}" ] || continue
    if [ "${DELIVERY}" = "comment" ]; then
      echo "Folding earlier conductor review comment ${id}…"
      err=$(minimize_review_comment "${id}" 2>&1) \
        || echo "Warning: could not fold earlier conductor review comment ${id}: ${err}" >&2
    else
      echo "Dismissing earlier conductor review ${id}…"
      err=$(gh api --method PUT "repos/${OWNER_REPO}/pulls/${PR_NUMBER}/reviews/${id}/dismissals" \
        -f message="Superseded by new conductor review run." 2>&1 >/dev/null) \
        || echo "Warning: could not dismiss conductor review ${id}: ${err}" >&2
    fi
  done <<< "${EARLIER}"
}

find_posted_review() {
  local found=""
  if [ "${DELIVERY}" = "comment" ]; then
    # `gh pr comment` prints the comment's URL.
    found=$(sed -nE 's|.*(https://[^[:space:]]+#issuecomment-([0-9]+)).*|\2'$'\t''\1|p' <<< "${POST_OUT}" | tail -n 1)
    if [ -z "${found}" ] && posted_reviews "${OWNER_REPO}" "${PR_NUMBER}"; then
      found=$(jq -r --arg commit "${REVIEWED_SHA}" --argjson since "${POSTED_SINCE}" '
        [ .reviews[] | select(($commit == "" or .commit == $commit)
                              and (.posted_at // "" | fromdateiso8601? // 0) >= $since) ]
        | sort_by(.posted_at, .id) | last // empty | "\(.id)\t\(.url // "")"' <<< "${POSTED}" 2>/dev/null || true)
    fi
  else
    # The reviews API answers with the review (#3860).
    found=$(jq -r 'select(.id != null and (.html_url // "") != "") | "\(.id)\t\(.html_url)"' <<< "${POST_OUT}" 2>/dev/null || true)
    [ -n "${found}" ] || found=$(_own_reviews posted || true)
  fi
  # shellcheck disable=SC2034  # read by submit-review.sh
  IFS=$'\t' read -r REVIEW_ID REVIEW_URL <<< "${found}"
}

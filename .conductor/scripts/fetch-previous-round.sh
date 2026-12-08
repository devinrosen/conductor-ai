#!/usr/bin/env bash
# fetch-previous-round.sh — the previous conductor review's blocking findings, for the reviewers (#3465)
# Runs in review-pr before the reviewer swarm. Env vars: PR_NUMBER, TRUSTED_REVIEW_BOTS
# (comma-separated bot logins whose reviews are trusted; see lib-trusted-review.sh).
#
# Emits a FLOW_OUTPUT block with a `previous_round` string field, which becomes
# {{previous_round}} in the shared review-diff-scope prompt: the blocking and answered
# findings from the latest non-dismissed conductor review by a trusted author, read from
# the data payload submit-review.sh embeds. Without it, each incremental round reviews
# only the new commits and can flag the fix for its own previous finding (#3461), or turn
# a request it made conditional into a blocking one (#3464).
#
# It also emits that round's blocking findings as structured data (#3587), for
# review-reply-check and aggregate-reviews.sh, so a finding no reviewer repeats can't be
# dropped silently: `previous_blocking` (findings with a file; file-less synthetic ones
# aren't carried), each with `file_changed` (false when the file is unchanged between the
# review that first raised the finding (its `carried_from`, else the latest review) and HEAD,
# null when that commit isn't available locally), `since_commit` (that base commit), when
# changed a capped `diff`, and `head_excerpt` (the cited lines at HEAD, numbered, so "fixed"
# is judged against the code and not the message, #3624); `previous_head` (that review's commit); `previous_needs_check` ("true"
# when some file changed or can't be compared, so the reply-check agent must judge "fixed");
# `previous_available` ("true" when the data was readable). Unreadable data carries nothing
# over, as before.
#
# Always emits every field, since exported variables persist across loop iterations
# (iterate-pr calls review-pr in a loop). Never fails the review: on any error the field
# says the previous round is unavailable.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"

MAX_FINDINGS=30
MAX_MESSAGE_CHARS=600
MAX_DIFF_CHARS=4000
MAX_EXCERPT_CHARS=3000
EXCERPT_RADIUS=30

emit() {
  # $1 = context, $2 = previous_round text, $3 = previous_head, $4 = needs_check,
  # $5 = available, $6 = previous_blocking JSON array
  jq -cn --arg context "$1" --arg prev "$2" --arg head "${3:-}" --arg needs "${4:-false}" \
    --arg avail "${5:-false}" --argjson blocking "${6:-[]}" \
    '{markers: [], context: $context, previous_round: $prev, previous_head: $head,
      previous_needs_check: $needs, previous_available: $avail, previous_blocking: $blocking}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}
NONE="None: this is the first conductor review of this PR."

# pr_number is injected only when the branch has a PR; not a declared input.
if [ -z "${PR_NUMBER:-}" ] || [[ "${PR_NUMBER}" == *"{{"* ]]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit "No PR number; no previous round." "${NONE}"
  exit 0
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
if [ -z "${OWNER_REPO}" ]; then
  emit "Could not resolve the repository." "Unavailable: could not resolve the repository."
  exit 0
fi
# Formal reviews or review comments, whichever the repo's review delivery uses (#3626).
if ! REVIEWS=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}" 2>/dev/null); then
  emit "Could not fetch reviews for PR #${PR_NUMBER}." "Unavailable: could not fetch the PR's reviews."
  exit 0
fi

# Latest conductor review that isn't dismissed and comes from a trusted author: anyone
# can post a review body with the marker on a public PR, and this text goes into every
# reviewer's prompt.
LAST=$(echo "${REVIEWS}" | jq -c --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
  [.[] | select((.body // "") | contains("<!-- conductor-review -->"))
       | select((.state // "") != "DISMISSED")
       | select(trusted_author($bots))]
  | sort_by(.submitted_at // "") | last // empty')
if [ -z "${LAST}" ]; then
  emit "No earlier trusted conductor review on PR #${PR_NUMBER}." "${NONE}"
  exit 0
fi

PAYLOAD=$(echo "${LAST}" | jq -c '
  (.body // "") | capture("<!-- conductor-review-data:v1 (?<d>[A-Za-z0-9+/=]+) -->").d
  | @base64d | fromjson
  | select((.blocking_findings | type) == "array")
  | select((.answered_findings // []) | type == "array")' 2>/dev/null || true)
if [ -z "${PAYLOAD}" ]; then
  emit "The latest conductor review has no readable review data." "Unavailable: the latest conductor review has no readable review data."
  exit 0
fi

if ! TEXT=$(jq -rn --argjson review "${LAST}" --argjson p "${PAYLOAD}" \
  --argjson max "${MAX_FINDINGS}" --argjson maxchars "${MAX_MESSAGE_CHARS}" '
  def trim: if length > $maxchars then .[0:$maxchars] + " [truncated]" else . end;
  def str($d): if . == null then $d else tostring end;
  def line: if type == "object"
    then "- [\(.severity | str("warning"))] \(.reviewer | str("reviewer")) — \(.file | str("?")):\(.line | str("?")) — \(.message | str("") | gsub("\\s+"; " ") | trim)"
    else "- \(tostring | trim)" end;
  ($p.blocking_findings // []) as $b
  | ($p.answered_findings // []) as $a
  | "Conductor review on \(($review.commit_id // "")[0:8]) (scope \($p.scope // "full")): "
    + (if ($b | length) == 0 then "All Clear, no blocking findings." else "\($b | length) blocking finding(s)." end)
    + (if ($b | length) > 0 then "\n" + ([$b[:$max][] | line] | join("\n")) else "" end)
    + (if ($b | length) > $max then "\n- … \(($b | length) - $max) more not shown" else "" end)
    + (if ($a | length) > 0 then "\nAnswered by a reply in that round:\n" + ([$a[:$max][] | line] | join("\n")) else "" end)' 2>&1); then
  emit "Could not format the previous review's findings: ${TEXT}" "Unavailable: the latest conductor review's data could not be formatted."
  exit 0
fi

COUNT=$(echo "${PAYLOAD}" | jq '.blocking_findings | length' 2>/dev/null || echo "?")

# Structured findings for the reply-check agent and the aggregator (#3587).
PREV_HEAD=$(echo "${LAST}" | jq -r '.commit_id // ""')
CUR_HEAD=$(git rev-parse HEAD 2>/dev/null || true)
HAVE_PREV=false
if [ -n "${PREV_HEAD}" ] && git cat-file -e "${PREV_HEAD}^{commit}" 2>/dev/null; then HAVE_PREV=true; fi

ITEMS=$(echo "${PAYLOAD}" | jq -c '
  [.blocking_findings[]? | objects | select(((.file // "") | tostring) != "")
   | {reviewer: ((.reviewer // "") | tostring), file: (.file | tostring), line: ((.line // 0) | tonumber? // 0),
      severity: (if (.severity // "") == "critical" then "critical" else "warning" end),
      message: ((.message // "") | tostring)}
     + (if (.carried_from // "") != "" then {carried_from: (.carried_from | tostring)} else {} end)]' 2>/dev/null || echo "[]")
OUT="[]"
NEEDS=false
N=0
while IFS= read -r item; do
  [ -z "${item}" ] && continue
  file=$(echo "${item}" | jq -r '.file')
  line=$(echo "${item}" | jq -r '.line')
  changed=null
  diff=""
  excerpt=""
  # The base of the comparison is the review that first raised the finding (carried_from,
  # when it resolves locally), not the latest review: a fix that landed before an earlier
  # round must still be seen as a change (#3624). Falls back to the latest review's commit.
  base="${PREV_HEAD}"
  have_base="${HAVE_PREV}"
  cf=$(echo "${item}" | jq -r '.carried_from // ""')
  if [ -n "${cf}" ] && [[ "${cf}" =~ ^[0-9a-fA-F]{4,40}$ ]]; then
    if resolved=$(git rev-parse --verify --quiet "${cf}^{commit}" 2>/dev/null) && [ -n "${resolved}" ]; then
      base="${resolved}"
      have_base=true
    fi
  fi
  if [ -n "${base}" ] && [ "${base}" = "${CUR_HEAD}" ]; then
    changed=false
  elif [ "${have_base}" = true ] && [ -n "${CUR_HEAD}" ]; then
    if git diff --quiet "${base}" "${CUR_HEAD}" -- "${file}" 2>/dev/null; then
      changed=false
    elif [ "$?" -eq 1 ]; then
      changed=true
      # Past the cap a finding is still carried over, just without a diff.
      if [ "${N}" -lt "${MAX_FINDINGS}" ]; then
        diff=$(git diff "${base}" "${CUR_HEAD}" -- "${file}" 2>/dev/null | head -c "${MAX_DIFF_CHARS}" || true)
        if [ "${#diff}" -ge "${MAX_DIFF_CHARS}" ]; then diff="${diff}"$'\n'"[truncated]"; fi
      fi
    fi
  fi
  # The cited lines at HEAD, so "fixed" is judged against the code, not the message's claim.
  if [ "${N}" -lt "${MAX_FINDINGS}" ] && [ -n "${CUR_HEAD}" ]; then
    if content=$(git show "HEAD:${file}" 2>/dev/null); then
      start=$((line - EXCERPT_RADIUS)); [ "${start}" -lt 1 ] && start=1
      end=$((line + EXCERPT_RADIUS))
      excerpt=$(printf '%s\n' "${content}" | awk -v s="${start}" -v e="${end}" 'NR>=s && NR<=e {printf "%d: %s\n", NR, $0}' | head -c "${MAX_EXCERPT_CHARS}" || true)
      if [ "${#excerpt}" -ge "${MAX_EXCERPT_CHARS}" ]; then excerpt="${excerpt}"$'\n'"[truncated]"; fi
      [ -z "${excerpt}" ] && excerpt="(line ${line} is past the end of the file at HEAD)"
    else
      excerpt="(file not present at HEAD)"
    fi
  fi
  [ "${changed}" != false ] && NEEDS=true
  OUT=$(jq -cn --argjson out "${OUT}" --argjson item "${item}" --argjson changed "${changed}" --arg diff "${diff}" \
    --arg since "${base}" --arg excerpt "${excerpt}" \
    '$out + [$item + {file_changed: $changed} + (if $since != "" then {since_commit: $since} else {} end)
             + (if $diff != "" then {diff: $diff} else {} end)
             + (if $excerpt != "" then {head_excerpt: $excerpt} else {} end)]')
  N=$((N + 1))
done < <(echo "${ITEMS}" | jq -c '.[]')

emit "Previous conductor review on PR #${PR_NUMBER}: ${COUNT} blocking finding(s)." "${TEXT}" \
  "${PREV_HEAD}" "${NEEDS}" true "${OUT}"

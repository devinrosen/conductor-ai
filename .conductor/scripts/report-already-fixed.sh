#!/usr/bin/env bash
# report-already-fixed.sh — ticket-to-pr's exit when the plan finds the ticket
# already fixed on the base branch (#3682). Posts the plan's evidence on the
# GitHub issue, with how to close it (closing stays a person's decision), and
# ends the run with a "No change needed" context, which is the run's last step.
# Env:
#   PRIOR_OUTPUT        the plan step's structured output (task-plan schema):
#                       already_fixed (evidence) and fixed_by (commit)
#   TICKET_SOURCE_TYPE  github posts a comment; any other source posts nothing
#   TICKET_SOURCE_ID    the issue number
#   FEATURE_BASE_BRANCH the base branch the plan checked
#   WORKFLOW_RUN_ID     named in the comment
# One comment per issue: a hidden tag marks it, and a comment of the posting
# account already holding the tag (a rerun on the same ticket) is not posted
# again. Anyone can write the tag, so another account's comment never counts.
# The output's comment_url is the evidence comment's URL (the one posted, or the
# newest one already there; empty when no comment exists, as for a non-GitHub ticket): the queue
# links it when it asks a person to close the issue (#3891). A failed post fails
# the step, so the run can be resumed. Unreadable evidence still posts, pointing
# at PLAN.md.
set -uo pipefail

TAG='<!-- conductor:already-fixed -->'
SOURCE_TYPE="${TICKET_SOURCE_TYPE:-}"
ISSUE="${TICKET_SOURCE_ID:-}"
BASE="${FEATURE_BASE_BRANCH:-}"
RUN_ID="${WORKFLOW_RUN_ID:-}"

emit() { # CONTEXT [COMMENT_URL]
  jq -cn --arg ctx "$1" --arg url "${2:-}" \
    '{markers: ["already_fixed"], context: $ctx, plan_decisions: "", pr_created: "false",
      comment_url: $url}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

evidence=""
fixed_by=""
if jq_err=$(jq -e 'type == "object"' <<< "${PRIOR_OUTPUT:-}" 2>&1 >/dev/null); then
  evidence=$(jq -r '.already_fixed // "" | if type == "string" then . else tostring end' <<< "${PRIOR_OUTPUT}")
  fixed_by=$(jq -r '.fixed_by // "" | if type == "string" then . else tostring end' <<< "${PRIOR_OUTPUT}")
else
  echo "report-already-fixed: the plan's output isn't a JSON object: ${jq_err:-empty PRIOR_OUTPUT}" >&2
fi
fixed_by=$(printf '%s' "$fixed_by" | tr '\n' ' ' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
if [ -z "${evidence//[[:space:]]/}" ]; then
  echo "report-already-fixed: the plan's already_fixed evidence is empty or unreadable" >&2
  evidence="The plan's evidence couldn't be read from its output; it is in PLAN.md in the worktree's git directory."
fi

base_text="${BASE:-the base branch}"
if [ -n "$fixed_by" ]; then
  verdict="already fixed by ${fixed_by} on ${base_text}"
else
  verdict="already fixed on ${base_text}"
fi
summary="No change needed: ${verdict}."

if [ "$SOURCE_TYPE" != "github" ]; then
  echo "report-already-fixed: ticket source is '${SOURCE_TYPE:-unknown}', not github; no comment posted" >&2
  emit "${summary} No comment posted: the ticket's source (${SOURCE_TYPE:-unknown}) isn't GitHub."
  exit 0
fi

case "$ISSUE" in
  '' | *[!0-9]*)
    echo "report-already-fixed: TICKET_SOURCE_ID '${ISSUE}' isn't an issue number" >&2
    exit 1
    ;;
esac

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

body=$(mktemp)
err=$(mktemp)
trap 'rm -f "$body" "$err"' EXIT

if ! comments=$(gh_retry gh issue view "$ISSUE" --json comments 2>"$err"); then
  echo "report-already-fixed: could not list the comments of issue #${ISSUE}" >&2
  cat "$err" >&2
  exit 1
fi
# This account's tagged comments, for both the skip check and the URL.
OWN_TAGGED='[(.comments // [])[] | select(.viewerDidAuthor == true and ((.body // "") | contains($tag)))]'
if jq -e --arg tag "$TAG" "${OWN_TAGGED} | length > 0" <<< "$comments" >/dev/null 2>"$err"; then
  echo "report-already-fixed: issue #${ISSUE} already has the already-fixed comment; not posting another" >&2
  existing_url=$(jq -r --arg tag "$TAG" "${OWN_TAGGED} | last | .url // \"\"" \
    <<< "$comments" 2>/dev/null || true)
  emit "${summary} The issue already had the comment, so none was posted." "$existing_url"
  exit 0
elif [ -s "$err" ]; then
  echo "report-already-fixed: could not read the comments of issue #${ISSUE}" >&2
  cat "$err" >&2
  exit 1
fi

run_text="ticket-to-pr"
[ -n "$RUN_ID" ] && run_text="ticket-to-pr run \`${RUN_ID}\`"
if [ -n "$fixed_by" ]; then
  found="${run_text} found this issue already fixed on \`${base_text}\` by ${fixed_by}, so it made no change and opened no PR."
else
  found="${run_text} found this issue already fixed on \`${base_text}\`, so it made no change and opened no PR."
fi

{
  printf '%s\n## No change needed\n\n%s\n\n' "$TAG" "$found"
  printf '### Evidence\n\n%s\n\n' "$evidence"
  printf 'Closing is left to you. If this is right, close the issue as completed (`gh issue close %s --reason completed`). If not, comment with what is still missing and rerun ticket-to-pr.\n' "$ISSUE"
} > "$body"

if ! check_text_before_post "" "$body"; then
  echo "report-already-fixed: not commenting on issue #${ISSUE}: the comment names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md" >&2
  exit 1
fi
if ! posted=$(gh_retry gh issue comment "$ISSUE" --body-file "$body" 2>"$err"); then
  echo "report-already-fixed: could not comment on issue #${ISSUE}" >&2
  cat "$err" >&2
  exit 1
fi
# gh prints the new comment's URL; keep only a line that looks like one.
comment_url=$(printf '%s\n' "$posted" | grep -Eo 'https?://[^[:space:]]+' | tail -n 1 || true)

emit "${summary} Commented the evidence on #${ISSUE}; closing it is left to you." "$comment_url"

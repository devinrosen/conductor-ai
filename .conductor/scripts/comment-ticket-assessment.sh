#!/usr/bin/env bash
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read is an error, as an empty history is.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
PRIOR_CONTENT="${PRIOR_CONTENT:-}"
TICKET_URL="${TICKET_URL:-}"
TICKET_SOURCE_ID="${TICKET_SOURCE_ID:-}"

# Parse owner, repo, and issue number from TICKET_URL
# Expected format: https://github.com/<owner>/<repo>/issues/<number>
OWNER=$(echo "$TICKET_URL" | sed -E 's|https://github.com/([^/]+)/([^/]+)/issues/([0-9]+)|\1|')
REPO=$(echo "$TICKET_URL" | sed -E 's|https://github.com/([^/]+)/([^/]+)/issues/([0-9]+)|\2|')
ISSUE_NUMBER=$(echo "$TICKET_URL" | sed -E 's|https://github.com/([^/]+)/([^/]+)/issues/([0-9]+)|\3|')

# Validate that URL parsing succeeded — sed returns the original string if pattern doesn't match
if [ -z "$OWNER" ] || [ -z "$REPO" ] || [ -z "$ISSUE_NUMBER" ] || \
   [ "$OWNER" = "$TICKET_URL" ] || ! grep -qE '^[0-9]+$' <<< "$ISSUE_NUMBER"; then
  echo "ERROR: Could not parse OWNER/REPO/ISSUE_NUMBER from TICKET_URL: ${TICKET_URL}" >&2
  exit 1
fi

emit_output() {
  local markers="$1"
  local context="$2"
  local output
  # The context goes in on stdin: it may hold the whole history, over the per-argument limit.
  output=$(printf '%s' "$context" | jq -Rs --argjson markers "$markers" \
    '{"markers": $markers, "context": .}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

# PRIOR_CONTEXTS must be a JSON array. Empty or invalid input is an error, not
# "no verdict" (#3537); jq's own message stays visible.
if [ -z "$PRIOR_CONTEXTS" ] || ! echo "$PRIOR_CONTEXTS" | jq -e 'type == "array"' > /dev/null; then
  echo "ERROR: PRIOR_CONTEXTS is empty or not a JSON array: ${PRIOR_CONTEXTS:0:200}" >&2
  exit 1
fi

# Detect verdict from markers in {{prior_contexts}} JSON array.
# prior_contexts is an array of ContextEntry objects, each with a "markers" array.
# We scan all entries for the verdict marker set by assess-ticket-readiness.
# Returns 0 if present, 1 if absent, anything else on a jq error.
has_marker() {
  echo "$PRIOR_CONTEXTS" | jq -e --arg m "$1" '[.[] | (.markers // [])[]] | index($m) != null' > /dev/null
}

# Run has_marker; stop the script on a jq error instead of reading it as "absent".
check_marker() {
  local rc=0
  has_marker "$1" || rc=$?
  case "$rc" in
    0) return 0 ;;
    1) return 1 ;;
    *) echo "ERROR: could not read markers from PRIOR_CONTEXTS (jq exit ${rc})" >&2; exit 1 ;;
  esac
}

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT

if check_marker "should_close"; then
  VERDICT="SHOULD_CLOSE"
  LABEL="pending-close"
  LABEL_COLOR="d93f0b"
  LABEL_DESC="Ticket is invalid, resolved, or no longer actionable"
  MARKERS='["should_close"]'
  printf '<!-- conductor:assessment -->\n## ⚠️ Pending Close\n\n%s\n' "$PRIOR_CONTENT" > "$tmp"
elif check_marker "has_open_questions"; then
  VERDICT="NOT_READY"
  LABEL="needs-work"
  LABEL_COLOR="e4e669"
  LABEL_DESC="Ticket requires clarification before implementation"
  MARKERS='["has_open_questions"]'
  printf '<!-- conductor:assessment -->\n## ❓ Open Questions\n\nThe following questions or issues must be resolved before this ticket can be handed off to an autonomous agent:\n\n%s\n' "$PRIOR_CONTENT" > "$tmp"
elif check_marker "ticket_ready"; then
  VERDICT="READY"
  LABEL="qualified"
  LABEL_COLOR="0075ca"
  LABEL_DESC="Ticket is ready for autonomous implementation"
  MARKERS='["ticket_ready"]'
  printf '<!-- conductor:assessment -->\n## ✅ Ready for Implementation\n\n%s\n' "$PRIOR_CONTENT" > "$tmp"
else
  # Deliberate skip: the input is valid, the assess agent just gave no verdict.
  # Failing here would fail every qualify-all-tickets fan-out item over it.
  echo "Warning: no should_close, has_open_questions, or ticket_ready marker found in prior_contexts; posting nothing." >&2
  emit_output '[]' "Could not determine verdict — no should_close, has_open_questions, or ticket_ready marker found in prior_contexts: ${PRIOR_CONTEXTS}"
  exit 0
fi

# One assessment comment per ticket, found by a hidden marker: a resume or a
# re-run edits it instead of posting a duplicate (#3538). Only a trusted
# author's comment counts, since a match is edited.
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

err=$(mktemp)
trap 'rm -f "$tmp" "$err"' EXIT
if ! comments=$(gh_retry gh api --paginate "repos/$OWNER/$REPO/issues/$ISSUE_NUMBER/comments" 2>"$err"); then
  echo "ERROR: could not list the comments of issue #${ISSUE_NUMBER}" >&2
  cat "$err" >&2
  exit 1
fi
JQ_PROG="$(trusted_author_jq)"' [add // [] | .[] | select(trusted_author($bots) and ((.body // "") | contains("<!-- conductor:assessment -->")))] | last // empty'
if ! found=$(printf '%s\n' "$comments" | jq -s -c --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$JQ_PROG" 2>"$err"); then
  echo "ERROR: could not read the comments of issue #${ISSUE_NUMBER}" >&2
  cat "$err" >&2
  exit 1
fi

if ! check_text_before_post "$OWNER/$REPO" "$tmp"; then
  echo "ERROR: not posting the assessment on #${ISSUE_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md" >&2
  exit 1
fi

ACTION="Posted"
if [ -z "$found" ]; then
  # Post comment using --body-file to safely handle multi-line content
  gh issue comment "$ISSUE_NUMBER" --repo "$OWNER/$REPO" --body-file "$tmp"
else
  existing_id=$(printf '%s' "$found" | jq -r '.id')
  existing_body=$(printf '%s' "$found" | jq -r '.body // ""')
  new_body=$(cat "$tmp")
  # $(...) trims trailing newlines on both sides.
  if [ "$existing_body" = "$new_body" ]; then
    echo "Assessment already posted on #${ISSUE_NUMBER}; not posting another." >&2
    ACTION="Kept"
  else
    gh api -X PATCH "repos/$OWNER/$REPO/issues/comments/$existing_id" -F body=@"$tmp" > /dev/null
    ACTION="Updated"
  fi
fi

# shellcheck source=lib-labels.sh
source "$(lib_path lib-labels.sh)"
apply_exclusive_label "$OWNER" "$REPO" "$ISSUE_NUMBER" "$LABEL" "$LABEL_COLOR" "$LABEL_DESC"

if [ "$VERDICT" = "READY" ]; then
  CONTEXT_MSG="${ACTION} READY comment and applied 'qualified' label to ticket #${ISSUE_NUMBER}"
elif [ "$VERDICT" = "NOT_READY" ]; then
  CONTEXT_MSG="${ACTION} NOT READY comment and applied 'needs-work' label to ticket #${ISSUE_NUMBER}"
else
  CONTEXT_MSG="${ACTION} SHOULD CLOSE comment and applied 'pending-close' label to ticket #${ISSUE_NUMBER}"
fi

emit_output "$MARKERS" "$CONTEXT_MSG"

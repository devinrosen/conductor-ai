#!/usr/bin/env bash
set -euo pipefail

# Create the GitHub issue drafted by draft-gh-issue.
# Env: PRIOR_OUTPUT — draft-gh-issue's structured output (gh-issue-draft schema):
#        {title, labels[], assignee?, body, context}
#      DRY_RUN — "true" prints what would be created instead of creating it.
# The issue is created in the repo of the current checkout (owner/name from
# `gh repo view`), not the conductor repo slug, which `gh --repo` can't use.
# The title and body go through lib-check-text.sh first (#4176): an issue naming a private
# registered repo isn't filed in a public repo.

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

PRIOR_OUTPUT="${PRIOR_OUTPUT:-}"
DRY_RUN="${DRY_RUN:-false}"

emit_output() {
  local markers="$1"
  local context="$2"
  local output
  output=$(jq -n --argjson markers "$markers" --arg context "$context" \
    '{"markers": $markers, "context": $context}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

fail() {
  echo "ERROR: $1" >&2
  emit_output '[]' "$1"
  exit 1
}

# An unsubstituted placeholder isn't valid JSON, so the object check covers it.
if [ -z "$PRIOR_OUTPUT" ] \
  || ! echo "$PRIOR_OUTPUT" | jq -e 'type == "object"' >/dev/null 2>&1; then
  fail "No structured draft from draft-gh-issue (PRIOR_OUTPUT is empty or not a JSON object)"
fi

TITLE=$(echo "$PRIOR_OUTPUT" | jq -r '.title // "" | strings')
[ -n "$TITLE" ] || fail "The draft has no title"

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
echo "$PRIOR_OUTPUT" | jq -r '.body // "" | strings' > "$tmp"
[ -s "$tmp" ] || fail "The draft has no body"

ASSIGNEE=$(echo "$PRIOR_OUTPUT" | jq -r '.assignee // "" | strings')

# Capture before looping: a jq failure inside process substitution wouldn't
# stop the script, and the issue would be filed without its labels.
LABELS=$(echo "$PRIOR_OUTPUT" | jq -r '(.labels // []) | if type == "array" then .[] | strings else error("labels is not an array") end') \
  || fail "The draft's labels field is not an array"
LABEL_ARGS=()
while IFS= read -r label; do
  [ -n "$label" ] && LABEL_ARGS+=(--label "$label")
done <<< "$LABELS"

ASSIGNEE_ARGS=()
if [ -n "$ASSIGNEE" ] && [ "$ASSIGNEE" != "unassigned" ]; then
  ASSIGNEE_ARGS=(--assignee "$ASSIGNEE")
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "Could not resolve the GitHub owner/name for this repo"

if [ "$DRY_RUN" = "true" ]; then
  echo "DRY RUN: would create in ${OWNER_REPO}: ${TITLE} ${LABEL_ARGS[*]+"${LABEL_ARGS[*]}"} ${ASSIGNEE_ARGS[*]+"${ASSIGNEE_ARGS[*]}"}" >&2
  cat "$tmp" >&2
  emit_output '[]' "Dry run: would create issue in ${OWNER_REPO}: ${TITLE}"
  exit 0
fi

check_file=$(mktemp)
trap 'rm -f "$tmp" "$check_file"' EXIT
{ printf '%s\n\n' "$TITLE"; cat "$tmp"; } > "$check_file"
check_text_before_post "$OWNER_REPO" "$check_file" \
  || fail "Not creating the issue in ${OWNER_REPO}: it names a private registered repo (${CHECK_TEXT_MATCHES}). Describe it generically (docs/private-names.md) and try again."

if ! ISSUE_URL=$(gh issue create \
  --repo "$OWNER_REPO" \
  --title "$TITLE" \
  --body-file "$tmp" \
  "${LABEL_ARGS[@]+"${LABEL_ARGS[@]}"}" \
  "${ASSIGNEE_ARGS[@]+"${ASSIGNEE_ARGS[@]}"}"); then
  fail "gh issue create failed in ${OWNER_REPO}"
fi
[ -n "$ISSUE_URL" ] || fail "gh issue create returned no URL"

ISSUE_NUMBER=$(echo "$ISSUE_URL" | sed -E 's|.*/issues/([0-9]+)$|\1|')

emit_output '["issue_created"]' "Created issue #${ISSUE_NUMBER} in ${OWNER_REPO}: ${TITLE} — ${ISSUE_URL}"

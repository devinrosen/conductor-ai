#!/usr/bin/env bash
# apply-qualification-label.sh — label the ticket from assess-ticket-readiness's verdict.
# Env vars: TICKET_URL, PRIOR_CONTEXTS (the {{prior_contexts}} JSON array).
#
# The verdict is read from the markers of the latest assess-ticket-readiness
# entry, never from its text: that agent reads untrusted issue text, and
# echoed text such as "READY" must not earn the qualified label (#3539).
# Precedence when several markers are set: should_close > has_open_questions >
# ticket_ready, so a conflict resolves to the more conservative verdict.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read is an error, as an empty history is.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
TICKET_URL="${TICKET_URL:-}"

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
  output=$(jq -n --argjson markers "$markers" --arg context "$context" \
    '{"markers": $markers, "context": $context}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

# PRIOR_CONTEXTS must be a JSON array. Empty or invalid input is an error, not
# "no verdict" (#3537); jq's own message stays visible.
if [ -z "$PRIOR_CONTEXTS" ] || ! echo "$PRIOR_CONTEXTS" | jq -e 'type == "array"' > /dev/null; then
  echo "ERROR: PRIOR_CONTEXTS is empty or not a JSON array: ${PRIOR_CONTEXTS:0:200}" >&2
  exit 1
fi

# Markers of the latest assess-ticket-readiness entry (the step runs in a
# do-while, so the last iteration wins). A jq failure stops the script.
if ! ASSESS_MARKERS=$(echo "$PRIOR_CONTEXTS" | jq -c '
  [.[] | select(.step == "assess-ticket-readiness")] | last | (.markers // [])'); then
  echo "ERROR: could not read markers from PRIOR_CONTEXTS" >&2
  exit 1
fi

has_marker() {
  echo "$ASSESS_MARKERS" | jq -e --arg m "$1" 'index($m) != null' > /dev/null
}

check_marker() {
  local rc=0
  has_marker "$1" || rc=$?
  case "$rc" in
    0) return 0 ;;
    1) return 1 ;;
    *) echo "ERROR: could not read markers (jq exit ${rc})" >&2; exit 1 ;;
  esac
}

if check_marker "should_close"; then
  TARGET_LABEL="pending-close"
  LABEL_COLOR="d93f0b"
  LABEL_DESC="Ticket is invalid, resolved, or no longer actionable"
  MARKERS='["should_close"]'
  CONTEXT_MSG="Applied 'pending-close' label to ticket #${ISSUE_NUMBER} (should_close marker)"
elif check_marker "has_open_questions"; then
  TARGET_LABEL="needs-work"
  LABEL_COLOR="e4e669"
  LABEL_DESC="Ticket requires clarification before implementation"
  MARKERS='["has_open_questions"]'
  CONTEXT_MSG="Applied 'needs-work' label to ticket #${ISSUE_NUMBER} (has_open_questions marker)"
elif check_marker "ticket_ready"; then
  TARGET_LABEL="qualified"
  LABEL_COLOR="0075ca"
  LABEL_DESC="Ticket is ready for autonomous implementation"
  MARKERS='["ticket_ready"]'
  CONTEXT_MSG="Applied 'qualified' label to ticket #${ISSUE_NUMBER} (ticket_ready marker)"
else
  echo "Warning: no verdict marker from assess-ticket-readiness; no label applied" >&2
  emit_output '[]' "Could not determine verdict: assess-ticket-readiness set no should_close, has_open_questions or ticket_ready marker"
  exit 0
fi

# shellcheck source=lib-labels.sh
source "$(lib_path lib-labels.sh)"
apply_exclusive_label "$OWNER" "$REPO" "$ISSUE_NUMBER" "$TARGET_LABEL" "$LABEL_COLOR" "$LABEL_DESC"

emit_output "$MARKERS" "$CONTEXT_MSG"

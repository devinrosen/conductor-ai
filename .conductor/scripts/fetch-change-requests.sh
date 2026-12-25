#!/usr/bin/env bash
# fetch-change-requests.sh — collect change requests trusted authors posted on
# the PR since the last conductor review (#3308).
#
# Runs at the top of each iterate-pr cycle, before review-pr posts a new review
# (which would empty the window). Reuses fetch-pr-replies.sh for the window, the
# exclusion of the conductor reviews and truncation, then keeps only candidates
# that may steer the pipeline. fetch-pr-replies doesn't filter by login, since
# the reviewer's login may be the user's own (#4164), so the filtering is here:
#   - author_association OWNER, MEMBER or COLLABORATOR (the #3266/#3278 trust rule);
#   - not a Bot: acting on a comment changes code, so bots never qualify;
#   - not triage's own [Pushback on / [Clarify on comments, which are posted as
#     the developer identity and may be the OWNER account;
#   - not conductor's own posts (marked `<!-- conductor-…`, such as the
#     verification report, the coverage report or a gate answer), which may be
#     posted as that account;
#   - not already triaged earlier in this run (comment_id of a change-request
#     entry in an earlier triage-reviews output in PRIOR_CONTEXTS).
# Triage decides which candidates actually ask for a change.
#
# Env: PR_NUMBER, PRIOR_CONTEXTS (or PRIOR_CONTEXTS_FILE, a file holding it, when it is too large
# for the environment, #4413). Failures are non-fatal: emits an empty list.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

emit() {
  # $1 = context string, $2 = change requests JSON array
  jq -cn --arg context "$1" --argjson crs "$2" \
    '{markers: (if ($crs | length) > 0 then ["has_change_requests"] else [] end), context: $context, change_requests: $crs}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# A file that can't be read fails the step: the history is there but unknown.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || {
  echo "fetch-change-requests: PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the earlier review isn't known, so the change requests can't be told apart" >&2
  exit 1
}
if ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  PRIOR_CONTEXTS="[]"
fi

OUT=$(script=$(lib_path fetch-pr-replies) && lib_run "${script}" 2>/dev/null) || OUT=""
REPLIES=$(printf '%s\n' "${OUT}" | sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' \
  | sed '1d;$d' | jq -c '.replies // []' 2>/dev/null) || REPLIES=""
if [ -z "${REPLIES}" ]; then
  emit "Could not read PR replies; no change requests." "[]"
  exit 0
fi

# The history goes in on stdin, never as an argument: it may be over the per-argument limit.
if ! CRS=$(jq -c --argjson replies "${REPLIES}" '
  def json_obj: strings | try fromjson catch empty | objects;
  . as $prior
  | ([ $prior[] | select(.step == "triage-reviews")
     | ((.structured_output // empty) | json_obj) | (.triaged // [])[]?
     | select(.source == "change-request") | .comment_id ]) as $seen
  | [ $replies[]
      | select((.author_association // "") | IN("OWNER", "MEMBER", "COLLABORATOR"))
      | select((.author_type // "") != "Bot")
      | select((.body // "") | (startswith("[Pushback on") or startswith("[Clarify on")) | not)
      | select((.body // "") | contains("<!-- conductor-") | not)
      | select(.id != null and ((.id as $i | $seen | index($i)) == null)) ]' 2>/dev/null \
    <<< "${PRIOR_CONTEXTS}"); then
  emit "Could not filter PR replies; no change requests." "[]"
  exit 0
fi

COUNT=$(jq 'length' <<< "${CRS}")
emit "${COUNT} change request candidates from trusted authors since the last conductor review." "${CRS}"

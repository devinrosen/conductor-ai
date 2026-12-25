#!/usr/bin/env bash
# pushback-disputed.sh — report that a re-review after triage pushback still blocks
# Called as a script step in iterate-pr and quick-fix-pr before the human_review gate.
#
# Env:
#   PR_NUMBER       the PR under review; the branch's PR when empty or a literal placeholder
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array. quick-fix-pr doesn't pass it: its
#                   gate has its own prompt, and approving it accepts nothing.
#
# Emits the `needs_human` marker and a context naming the disputed findings
# (the `[Pushback on ...]` comments posted since the previous conductor review).
#
# What the gate shows (#3865): approving iterate-pr's gate accepts the open blocking findings at
# the reviewed commit, as at the review stop (review-stop.sh, #3853). So the step also always
# emits the review_stop_* record of lib-findings.sh, which conductor-core's
# workflow::review_acceptance reads from this step's row together with the gate's answer, and
# pushback_gate_prompt, the gate's prompt (markdown): every finding recorded, and what each
# answer does. The prompt has its own name so that a stale review_stop_prompt is never shown.
# Both come only from PRIOR_CONTEXTS, never from the comments: anyone can write
# a `[Pushback on ...]` comment, so the disputed list stays out of them. Of a review only the
# URL is used, when its ID is the recorded one.
#
# Every failure is non-fatal: the gate must always be reached, so a failed `gh` call only omits
# that part of the context, and unreadable contexts give an empty record and a prompt that says
# approving accepts nothing.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read gives the empty record, as unreadable contexts do; the helper says why on stderr.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=""

REJECT="**Reject** to stop the run; nothing is accepted. In the queue the item then fails, with your note in the reason. Address the findings, then run \`iterate-pr\` again."

# gate_fields PR URLS_JSON: the review_stop_* record and pushback_gate_prompt, as one JSON
# object. URLS_JSON maps the IDs of the PR's conductor reviews to their URLs. Fails when the
# contexts can't be read.
gate_fields() {
  jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}" || return 1
  jq -ce --arg pr "$1" --argjson urls "$2" --arg reject "${REJECT}" "${FINDINGS_JQ_DEFS}"'
    run_entries as $entries
    | ([ $entries[] | select(.step == "review-aggregator") ] | last // {} | .o // {} | open_blocking) as $blocking
    | review_record($pr; ($entries | latest_review); $blocking) as $record
    | ($record | why_not_accepted) as $why_not
    | ($urls[$record.review_stop_review_id] // "") as $url
    | $record + {pushback_gate_prompt: (
        [ "### The re-review after triage pushed back still requests changes", "",
          (if $url != "" then "Read [the review](\($url)). " else "" end)
            + "Triage'"'"'s replies are the `[Pushback on ...]` comments on the PR.",
          "" ]
        + (if ($blocking | length) > 0 then
             [ "**Open blocking findings:**", "" ] + [ $blocking[] | finding_bullet ] + [ "" ]
           else [] end)
        + [ (if $why_not == "" then ($record | approve_accepts)
             else "**Approve** only ends the loop: the PR will not merge on it, because \($why_not). In the queue the item then fails."
             end),
            "", $reject ]
        | join("\n"))}' <<< "${PRIOR_CONTEXTS}"
}

# emit CONTEXT [PR] [URLS_JSON]
emit() {
  local fields urls="${3:-}"
  [ -n "${urls}" ] || urls='{}'
  if ! fields=$(gate_fields "${2:-}" "${urls}"); then
    # quick-fix-pr passes no contexts, so only contexts that were passed are reported.
    [ -z "${PRIOR_CONTEXTS}" ] \
      || echo "pushback-disputed: could not build the gate record from PRIOR_CONTEXTS" >&2
    fields=$(jq -c --arg reject "${REJECT}" '
    . + {pushback_gate_prompt: (
      "### The re-review after triage pushed back still requests changes\n\n"
      + "The run'"'"'s review history could not be read, so the findings are not listed here: read the latest conductor "
      + "review and the `[Pushback on ...]` comments on the PR.\n\n"
      + "**Approve** only ends the loop: the PR will not merge on it, because the findings are not known. "
      + "In the queue the item then fails.\n\n" + $reject)}' <<< "${NO_REVIEW_RECORD}")
  fi
  jq -c --arg context "$1" '{markers: ["needs_human"], context: $context} + .' <<< "${fields}" \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# pr_number is injected only when the branch has a PR; not a declared input (#3454).
if [ -z "${PR_NUMBER:-}" ] || [[ "${PR_NUMBER}" == *"{{"* ]]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit "Re-review after pushback still requests changes. A human needs to dismiss the review or address the findings."
  exit 0
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
REVIEWS='[]'
COMMENTS='[]'
if [ -n "${OWNER_REPO}" ]; then
  # Formal reviews or review comments, whichever the repo's review delivery uses (#3626).
  # Folded review comments stay in the list, so the one before the re-review is still there.
  REVIEWS=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}") || REVIEWS='[]'
  COMMENTS=$(gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments" --jq '.[]' 2>/dev/null | jq -s '.' 2>/dev/null) || COMMENTS='[]'
fi

# Conductor reviews, oldest first. The re-review is the last; pushback was
# posted after the one before it.
CONDUCTOR=$(echo "${REVIEWS}" | jq -c '
  [.[] | select((.body // "") | contains("<!-- conductor-review -->"))]
  | sort_by(.submitted_at)' 2>/dev/null) || CONDUCTOR='[]'
REVIEW_URL=$(echo "${CONDUCTOR}" | jq -r 'last | .html_url // empty' 2>/dev/null || true)
REVIEW_URLS=$(echo "${CONDUCTOR}" | jq -c 'map({key: (.id | tostring), value: (.html_url // "")}) | from_entries' 2>/dev/null) || REVIEW_URLS='{}'
PREV_AT=$(echo "${CONDUCTOR}" | jq -r 'if length > 1 then .[-2].submitted_at else "" end' 2>/dev/null || true)

DISPUTED=$(echo "${COMMENTS}" | jq -r --arg since "${PREV_AT}" '
  [.[] | select((.body // "") | startswith("[Pushback on "))
       | select($since == "" or .created_at > $since)
       | (.body | split("\n") | .[0] | split("]:") | .[0] | ltrimstr("[Pushback on "))]
  | join("; ")' 2>/dev/null || true)

CTX="Re-review after pushback still requests changes on PR #${PR_NUMBER}"
[ -n "${REVIEW_URL}" ] && CTX="${CTX} (${REVIEW_URL})"
CTX="${CTX}."
[ -n "${DISPUTED}" ] && CTX="${CTX} Disputed: ${DISPUTED}."
CTX="${CTX} A human needs to dismiss the review or address the findings."
emit "${CTX}" "${PR_NUMBER}" "${REVIEW_URLS}"

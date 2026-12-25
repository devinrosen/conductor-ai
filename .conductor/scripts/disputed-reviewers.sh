#!/usr/bin/env bash
# disputed-reviewers.sh — which reviewers a pushback-only re-review must re-run (#3720).
#
# Runs as iterate-pr's and quick-fix-pr's `disputed-reviewers` step, just before the
# pushback-only `call workflow review-pr`. Pure: reads only PRIOR_CONTEXTS, no gh or git.
# Never name this step review-*: aggregate-reviews.sh counts every review-* step as a reviewer.
#
# Env: PRIOR_CONTEXTS — the engine's prior_contexts JSON array.
#
# The disputed reviewers are the union of
#   - every reviewer of the latest review-aggregator entry's blocking findings (.reviewer and
#     .also_raised_by[] of posted_blocking, lib-findings.sh): the review being disputed, and
#   - every reviewer of the latest triage-reviews entry's finding entries (source "finding" or
#     none) with outcome pushback or clarify,
# each mapped to its step name (lib-reviewers.sh's reviewer_step).
#
# Emits `only_reviewers`: the step names, comma-separated, for review-pr's only_reviewers
# input. It is "" (review-pr runs the full review, as before #3720) when the set is empty or a
# name doesn't map to a reviewer step (the aggregator's synthetic "Aggregator" finding).
# Always emitted, since exported variables persist across loop iterations. Never fails.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-reviewers.sh
source "$(lib_path lib-reviewers.sh)"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

emit() { # ONLY_REVIEWERS CONTEXT
  jq -cn --arg only "$1" --arg context "$2" '{markers: [], context: $context, only_reviewers: $only}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read counts as no history: the full review runs.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=""
if [ -z "${PRIOR_CONTEXTS}" ] || ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  emit "" "No prior contexts to read the disputed reviewers from; running the full review."
  exit 0
fi

# {names: [display names], steps: [step names, "" when unmapped]}
if ! RESULT=$(jq -c "$(reviewers_jq)${FINDINGS_JQ_DEFS}"'
  def latest($s): [ .[] | select(.step == $s) ] | last // null | if . == null then {} else parsed end;
  . as $all
  | ($all | latest("review-aggregator")) as $agg
  | ($all | latest("triage-reviews")) as $triage
  | [ $agg | posted_blocking | objects | (.reviewer // empty), ((.also_raised_by // [])[]?) ]
    as $blocking
  | [ ($triage.triaged // [])[]? | objects
      | select(((.source // "finding") == "finding") and ((.outcome // "") | IN("pushback", "clarify")))
      | (.reviewer // empty) ] as $pushed
  | [ ($blocking + $pushed)[] | strings | gsub("^\\s+|\\s+$"; "") | select(. != "") ] | unique as $names
  | {names: $names, steps: [ $names[] | {name: ., step: reviewer_step} ]}
' <<< "${PRIOR_CONTEXTS}"); then
  emit "" "Could not read the disputed reviewers; running the full review."
  exit 0
fi

NAMES=$(jq -r '.names | join(", ")' <<< "${RESULT}")
if [ "$(jq '.names | length' <<< "${RESULT}")" -eq 0 ]; then
  emit "" "No disputed reviewer found in the review or triage; running the full review."
  exit 0
fi
UNMAPPED=$(jq -r '[.steps[] | select(.step == "") | .name] | join(", ")' <<< "${RESULT}")
if [ -n "${UNMAPPED}" ]; then
  emit "" "Disputed findings from ${UNMAPPED} belong to no reviewer step; running the full review."
  exit 0
fi
ONLY=$(jq -r '[.steps[].step] | unique | join(",")' <<< "${RESULT}")
emit "${ONLY}" "Disputed reviewers: ${NAMES}; re-reviewing only ${ONLY} when the review can be carried."

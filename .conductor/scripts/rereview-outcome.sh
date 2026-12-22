#!/usr/bin/env bash
# rereview-outcome.sh — resolve-base-conflict's last step: pass the re-review's verdict up to the
# caller as this workflow's own marker (#4211).
#
# A caller reads a called workflow's markers from its last step, and its direct child's steps by
# name, but not a grandchild's: prepare-merge can't read review-pr's review-aggregator through
# resolve-base-conflict. This step reads review-aggregator's entry in PRIOR_CONTEXTS, which holds
# the called review-pr's steps, and emits rereview_blocking when the review has a blocking finding,
# so prepare-merge's one iterate-pr fix round reads `resolve-base-conflict.rereview_blocking`.
#
# No review-aggregator entry (review-pr reused an earlier review, or a dry run) emits nothing, as
# the missing marker did before. PRIOR_CONTEXTS that can't be read emits nothing too, with a
# warning on stderr: the recheck after the conflict still needs an All Clear review on the new
# head, so a blocking review can't merge unseen. Exit 0 on any input.
#
# Env: PRIOR_CONTEXTS (the engine's JSON array of earlier step results).
set -uo pipefail

emit() { # MARKERS(JSON) CONTEXT
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$(jq -cn --argjson m "$1" --arg c "$2" '{markers: $m, context: $c}')"
  exit 0
}

contexts="${PRIOR_CONTEXTS:-[]}"
case "${contexts}" in
  '{{'*'}}' | '') contexts="[]" ;;
esac

if ! verdict=$(jq -r '
    ([ .[]? | select(.step == "review-aggregator") ] | last) as $agg
    | if $agg == null then "none"
      elif (($agg.markers // []) | index("has_blocking_findings")) != null then "blocking"
      else "clear" end' <<< "${contexts}" 2>/dev/null); then
  echo "rereview-outcome: PRIOR_CONTEXTS could not be read; no fix round" >&2
  emit '[]' "The re-review's result could not be read; no fix round (the recheck still needs an All Clear review)."
fi

case "${verdict}" in
  blocking) emit '["rereview_blocking"]' "The re-review after the conflict resolution has a blocking finding." ;;
  clear) emit '[]' "The re-review after the conflict resolution has no blocking finding." ;;
  *) emit '[]' "No re-review result (an earlier review was reused, or a dry run)." ;;
esac

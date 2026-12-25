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
# With ASK_SIGN_OFF=true, a complete review blocked only by sign-off findings with a file (removed or
# flipped tests, #4301) emits nothing: a person decides those at prepare-merge's human_review gate,
# and a fix round would ask at iterate-pr's review stop first, whose answer doesn't count after an
# agent's resolution (#4210).
#
# Env: PRIOR_CONTEXTS (the engine's JSON array of earlier step results), ASK_SIGN_OFF (the caller's
# ask_sign_off input; anything but "true" is off).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

emit() { # MARKERS(JSON) CONTEXT
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$(jq -cn --argjson m "$1" --arg c "$2" '{markers: $m, context: $c}')"
  exit 0
}

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read counts as contexts that can't be read.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS="not readable"
contexts="${PRIOR_CONTEXTS:-[]}"
case "${contexts}" in
  '{{'*'}}' | '') contexts="[]" ;;
esac

if ! verdict=$(jq -r --arg ask "${ASK_SIGN_OFF:-false}" "${FINDINGS_JQ_DEFS}"'
    (run_entries | latest_review) as $review
    | ([ .[]? | select(.step == "review-aggregator") ] | last) as $agg
    | if $agg == null then "none"
      elif (($agg.markers // []) | index("has_blocking_findings")) != null then
        ($agg | parsed | open_blocking) as $open
        | if $ask == "true" and ($review.incomplete != true) and ($open | length) > 0 and all($open[]; is_sign_off and .file != "")
          then "sign_off" else "blocking" end
      else "clear" end' <<< "${contexts}" 2>/dev/null); then
  echo "rereview-outcome: PRIOR_CONTEXTS could not be read; no fix round" >&2
  emit '[]' "The re-review's result could not be read; no fix round (the recheck still needs an All Clear review)."
fi

case "${verdict}" in
  blocking) emit '["rereview_blocking"]' "The re-review after the conflict resolution has a blocking finding." ;;
  sign_off) emit '[]' "The re-review after the conflict resolution is blocked only by removed or flipped tests; the merge gate asks a person about them." ;;
  clear) emit '[]' "The re-review after the conflict resolution has no blocking finding." ;;
  *) emit '[]' "No re-review result (an earlier review was reused, or a dry run)." ;;
esac

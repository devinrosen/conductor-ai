#!/usr/bin/env bash
# needs-triage.sh — decide whether iterate-pr runs triage this cycle (#3308).
#
# The workflow DSL has no `or`, so this combines the two triggers: the latest
# review-aggregator has blocking findings, or the latest fetch-change-requests
# found change request candidates. Emits the needs_triage marker when either holds.
#
# Review stop (#3721): when this cycle's review-stop step stopped at the human_approval gate
# (the latest review-stop entry carries stop_for_review), the gate's feedback decides:
#   - approved without feedback: no triage, so nothing is pushed and the loop ends;
#   - approved with feedback: triage runs, and the feedback is exported as
#     review_gate_feedback for the triage brief, which treats it as authoritative.
# Otherwise GATE_FEEDBACK is ignored (it can be an earlier iteration's), and the step decides
# as before. review_gate_feedback is always emitted ("" unless this cycle stopped with
# feedback), since exported variables persist across loop iterations.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array.
#   GATE_FEEDBACK   the human_approval gate's feedback ({{human_approval.feedback}}); a
#                   placeholder the engine left literal counts as empty.
set -uo pipefail

PRIOR_CONTEXTS="${PRIOR_CONTEXTS:-}"
if ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  PRIOR_CONTEXTS="[]"
fi

GATE_FEEDBACK="${GATE_FEEDBACK:-}"
case "${GATE_FEEDBACK}" in
  '{{'*'}}') GATE_FEEDBACK="" ;;
esac

jq -c --arg feedback "${GATE_FEEDBACK}" '
  def json_obj: strings | try fromjson catch empty | objects;
  def has_marker($m): ((.markers // []) | index($m) != null);
  ([ .[] | select(.step == "review-aggregator") ] | last // {}) as $agg
  | ([ .[] | select(.step == "fetch-change-requests") ] | last // {}) as $fcr
  | ([ .[] | select(.step == "review-stop") ] | last // {}) as $stop
  | ($stop | has_marker("stop_for_review")) as $stopped
  | ($feedback | gsub("^\\s+|\\s+$"; "")) as $fb
  | ($agg | has_marker("has_blocking_findings")) as $blocking
  | ([ ($fcr.structured_output // empty) | json_obj | (.change_requests // [])[] ] | length) as $crs
  | if $stopped and $fb == "" then
      {markers: [], review_gate_feedback: "",
       context: "Stopped at the review gate; approved without feedback, skipping triage."}
    elif $stopped then
      {markers: ["needs_triage"], review_gate_feedback: $fb,
       context: ("Stopped at the review gate; approved with feedback, triaging with it: " + $fb)}
    else
      ($blocking or $crs > 0) as $need
      | {markers: (if $need then ["needs_triage"] else [] end),
         review_gate_feedback: "",
         context: (if $need
           then "Triage needed: " + (if $blocking then "blocking findings" else "no blocking findings" end)
                + ", " + ($crs | tostring) + " change request candidates."
           else "No blocking findings or change requests; skipping triage." end)}
    end
' <<< "${PRIOR_CONTEXTS}" | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

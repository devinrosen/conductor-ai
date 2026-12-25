#!/usr/bin/env bash
# needs-triage.sh — decide whether iterate-pr runs triage this cycle (#3308).
#
# The workflow DSL has no `or`, so this combines the two triggers: the latest
# review-aggregator has blocking findings (the has_blocking_findings marker, or any in
# posted_blocking, lib-findings.sh: what the review stop shows), or the latest fetch-change-requests
# found change request candidates. Emits the needs_triage marker when either holds.
#
# Review stop (#3721, #3724): when this cycle's review-stop step stopped at the human_approval
# gate (the latest review-stop entry carries stop_for_review), the gate's answer decides:
#   - approved (with or without a note): no triage, so nothing is pushed and the loop ends;
#     the PR is accepted as it stands, and a note is not sent to the developer;
#   - rejected (the gate has on_reject = continue, and iterate-pr then runs the
#     stop-gate-rejected step, whose entry follows this cycle's review-stop entry): triage
#     runs, and the feedback, if any, is exported as review_gate_feedback for the triage
#     brief, which treats it as authoritative. Without feedback triage runs as usual.
# Otherwise GATE_FEEDBACK is ignored (it can be an earlier iteration's), and the step decides
# as before. review_gate_feedback is always emitted ("" unless this cycle's gate was rejected
# with feedback), since exported variables persist across loop iterations.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array (or PRIOR_CONTEXTS_FILE, a file
#                   holding it, when it is too large for the environment).
#   GATE_FEEDBACK   the human_approval gate's feedback ({{human_approval.feedback}}); a
#                   placeholder the engine left literal counts as empty.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read fails the step: the history is there but unknown.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || {
  echo "needs-triage: PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the earlier reviews aren't known, so triage can't be decided" >&2
  exit 1
}
if ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  PRIOR_CONTEXTS="[]"
fi

GATE_FEEDBACK="${GATE_FEEDBACK:-}"
case "${GATE_FEEDBACK}" in
  '{{'*'}}') GATE_FEEDBACK="" ;;
esac

jq -c --arg feedback "${GATE_FEEDBACK}" "${FINDINGS_JQ_DEFS}"'
  def has_marker($m): ((.markers // []) | index($m) != null);
  ([ .[] | select(.step == "review-aggregator") ] | last // {}) as $agg
  | ([ .[] | select(.step == "fetch-change-requests") ] | last // {}) as $fcr
  | ([ .[] | select(.step == "review-stop") ] | last // {}) as $stop
  | ($stop | has_marker("stop_for_review")) as $stopped
  | ([ to_entries[] | select(.value.step == "review-stop") | .key ] | last // -1) as $stop_at
  | ([ to_entries[] | select(.value.step == "stop-gate-rejected") | .key ] | last // -1) as $rejected_at
  | ($stopped and $rejected_at > $stop_at) as $rejected
  | ($feedback | gsub("^\\s+|\\s+$"; "")) as $fb
  | (($agg | has_marker("has_blocking_findings"))
     or ([ $agg | parsed | posted_blocking ] | length) > 0) as $blocking
  | ([ ($fcr.structured_output // empty) | json_obj | (.change_requests // [])[] ] | length) as $crs
  | if $stopped and ($rejected | not) then
      {markers: [], review_gate_feedback: "",
       context: "Stopped at the review gate; approved, so the PR is accepted as it stands and triage is skipped."}
    elif $rejected and $fb == "" then
      {markers: ["needs_triage"], review_gate_feedback: "",
       context: "Stopped at the review gate; rejected without feedback, so another round triages as usual."}
    elif $rejected then
      {markers: ["needs_triage"], review_gate_feedback: $fb,
       context: ("Stopped at the review gate; rejected with feedback, so another round triages with it: " + $fb)}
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

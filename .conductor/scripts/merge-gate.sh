#!/usr/bin/env bash
# merge-gate.sh — decides whether verify-and-merge asks a person before the merge, and writes
# the gate's prompt (#3778).
#
# The run asks when a criterion of the verification report needs a person, when the run was
# started with confirm=true, or both: one gate covers them (the workflow language has no `or`,
# so a script combines them). It runs after post-verification, which refuses a failed or
# incomplete report, so a failed criterion never gets here. Pure: no gh or git.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array. The report is the latest
#                   verify-acceptance entry; prior_output may be refresh-summary's by now.
#   CONFIRM         the workflow's confirm input, true or false
#   PR_NUMBER       from check-pr-ready
#
# Emits merge_gate_prompt (Markdown, "" when not asking), asked_person ("true" or "false", for
# sync-base.sh), shown_criteria (the criteria the prompt lists, as a JSON array in a string, for
# the second check after a conflicting base merge) and the ask_person marker when asking.
# Fails closed: an unreadable report or a CONFIRM that isn't true or false fails the run,
# which never goes on without a gate it may have needed.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-criteria.sh
source "$(lib_path lib-criteria.sh)"

# An error, not a refusal: no FLOW_STOP marker, so the run shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
case "${CONFIRM:-}" in
  true|false) ;;
  *) fail "CONFIRM must be true or false, got \"${CONFIRM:-}\"; nothing was merged" ;;
esac

REPORT=$(jq -ce '
  [ .[] | select(type == "object" and .step == "verify-acceptance") ] | last
  | [ .structured_output, .context ]
  | map(strings | try fromjson catch empty | objects) | first
  | select(.verified == true and (.criteria | type) == "array" and all(.criteria[]; type == "object"))
' <<< "${PRIOR_CONTEXTS:-}" 2>/dev/null) \
  || fail "could not read a verified report from verify-acceptance to decide whether a person must check something; nothing was merged"

# The text of a criterion goes after a fixed bold lead-in and on one line, so it can't open a
# heading, a list or a code fence. It isn't backslash-escaped: some hosts show the prompt as
# plain text. The engine substitutes the prompt in one pass, so a {{name}} in it stays literal.
OUTPUT=$(jq -c --argjson confirm "${CONFIRM}" --arg n "${PR_NUMBER}" "${CRITERIA_JQ_DEFS}"'
  [ .criteria[] | select(crit_status == "needs_person") ] as $ask
  | ($ask | length) as $count
  | if $count > 0 then
      { markers: ["ask_person"],
        asked_person: "true",
        shown_criteria: ([ $ask[] | .criterion ] | tojson),
        context: "Asking a person before the merge: \($count) \(if $count == 1 then "criterion needs" else "criteria need" end) a check.",
        merge_gate_prompt: (
          [ "PR #\($n) passed its checks, but \(if $count == 1 then "1 acceptance criterion needs" else "\($count) acceptance criteria need" end) a person to check before the merge:",
            "" ]
          + [ $ask | to_entries[]
              | (.value.criterion | crit_line(300)) as $what
              | ((.value.evidence // "") | tostring | gsub("\\s+"; " ") | length > 1000) as $cut
              | (.value.evidence | crit_line(1000)) as $how
              | "\(.key + 1). **Criterion:** \(if $what == "" then "(not named)" else $what end)  ",
                "   **Check:** \(if $how == "" then "no instructions were given; see the verification report on the PR"
                                elif $cut then $how + " (the full text is in the report on the PR)"
                                else $how end)",
                "" ]
          + [ "**Approve** to squash-merge. **Reject** to leave the PR open, with your note as the reason. "
              + "Your answer and note are posted on the PR, next to the full verification report." ]
          | join("\n")) }
    elif $confirm then
      { markers: ["ask_person"],
        asked_person: "true",
        shown_criteria: "[]",
        context: "Asking a person before the merge: the run was started with confirm=true.",
        merge_gate_prompt: "verify-and-merge posted its verification report on the PR (see the post-verification step). The Summary may have been refreshed from the final diff. Approve to squash-merge, or reject to leave the PR open." }
    else
      { markers: [], asked_person: "false", shown_criteria: "[]", context: "No criterion needs a person; merging without a gate.", merge_gate_prompt: "" }
    end
' <<< "${REPORT}") || fail "could not build the gate prompt; nothing was merged"

printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${OUTPUT}"

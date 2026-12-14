#!/usr/bin/env bash
# merge-gate.sh — decides whether verify-and-merge asks a person before the merge, and writes
# the gate's prompt (#3778).
#
# The run asks when the PR's review was withheld because the PR changes the review pipeline
# (#3846), when a criterion of the verification report needs a person, or when the run was
# started with confirm=true: one gate covers them all (the workflow language has no `or`,
# so a script combines them). It runs after post-verification, which refuses a failed or
# incomplete report, so a failed criterion never gets here. Pure: no gh or git.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array. The report is the latest
#                   verify-acceptance entry; prior_output may be refresh-summary's by now.
#   CONFIRM         the workflow's confirm input, true or false
#   PR_NUMBER       from check-pr-ready
#   REVIEW_WITHHELD, WITHHELD_FILES, PR_URL, HEAD_SHA
#                   from check-pr-ready too: whether the review was withheld, the changed
#                   review-pipeline files (a JSON array), the PR's link and the head. An unset
#                   REVIEW_WITHHELD is false: the run's workflow definition is older than it.
#
# Emits merge_gate_prompt (Markdown, "" when not asking), asked_person ("true" or "false", for
# sync-base.sh), shown_criteria (the criteria the prompt lists, as a JSON array in a string, for
# the second check after a conflicting base merge), asked_sign_off ("true" when the prompt asks
# about a withheld review, for record-gate-answer.sh) and the ask_person marker when asking.
# Fails closed: an unreadable report or file list, or a CONFIRM or REVIEW_WITHHELD that isn't
# true or false, fails the run, which never goes on without a gate it may have needed.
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
REVIEW_WITHHELD="${REVIEW_WITHHELD-false}"
case "${REVIEW_WITHHELD}" in
  true|false) ;;
  *) fail "REVIEW_WITHHELD must be true or false, got \"${REVIEW_WITHHELD}\"; nothing was merged" ;;
esac
FILES="[]"
URL=""
if [ "${REVIEW_WITHHELD}" = "true" ]; then
  [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA to ask a sign-off for; nothing was merged"
  FILES=$(jq -ce 'select(type == "array" and all(.[]; type == "string"))' <<< "${WITHHELD_FILES:-}" 2>/dev/null) \
    || fail "could not read which review-pipeline files the PR changes; nothing was merged"
  [[ "${PR_URL:-}" =~ ^https://[^[:space:]]+$ ]] && URL="${PR_URL}"
fi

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
# File names come from the PR as well: each is one line of inline code, without backticks.
OUTPUT=$(jq -c --argjson confirm "${CONFIRM}" --arg n "${PR_NUMBER}" --argjson withheld "${REVIEW_WITHHELD}" \
  --argjson files "${FILES}" --arg url "${URL}" --arg sha "${HEAD_SHA:-}" "${CRITERIA_JQ_DEFS}"'
  [ .criteria[] | select(crit_status == "needs_person") ] as $ask
  | ($ask | length) as $count
  | (if $withheld then
       [ (if ($files | length) == 0
          then "**The review of PR #\($n) doesn\u0027t count as an approval: conductor couldn\u0027t check whether the PR changes the review pipeline.**"
          else "**PR #\($n) changes the review pipeline that reviewed it, so its review doesn\u0027t count as an approval.**" end),
         "" ]
       + (if $url == "" then [] else [ $url, "" ] end)
       + [ "This answer is for head `\($sha[0:7])`.", "" ]
       + (if ($files | length) == 0 then [ "Check the PR\u0027s changes by hand.", "" ]
          else
            [ "Changed review-pipeline files:", "" ]
            + [ $files[:20][] | "- `" + (crit_line(200) | gsub("`"; "")) + "`" ]
            + (if ($files | length) > 20 then [ "- and \(($files | length) - 20) more" ] else [] end)
            + [ "", "Check these changes by hand.", "" ]
          end)
     else [] end) as $sign_off
  | if $withheld or $count > 0 then
      { markers: ["ask_person"],
        asked_person: "true",
        asked_sign_off: ($withheld | tostring),
        shown_criteria: ([ $ask[] | .criterion ] | tojson),
        context: ("Asking a person before the merge: "
          + ([ (if $withheld then "the review was withheld (review pipeline)" else empty end),
               (if $count > 0 then "\($count) \(if $count == 1 then "criterion needs" else "criteria need" end) a check" else empty end) ]
             | join(", and ")) + "."),
        merge_gate_prompt: (
          $sign_off
          + (if $count == 0 then [] else [ "PR #\($n) passed its checks, but \(if $count == 1 then "1 acceptance criterion needs" else "\($count) acceptance criteria need" end) a person to check before the merge:",
            "" ] end)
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
              + "Your answer and note are posted on the PR, next to the full verification report."
              + (if $withheld then " A merge of the base branch alone needs no new answer; any other new commit does." else "" end) ]
          | join("\n")) }
    elif $confirm then
      { markers: ["ask_person"],
        asked_person: "true",
        asked_sign_off: "false",
        shown_criteria: "[]",
        context: "Asking a person before the merge: the run was started with confirm=true.",
        merge_gate_prompt: "verify-and-merge posted its verification report on the PR (see the post-verification step). The Summary may have been refreshed from the final diff. Approve to squash-merge, or reject to leave the PR open." }
    else
      { markers: [], asked_person: "false", asked_sign_off: "false", shown_criteria: "[]", context: "No criterion needs a person; merging without a gate.", merge_gate_prompt: "" }
    end
' <<< "${REPORT}") || fail "could not build the gate prompt; nothing was merged"

printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${OUTPUT}"

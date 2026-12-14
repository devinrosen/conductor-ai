#!/usr/bin/env bash
# review-stop.sh — stop iterate-pr at the human_approval gate on a repeated finding or at the
# round cap (#3721).
#
# Runs as iterate-pr's `review-stop` step, after each cycle's review (a reused review or
# `call workflow review-pr`) and before needs-triage. Pure: reads only PRIOR_CONTEXTS and
# MAX_REVIEW_ROUNDS, no gh or git. Never name this step review-*: aggregate-reviews.sh counts
# every review-* step as a reviewer.
#
# Env:
#   PRIOR_CONTEXTS     the engine's prior_contexts JSON array
#   MAX_REVIEW_ROUNDS  the round cap, a positive integer counting the first review. Empty, a
#                      placeholder the engine left literal, or anything else falls back to 3.
#
# Rounds: round k is the k-th review-aggregator entry in PRIOR_CONTEXTS (reused reviews, full
# reviews and pushback re-reviews alike, as hook-context.sh counts hook_review_rounds). A
# triage-reviews entry belongs to the round of the aggregator before it, and only triage
# entries before the latest aggregator count as earlier rounds.
#
# Repeat: a blocking finding of the latest review-aggregator repeats when an earlier round's
# triage pushed back on, asked to clarify, or addressed a finding (source "finding" or none;
# change requests are ignored) that matches it:
#   - the same reviewer: the finding's reviewer or any of its also_raised_by, against the
#     triage entry's reviewer and the also_raised_by of the earlier aggregator finding it
#     triaged;
#   - the same file (compared exactly after trimming whitespace);
#   - a near line: within 10 lines, or either line is 0 or missing. A finding with
#     carried_from matches whatever its line: the aggregator already decided it is the same.
# Cap: the number of rounds is at least MAX_REVIEW_ROUNDS and the latest review still has
# blocking findings.
#
# Emits the stop_for_review marker on either stop, plus review_stop_reason (repeat, cap,
# repeat+cap or ""), review_rounds (the round count, a string), review_stop_prompt (the
# gate prompt, markdown; "" without a stop) and the latest review's numbers (#3833), also
# strings: review_blocking (its blocking findings), review_repeated (how many of them repeat)
# and review_max_rounds (the cap in effect). Those three are set whenever a review was read,
# "0" for no findings, and all "" when none was: no aggregator entry yet, or unreadable
# contexts. Every field is always emitted, since exported variables persist across loop
# iterations. Never fails: bad input means no stop.
# The matching helpers (trim, near, names, ...) live in lib-findings.sh, shared with
# triage-coverage.sh (#3737).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"

DEFAULT_MAX_REVIEW_ROUNDS=3

emit() { # MARKER_JSON CONTEXT REASON ROUNDS PROMPT [BLOCKING REPEATED MAX_ROUNDS]
  jq -cn --argjson markers "$1" --arg context "$2" --arg reason "$3" --arg rounds "$4" --arg prompt "$5" \
    --arg blocking "${6:-}" --arg repeated "${7:-}" --arg max_rounds "${8:-}" \
    '{markers: $markers, context: $context, review_stop_reason: $reason, review_rounds: $rounds,
      review_blocking: $blocking, review_repeated: $repeated, review_max_rounds: $max_rounds,
      review_stop_prompt: $prompt}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

MAX="${MAX_REVIEW_ROUNDS:-}"
MAX_NOTE=""
if [[ ! "${MAX}" =~ ^[1-9][0-9]{0,5}$ ]]; then
  if [ -n "${MAX}" ]; then
    case "${MAX}" in
      '{{'*'}}') ;;
      *) MAX_NOTE=" (MAX_REVIEW_ROUNDS \"${MAX}\" is not a positive integer; using ${DEFAULT_MAX_REVIEW_ROUNDS})" ;;
    esac
  fi
  MAX="${DEFAULT_MAX_REVIEW_ROUNDS}"
fi

PRIOR_CONTEXTS="${PRIOR_CONTEXTS:-}"
if [ -z "${PRIOR_CONTEXTS}" ] || ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  emit '[]' "No prior contexts to check for a repeated finding or the round cap; no stop." "" "" ""
  exit 0
fi

if ! RESULT=$(jq -c --argjson max "${MAX}" "${FINDINGS_JQ_DEFS}"'
  def join_rounds: map(tostring) | join(", ");
  def did: . as $o | {pushback: "pushed back on", clarify: "asked to clarify", address: "addressed"} | .[$o | tostring] // $o;

  [ to_entries[] | .value as $v | select($v | type == "object") | {idx: .key, step: ($v.step // ""), o: ($v | parsed)} ]
  as $entries
  | [ $entries[] | select(.step == "review-aggregator") ] as $aggs
  | if ($aggs | length) == 0 then {rounds: 0, blocking: [], repeats: []} else
    ($aggs | length) as $cur
    | ($aggs | last) as $latest
    | def round_of($i): [ $aggs[] | select(.idx < $i) ] | length;
      def blocking_of($a): [ ($a.o.blocking_findings // [])[]? | objects
                             | . + {file: ((.file // "") | trim), line: lineno, names: names} ];
    [ range(0; $cur - 1) as $k | blocking_of($aggs[$k])[] | . + {round: ($k + 1)} ] as $earlier_findings
    | [ $entries[] | select(.step == "triage-reviews" and .idx < $latest.idx)
        | round_of(.idx) as $r | select($r >= 1)
        | (.o.triaged // [])[]? | objects
        | select(((.source // "finding") == "finding")
                 and ((.outcome // "") | IN("pushback", "clarify", "address")))
        | . + {file: ((.file // "") | trim), line: lineno, round: $r} ] as $triaged0
    | [ $triaged0[] | . as $t
        | ([ $earlier_findings[] | select(.round == $t.round and .file == $t.file and .line == $t.line
                                         and (.names | index(($t.reviewer // "") | trim)) != null) ]
           | map(.names[]) ) as $also
        | . + {names: ((([ (.reviewer // empty) | strings | trim ]) + $also) | unique)} ] as $triaged
    | blocking_of($latest) as $blocking
    | [ $blocking[] | . as $f
        | (((.carried_from // "") | tostring) != "") as $carried
        | def matches($e): ($e.file == $f.file)
            and any($e.names[]; . as $n | $f.names | index($n) != null)
            and ($carried or near($e.line; $f.line));
        [ $triaged[] | select(matches(.)) ] as $hits
        | select(($hits | length) > 0)
        | ([ $earlier_findings[] | select(matches(.)) | .round ] + [ $hits[].round ] + [ $cur ] | unique) as $seen
        | $f + {after: ($hits | last), seen: $seen} ] as $repeats
    | {rounds: $cur, blocking: $blocking, repeats: $repeats}
    end
  | . as $r
  | ($r.repeats | length > 0) as $repeat
  | ($r.rounds >= $max and ($r.blocking | length) > 0) as $cap
  | (if $repeat and $cap then "repeat+cap" elif $repeat then "repeat" elif $cap then "cap" else "" end) as $reason
  | {rounds: $r.rounds, reason: $reason,
     repeated: ($r.repeats | length), blocking: ($r.blocking | length),
     prompt: (if $reason == "" then "" else
       ([ "### Review stopped at round \($r.rounds): "
          + ([ (if $repeat then "a blocking finding came back after triage" else empty end),
               (if $cap then "the round cap (\($max) review rounds) is reached with blocking findings open" else empty end) ]
             | join("; ")),
          "" ]
        + (if $repeat then
             [ "**Repeated findings** (raised again after an earlier round triaged them):", "" ]
             + [ $r.repeats[]
                 | "- **\(.reviewer // "?")** \(where): \(.message // .title // "" | short) — "
                   + "\(.after.outcome | did) in round \(.after.round)"
                   + (if ((.after.reason // "") | oneline) != "" then ": \(.after.reason | short)" else "" end)
                   + "; raised in rounds \(.seen | join_rounds)" ]
             + [ "" ]
           else [] end)
        + (if $cap then
             [ "**Open blocking findings** (round \($r.rounds) of \($max)):", "" ]
             + [ $r.blocking[]
                 | "- **\(.reviewer // "?")** \(where) (\(.severity // "warning")): \(.message // .title // "" | short)" ]
             + [ "" ]
           else [] end)
        + [ "**Approve** to accept the PR as it stands and stop iterating (a note is not sent to the developer). "
            + "**Reject** to run another round: feedback, if you give it, goes to the developer as guidance. "
            + "To stop the run, cancel it." ]
        | join("\n"))
     end)}
' <<< "${PRIOR_CONTEXTS}" 2>/dev/null); then
  emit '[]' "Could not read the review history; no stop.${MAX_NOTE}" "" "" ""
  exit 0
fi

ROUNDS=$(jq -r '.rounds' <<< "${RESULT}")
REASON=$(jq -r '.reason' <<< "${RESULT}")
PROMPT=$(jq -r '.prompt' <<< "${RESULT}")
REPEATED=$(jq -r '.repeated' <<< "${RESULT}")
BLOCKING=$(jq -r '.blocking' <<< "${RESULT}")

if [ "${ROUNDS}" = "0" ]; then
  emit '[]' "No review-aggregator entry yet; no stop.${MAX_NOTE}" "" "0" ""
  exit 0
fi

case "${REASON}" in
  "")
    emit '[]' "Review round ${ROUNDS} of ${MAX}, ${BLOCKING} blocking findings, none repeated; no stop.${MAX_NOTE}" \
      "" "${ROUNDS}" "" "${BLOCKING}" "${REPEATED}" "${MAX}" ;;
  *)
    emit '["stop_for_review"]' \
      "Stopping at the review gate (${REASON}): round ${ROUNDS} of ${MAX}, ${BLOCKING} blocking findings, ${REPEATED} repeated.${MAX_NOTE}" \
      "${REASON}" "${ROUNDS}" "${PROMPT}" "${BLOCKING}" "${REPEATED}" "${MAX}" ;;
esac

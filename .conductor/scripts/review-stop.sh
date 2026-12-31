#!/usr/bin/env bash
# review-stop.sh — stop iterate-pr at the human_approval gate on a repeated finding or at the
# round cap (#3721).
#
# Runs as iterate-pr's `review-stop` step, after each cycle's review (a reused review or
# `call workflow review-pr`) and before needs-triage. It reads only the variables below, and calls
# no gh or git. Never name this step review-*: aggregate-reviews.sh counts
# every review-* step as a reviewer.
#
# Env:
#   PRIOR_CONTEXTS     the engine's prior_contexts JSON array (or PRIOR_CONTEXTS_FILE, a file
#                      holding it, when it is too large for the environment: #4413)
#   MAX_REVIEW_ROUNDS  the round cap, a positive integer counting the first review. Empty or
#                      anything else falls back to 3.
#   PR_NUMBER          the PR under review; recorded with the stop (below)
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
# A blocking finding here and below is one the posted review carries (posted_blocking,
# lib-findings.sh): the aggregator's, plus Security findings that only a bot answered.
#
# Cap: the number of rounds is at least MAX_REVIEW_ROUNDS and the latest review still has
# blocking findings.
#
# Sign-off (#3986): every blocking finding of the latest review (at least one) has
# `sign_off: true`: an uncited removed or flipped test, which only a person can clear. The agents
# have nothing left to do, so another round would be wasted. The prompt says approving accepts
# the removal and rejecting with feedback (for example "restore `X`") runs another round.
#
# Emits the stop_for_review marker on any stop, plus review_stop_reason (sign_off, repeat, cap,
# joined with "+" when several hold, such as repeat+cap or sign_off+cap, or ""), review_rounds (the round count, a string), review_stop_prompt (the
# gate prompt, markdown; "" without a stop) and the latest review's numbers (#3833), also
# strings: review_blocking (its blocking findings), review_repeated (how many of them repeat)
# and review_max_rounds (the cap in effect). Those three are set whenever a review was read,
# "0" for no findings, and all "" when none was: no aggregator entry yet, or unreadable
# contexts. Every field is always emitted, since exported variables persist across loop
# iterations. Bad input means no stop. It fails for two reasons: PRIOR_CONTEXTS_FILE can't be read,
# or submit-review's result doesn't fit (below).
#
# What the gate shows (#3853): approving the gate accepts the open blocking findings at the
# reviewed commit, so on a stop the step also records them: review_stop_pr, review_stop_head
# (the full SHA), review_stop_review_id, review_stop_incomplete ("true", "false", or "" when
# the review didn't say), review_stop_findings (an array with the finding_key of every
# blocking finding, all of which the prompt lists) and review_stop_sign_offs (those about a
# removed or flipped test, whose acceptance holds for the rest of the PR, #4312). Without a stop
# they are "" and []. They
# come from the review that produced the latest review-aggregator: that entry itself when the
# review was reused (reuse-review.sh), else the submit-review entry after it. conductor-core's
# workflow::review_acceptance reads this step's row together with the gate's answer. When the
# PR, the commit or a complete review is missing, approving can't accept anything, and the
# prompt says so.
#
# submit-review's result (#4729): a repo can replace that script, and an approval at the gate counts
# by what it printed. So `conductor pipeline review-result` checks the latest review's entry
# against pipeline/review-result.schema.json, and the step fails, naming the script and the field,
# when it doesn't fit. A reused review has no such entry, and an entry with none of the
# schema's fields (a dry run, no PR) posted no review, so neither is checked. A conductor older
# than the command only warns.
#
# The matching helpers (trim, near, names, ...) live in lib-findings.sh, shared with
# triage-coverage.sh (#3737), and so does the record, shared with pushback-disputed.sh (#3865).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"

DEFAULT_MAX_REVIEW_ROUNDS=3

emit() { # MARKER_JSON CONTEXT REASON ROUNDS PROMPT [BLOCKING REPEATED MAX_ROUNDS SHOWN_JSON]
  local shown="${9:-}"
  [ -n "${shown}" ] || shown="${NO_REVIEW_RECORD}"
  # The prompt and the record list findings from the history, so they go in through files, not
  # as arguments (#4413).
  jq -cn --argjson markers "$1" --arg context "$2" --arg reason "$3" --arg rounds "$4" \
    --rawfile prompt <(printf '%s' "$5") \
    --arg blocking "${6:-}" --arg repeated "${7:-}" --arg max_rounds "${8:-}" \
    --slurpfile shown <(printf '%s' "${shown}") \
    '{markers: $markers, context: $context, review_stop_reason: $reason, review_rounds: $rounds,
      review_blocking: $blocking, review_repeated: $repeated, review_max_rounds: $max_rounds,
      review_stop_prompt: $prompt} + $shown[0]' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# check_result CONTEXTS — fail when the result of the submit-review after the latest
# review-aggregator doesn't fit. Contexts that jq can't read are only a warning: the step never
# fails for them (header).
check_result() {
  local file err rc=0
  file=$(mktemp "${TMPDIR:-/tmp}/review-stop.XXXXXX") || return 1
  if ! err=$(jq -c "${FINDINGS_JQ_DEFS}"'
    run_entries as $entries
    | ([ $entries[] | select(.step == "review-aggregator") ] | last) as $latest
    | select($latest != null and ($latest.o | has("review_id") | not))
    | [ $entries[] | select(.step == "submit-review" and .idx > $latest.idx) ] | last // empty | .o
    | select([ has("review_id", "review_url", "event", "reviewed_sha", "incomplete", "stale", "overall_approved") ] | any)
  ' 2>&1 > "${file}" <<< "$1"); then
    echo "Warning: the result of submit-review is not checked: the run's step outputs can't be read (${err})." >&2
    : > "${file}"
  fi
  if [ -s "${file}" ] && ! PC_STDIN_FILE="${file}" pipeline_conductor pipeline review-result; then
    if pipeline_conductor_unavailable; then
      echo "Warning: the result of submit-review is not checked: this conductor has no \`pipeline review-result\` (0.53.0 or later)." >&2
    else
      echo "${PC_ERR:-\`${PC_CMD_TEXT} pipeline review-result\` failed (exit ${PC_RC})}" >&2
      rc=1
    fi
  fi
  rm -f "${file}"
  return "${rc}"
}

MAX="${MAX_REVIEW_ROUNDS:-}"
MAX_NOTE=""
if [[ ! "${MAX}" =~ ^[1-9][0-9]{0,5}$ ]]; then
  if [ -n "${MAX}" ]; then
    MAX_NOTE=" (MAX_REVIEW_ROUNDS \"${MAX}\" is not a positive integer; using ${DEFAULT_MAX_REVIEW_ROUNDS})"
  fi
  MAX="${DEFAULT_MAX_REVIEW_ROUNDS}"
fi

PR="${PR_NUMBER:-}"
[[ "${PR}" =~ ^[0-9]+$ ]] || PR=""

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read fails the step: the history is there but unknown, so the round cap can't be kept.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || {
  echo "review-stop: PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the review rounds aren't known" >&2
  exit 1
}
if [ -z "${PRIOR_CONTEXTS}" ] || ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  emit '[]' "No prior contexts to check for a repeated finding or the round cap; no stop." "" "" ""
  exit 0
fi

check_result "${PRIOR_CONTEXTS}" || exit 1

if ! RESULT=$(jq -c --argjson max "${MAX}" --arg pr "${PR}" "${FINDINGS_JQ_DEFS}"'
  def join_rounds: map(tostring) | join(", ");
  def did: . as $o | {pushback: "pushed back on", clarify: "asked to clarify", address: "addressed"} | .[$o | tostring] // $o;

  run_entries as $entries
  | [ $entries[] | select(.step == "review-aggregator") ] as $aggs
  | if ($aggs | length) == 0 then {rounds: 0, blocking: [], repeats: [], review: {}} else
    ($aggs | length) as $cur
    | ($aggs | last) as $latest
    | def round_of($i): [ $aggs[] | select(.idx < $i) ] | length;
      def blocking_of($a): [ $a.o | open_blocking[] | . + {names: names} ];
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
    | (blocking_of($latest) | to_entries | map(.value + {nth: .key})) as $blocking
    | ($entries | latest_review) as $review
    | [ $blocking[] | . as $f
        | (((.carried_from // "") | tostring) != "") as $carried
        | def matches($e): ($e.file == $f.file)
            and any($e.names[]; . as $n | $f.names | index($n) != null)
            and ($carried or near($e.line; $f.line));
        [ $triaged[] | select(matches(.)) ] as $hits
        | select(($hits | length) > 0)
        | ([ $earlier_findings[] | select(matches(.)) | .round ] + [ $hits[].round ] + [ $cur ] | unique) as $seen
        | $f + {after: ($hits | last), seen: $seen} ] as $repeats
    | {rounds: $cur, blocking: $blocking, repeats: $repeats, review: $review}
    end
  | . as $r
  | review_record($pr; $r.review; $r.blocking) as $shown
  | [ $r.repeats[].nth ] as $repeated_nths
  | [ $r.blocking[] | select(.nth as $n | $repeated_nths | index($n) == null) ] as $others
  # Why an approval cannot accept the findings; "" when it can.
  | ($shown | why_not_accepted) as $why_not
  | ($r.repeats | length > 0) as $repeat
  | ($r.rounds >= $max and ($r.blocking | length) > 0) as $cap
  | (($r.blocking | length) > 0 and all($r.blocking[]; is_sign_off)) as $sign_off
  | ([ (if $sign_off then "sign_off" else empty end), (if $repeat then "repeat" else empty end),
       (if $cap then "cap" else empty end) ] | join("+")) as $reason
  | {rounds: $r.rounds, reason: $reason,
     repeated: ($r.repeats | length), blocking: ($r.blocking | length),
     shown: $shown,
     prompt: (if $reason == "" then "" else
       ([ "### Review stopped at round \($r.rounds): "
          + ([ (if $sign_off then "only findings that need a person'"'"'s sign-off are open" else empty end),
               (if $repeat then "a blocking finding came back after triage" else empty end),
               (if $cap then "the round cap (\($max) review rounds) is reached with blocking findings open" else empty end) ]
             | join("; ")),
          "" ]
        + (if $sign_off then
             [ "**Needs a person'"'"'s sign-off:** this PR removes or flips these tests, and nothing cites the decision "
               + "that the behaviour they pinned goes. Agents may not add a citation, so only you can settle it:", "" ]
             + [ $r.blocking[] | finding_bullet ]
             + [ "",
                 (if $why_not == "" then "**Approve** to accept the removal (the decision is yours). " else "" end)
                 + "To clear them instead, cite the deciding issue or commit in the PR description and re-run "
                 + "review-pr. If a test was deleted or flipped by mistake, give feedback such as "
                 + "\"restore `<test>`\" when you reject.", "" ]
           else [] end)
        + (if $repeat then
             [ "**Repeated findings** (raised again after an earlier round triaged them):", "" ]
             + [ $r.repeats[]
                 | "- **\(.reviewer // "?")** \(where): \(.message // .title // "" | short) — "
                   + "\(.after.outcome | did) in round \(.after.round)"
                   + (if ((.after.reason // "") | oneline) != "" then ": \(.after.reason | short)" else "" end)
                   + "; raised in rounds \(.seen | join_rounds)" ]
             + [ "" ]
           else [] end)
        + (if $sign_off then []
           elif $cap then
             [ "**Open blocking findings** (round \($r.rounds) of \($max)):", "" ]
             + [ $r.blocking[] | finding_bullet ]
             + [ "" ]
           elif ($others | length) > 0 then
             [ "**Other open blocking findings:**", "" ]
             + [ $others[] | finding_bullet ]
             + [ "" ]
           else [] end)
        + [ (if $why_not == "" then ($shown | approve_accepts)
             else
               "**Approve** only stops iterating: the PR will not merge on it, because \($why_not). "
               + "In the queue the item then fails."
             end),
            "",
            "**Reject** to run another round: feedback, if you give it, goes to the developer as guidance.",
            "",
            "**Cancel** the run to stop it; nothing is accepted and no round follows." ]
        | join("\n"))
     end)}
' <<< "${PRIOR_CONTEXTS}" 2>/dev/null); then
  emit '[]' "Could not read the review history; no stop.${MAX_NOTE}" "" "" ""
  exit 0
fi

ROUNDS=$(jq -r '.rounds' <<< "${RESULT}")
REASON=$(jq -r '.reason' <<< "${RESULT}")
PROMPT=$(jq -r '.prompt' <<< "${RESULT}")
SHOWN=$(jq -c '.shown' <<< "${RESULT}")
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
      "${REASON}" "${ROUNDS}" "${PROMPT}" "${BLOCKING}" "${REPEATED}" "${MAX}" "${SHOWN}" ;;
esac

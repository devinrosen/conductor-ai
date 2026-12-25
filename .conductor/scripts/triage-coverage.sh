#!/usr/bin/env bash
# triage-coverage.sh — check that triage-reviews classified every blocking finding of the
# round's review (#3737).
#
# Runs as iterate-pr's `triage-coverage` step, right after `call triage-reviews`. Pure: reads
# only PRIOR_CONTEXTS, no gh or git. On a downstream iOS repo's run 01M9GB2C70TQJC62G2N9GDAVCS the
# review-stop gate's feedback named one of two blocking findings, and triage classified only
# that one: nothing compared triage's output with the review, so the other stayed open.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array
#
# The round is the latest review-aggregator entry; the triage is the latest triage-reviews
# entry after it. A blocking finding of that aggregator (posted_blocking, lib-findings.sh: what
# the posted review carries) is covered when the triage has an
# entry with source "finding" (or no source; change requests never count) that has
#   - the same file (compared exactly after trimming whitespace),
#   - a reviewer that is the finding's reviewer or one of its also_raised_by,
#   - a near line: within 10 lines, or either line is 0 or missing,
# the same lenient match review-stop.sh uses, so a line the agent shifted slightly doesn't
# count as a miss. The helpers live in lib-findings.sh.
#
# No check (no marker) when there is no aggregator, no triage entry after it, the triage
# halted (halt_reason), or the aggregator has no blocking findings.
#
# Emits the triage_incomplete marker when a finding is not covered, plus triage_missing (a
# markdown list, one line per uncovered finding; "" when every finding is covered), which the
# triage brief reads on the retry iterate-pr runs under `if triage-coverage.triage_incomplete`.
# Every field is always emitted, since exported variables persist across loop iterations.
#
# Second miss: when a triage-coverage entry with triage_incomplete sits between this round's
# aggregator and the latest triage (so the latest triage is the retry), and findings are
# still uncovered, the script lists them on stderr and exits 1, failing the run instead of
# leaving a blocking finding unclassified. An earlier round's miss doesn't count. Bad or
# unparsable input means no marker and exit 0, never a failure.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

emit() { # MARKER_JSON CONTEXT MISSING
  jq -cn --argjson markers "$1" --arg context "$2" --arg missing "$3" \
    '{markers: $markers, context: $context, triage_missing: $missing}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read counts as no history: no check, and the helper says why on stderr.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=""
if [ -z "${PRIOR_CONTEXTS}" ] || ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  emit '[]' "No prior contexts to check triage coverage against; no check." ""
  exit 0
fi

if ! RESULT=$(jq -c "${FINDINGS_JQ_DEFS}"'
  [ to_entries[] | .value as $v | select($v | type == "object")
    | {idx: .key, step: ($v.step // ""), markers: (($v.markers // []) | if type == "array" then . else [] end),
       o: ($v | parsed)} ] as $entries
  | ([ $entries[] | select(.step == "review-aggregator") ] | last) as $agg
  | if $agg == null then {skip: "No review-aggregator entry"} else
    ([ $entries[] | select(.step == "triage-reviews" and .idx > $agg.idx) ] | last) as $triage
    | if $triage == null then {skip: "No triage-reviews entry for the latest review"}
      elif ((($triage.o.halt_reason // "") | tostring | trim) != "") then
        {skip: "Triage halted (\($triage.o.halt_reason | tostring | trim))"}
      else
        [ $agg.o | posted_blocking | objects
          | . + {file: ((.file // "") | trim), line: lineno, names: names} ] as $blocking
        | if ($blocking | length) == 0 then {skip: "The latest review has no blocking findings"} else
          [ ($triage.o.triaged // [])[]? | objects
            | select(((.source // "finding") | tostring) == "finding")
            | {file: ((.file // "") | trim), line: lineno, reviewer: ((.reviewer // "") | trim)} ] as $entries_t
          | [ $blocking[] | . as $f
              | select(any($entries_t[]; .reviewer as $r | .file == $f.file
                                         and ($f.names | index($r)) != null
                                         and near(.line; $f.line)) | not) ] as $missing
          | ([ $entries[] | select(.step == "triage-coverage" and .idx > $agg.idx and .idx < $triage.idx
                                  and (.markers | index("triage_incomplete")) != null) ] | length > 0) as $retry
          | {blocking: ($blocking | length), missing: ($missing | length), retry: $retry,
             list: ([ $missing[]
                      | "- **\(.reviewer // "?")** \(where) (\(.severity // "warning")): \(.message // .title // "" | short)" ]
                    | join("\n"))}
          end
      end
    end
' <<< "${PRIOR_CONTEXTS}" 2>/dev/null); then
  emit '[]' "Could not read the review and triage history; no check." ""
  exit 0
fi

SKIP=$(jq -r '.skip // ""' <<< "${RESULT}")
if [ -n "${SKIP}" ]; then
  emit '[]' "${SKIP}; no triage coverage check." ""
  exit 0
fi

BLOCKING=$(jq -r '.blocking' <<< "${RESULT}")
MISSING=$(jq -r '.missing' <<< "${RESULT}")
RETRY=$(jq -r '.retry' <<< "${RESULT}")
LIST=$(jq -r '.list' <<< "${RESULT}")

if [ "${MISSING}" = "0" ]; then
  emit '[]' "Triage classified all ${BLOCKING} blocking findings of the latest review." ""
  exit 0
fi

if [ "${RETRY}" = "true" ]; then
  {
    echo "triage-reviews still left ${MISSING} of ${BLOCKING} blocking findings unclassified after a retry; stopping so they don't stay open unnoticed:"
    printf '%s\n' "${LIST}"
    echo "To continue: resume the run with --from-step triage-reviews (conductor_resume_run from_step = \"triage-reviews\") to triage the round again, or address the findings by hand and start a new iterate-pr run. A plain resume fails again here."
  } >&2
  exit 1
fi

emit '["triage_incomplete"]' \
  "Triage left ${MISSING} of ${BLOCKING} blocking findings unclassified; running triage once more for them." \
  "${LIST}"

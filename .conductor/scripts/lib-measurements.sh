#!/usr/bin/env bash
# lib-measurements.sh — the measurements an acceptance criterion asks for in the PR (#4522): the
# plan's list, the ones the agents took, the ones still missing, and the PR's `## Measurements`
# section. Shared by check-measurements.sh (which compares the lists before the push) and
# pr-body.sh (which writes the section).
# Source this file: source "$(lib_path lib-measurements.sh)"
#
# The plan returns `measurements` (schemas/task-plan.yaml): [{"criterion", "command",
# "commits"?, "note"?}], each criterion that asks for a number, an output or a table in the PR,
# empty when there is none. implement, and take-measurements when one was missing, return
# `measurements` in their change-report (schemas/change-report.yaml): [{"criterion", "command",
# "commit", "result", "load_avg"?}]. The last step with a non-empty list counts, so a later agent
# returns the whole list. A criterion is matched by its text, with case and spacing ignored.
# Shell and jq only, so it works with any conductor.
#
# measurements_planned           the plan's list in the history on stdin (the engine's
#                                {{prior_contexts}}): the last `plan` step's, as JSON. `[]` when
#                                no plan has one (also a stored plan output from before the
#                                field). Exit 1 when the input isn't a JSON array.
# measurements_taken             the list the agents took, from the same history: the last step
#                                other than `plan` with a non-empty `measurements`, whatever its
#                                name. `[]` when none. Exit 1 when the input isn't a JSON array.
# measurements_missing PLANNED TAKEN   the planned criteria with no taken entry, a JSON array of
#                                strings
# measurements_section PLANNED TAKEN   the section: each taken entry, then a "No measurement
#                                for:" line for each planned criterion that has none. Nothing
#                                when both lists are empty.
# measurements_splice BODY SECTION [HEADING]  BODY with SECTION in place of the one it has, or
#                                else before ## Proof of the criteria (or ## Verification and the
#                                sections after it, or a closing `Closes #N`), or at the end. It
#                                has to stay above ## Verification: `conductor pipeline pr-body
#                                --replace-in` replaces a section up to the next `## ` heading.
#                                HEADING (default ## Measurements) names the section; another one,
#                                such as lib-needs-person.sh's ## Needs a person (#4785), goes
#                                before ## Measurements when the body has it.
# The history comes on stdin, not the environment: it may be too large for one environment
# string (#4413). Bash 3.2 compatible.

MEASUREMENTS_HEADING="## Measurements"

_MEAS_JQ_DEFS='
  def one_line: (. // "") | tostring | gsub("[\r\n]+"; " ") | gsub("^\\s+|\\s+$"; "");
  def crit_text: one_line | gsub("\\s+"; " ");
  def crit_norm: crit_text | ascii_downcase | gsub("[.]$"; "");
  def text_block: (. // "") | tostring | gsub("\r"; "") | gsub("^\\s*\n|\\s+$"; "");
  def entries: if type == "array" then .[] | objects else empty end;
  def planned_clean:
    [ entries
      | {criterion: (.criterion | crit_text), command: (.command | one_line),
         commits: [ (.commits | if type == "array" then .[] else empty end) | one_line | select(. != "") ],
         note: (.note | one_line)}
      | select(.criterion != "") ];
  def taken_clean:
    [ entries
      | {criterion: (.criterion | crit_text), command: (.command | one_line),
         commit: (.commit | one_line), result: (.result | text_block), load_avg: (.load_avg | one_line)}
      | select(.criterion != "" and .result != "") ];
  def history:
    if test("^\\s*$") then error("no history") else fromjson end
    | if type == "array" then . else error("not an array") end
    | [ .[] | objects
        | {step: (.step // ""),
           so: (.structured_output | if type == "string" then (fromjson? // null) else . end)}
        | select(.so | type == "object") ];
'

measurements_planned() {
  jq -cRs "${_MEAS_JQ_DEFS}"'
    history | [ .[] | select(.step == "plan") | .so.measurements | planned_clean ]
    | last // []' 2>/dev/null
}

measurements_taken() {
  jq -cRs "${_MEAS_JQ_DEFS}"'
    history | [ .[] | select(.step != "plan") | .so.measurements | taken_clean | select(length > 0) ]
    | last // []' 2>/dev/null
}

measurements_missing() {
  jq -cn --argjson planned "${1:-[]}" --argjson taken "${2:-[]}" "${_MEAS_JQ_DEFS}"'
    ($taken | taken_clean | map(.criterion | crit_norm)) as $have
    | reduce ($planned | planned_clean | .[].criterion
               | select(crit_norm as $k | any($have[]; . == $k) | not)) as $c
        ([]; if any(.[]; crit_norm == ($c | crit_norm)) then . else . + [$c] end)'
}

measurements_section() {
  local missing
  missing=$(measurements_missing "${1:-[]}" "${2:-[]}") || return 1
  jq -rn --argjson taken "${2:-[]}" --argjson missing "${missing}" \
    --arg heading "${MEASUREMENTS_HEADING}" "${_MEAS_JQ_DEFS}"'
    def shown: gsub("<!--"; "&lt;!--");
    def code: "`" + (gsub("`"; "\u0027") | shown) + "`";
    # A heading in a result would end the section, so it becomes a ### one.
    def block: split("\n") | map(if test("^##? ") then "### " + sub("^#+ "; "") else . end)
      | join("\n") | shown;
    ($taken | taken_clean) as $t
    | if ($t | length) == 0 and ($missing | length) == 0 then empty else
        $heading + "\n\n"
        + "The measurements the acceptance criteria ask for, taken after the last code change. The acceptance check reads them as evidence.\n\n"
        + ([ $t[] | "**" + (.criterion | shown) + "**\n\n"
             + "- Command: " + (.command | if . == "" then "not given" else code end) + "\n"
             + "- Commit: " + (.commit | if . == "" then "not given" else code end)
             + (if .load_avg == "" then "" else "\n- 1-minute load average: " + (.load_avg | shown) end)
             + "\n\n" + (.result | block) ] | join("\n\n"))
        + (if ($t | length) > 0 and ($missing | length) > 0 then "\n\n" else "" end)
        + ([ $missing[] | "No measurement for: " + shown + " (the plan asked for it)." ] | join("\n\n"))
      end'
}

measurements_splice() {
  printf '%s\n' "$1" | MEASUREMENTS_SECTION="$2" awk -v heading="${3:-${MEASUREMENTS_HEADING}}" \
    -v measurements="${MEASUREMENTS_HEADING}" '
    function closes(s) { return s ~ /^(Closes|Fixes|Resolves) #[0-9]/ }
    function head_note(s) { return s ~ /^<!-- conductor-summary-head/ }
    { text[NR] = $0; line = $0; sub(/[[:space:]]+$/, "", line); bare[NR] = line }
    END {
      n = NR
      for (i = 1; i <= n; i++) {
        if (bare[i] != heading) continue
        # This section, up to what comes after it.
        for (j = i + 1; j <= n; j++)
          if (bare[j] ~ /^## / || closes(bare[j]) || head_note(bare[j])) break
        for (k = i; k < j; k++) gone[k] = 1
        if (!at) at = i
        i = j - 1
      }
      if (!at) {
        count = split((heading == measurements ? "" : measurements "|") "## Proof of the criteria|## Verification|## Smokes|## Removed or changed tests|## Workflow diagrams|## Risks and open questions", before, "|")
        for (b = 1; b <= count && !at; b++)
          for (i = 1; i <= n && !at; i++) if (bare[i] == before[b]) at = i
      }
      if (!at) {
        # Above a closing `Closes #N` and the note of the commit the summary is for.
        for (at = n + 1; at > 1; at--)
          if (bare[at - 1] != "" && !closes(bare[at - 1]) && !head_note(bare[at - 1])) break
      }
      for (i = 1; i < at; i++) if (!gone[i]) kept[++m] = text[i]
      while (m > 0 && kept[m] ~ /^[[:space:]]*$/) m--
      for (i = 1; i <= m; i++) print kept[i]
      if (m > 0) print ""
      print ENVIRON["MEASUREMENTS_SECTION"]
      started = 0
      for (i = at; i <= n; i++) {
        if (gone[i]) continue
        if (!started && bare[i] == "") continue
        if (!started) print ""
        started = 1
        print text[i]
      }
    }'
}

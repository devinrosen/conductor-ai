#!/usr/bin/env bash
# lib-criteria-proof.sh — the tests a PR lists as the proof of its acceptance criteria (#4365):
# read the list from the agents' output, show it in the PR body and read it back from there.
# Shared by pr-body.sh and update-pr-smokes.sh (which write it) and acceptance-checks.sh and
# check-proof.sh (which read it).
# Source this file: source "$(lib_path lib-criteria-proof.sh)"
#
# The list is a JSON array: [{"criterion", "tests": [{"file", "name"}], "no_test"?}], a
# criterion in the issue's words with the tests that prove it, or why there is none.
# implement and implement-ticket return it as `proof` (schemas/change-report.yaml); a later
# agent that adds, renames or removes a listed test returns the whole list again.
#
# The PR body has it as the `## Proof of the criteria` section: a list for people, then the
# same as JSON in one line, `<!-- conductor:criteria-proof <JSON> -->`, with `>` and `--`
# escaped so it can't end the comment. Shell and jq only, so it works with any conductor.
#
# proof_from_contexts            the list in the history on stdin (the engine's
#                                {{prior_contexts}}, as in `proof_from_contexts <<< "$PRIOR_CONTEXTS"`):
#                                the last step with a non-empty `proof`, whatever its name.
#                                Prints nothing when no step has one; exit 1 when the input
#                                isn't a JSON array. Stdin, not the environment: the history
#                                may be too large for one environment string (#4413).
# proof_section JSON             the section for that list; nothing for an empty one
# proof_from_body BODY           the list in a PR body: only with exactly one such heading and
#                                one valid data comment in its section. Else nothing.
# proof_splice BODY SECTION      BODY with SECTION in place of the one it has, or else before
#                                ## Verification (or the sections after that, or a closing
#                                `Closes #N`), or at the end. It has to stay above
#                                ## Verification: `conductor pipeline pr-body --replace-in`
#                                replaces a section up to the next `## ` heading.
# Bash 3.2 compatible.

PROOF_HEADING="## Proof of the criteria"

# `proof_clean` keeps what fits the list's shape, each text on one line.
_PROOF_JQ_DEFS='
  def one_line: (. // "") | tostring | gsub("[\r\n]+"; " ") | gsub("^\\s+|\\s+$"; "");
  def proof_clean:
    [ (if type == "array" then .[] else empty end) | select(type == "object")
      | (.criterion | one_line | gsub("\\s+"; " ")) as $c
      | select($c != "")
      | (.no_test | one_line) as $none
      | {criterion: $c,
         tests: [ (.tests | if type == "array" then .[] else empty end) | select(type == "object")
                  | {file: (.file | one_line), name: (.name | one_line)}
                  | select(.file != "" or .name != "") ]}
        + (if $none == "" then {} else {no_test: $none} end) ];
'

proof_from_contexts() {
  jq -rRs "${_PROOF_JQ_DEFS}"'
    if test("^\\s*$") then error("no history") else fromjson end
    | if type == "array" then . else error("not an array") end
    | [ .[] | objects | .structured_output
        | (if type == "string" then (fromjson? // null) else . end)
        | objects | .proof | proof_clean | select(length > 0) ]
    | last | if . == null then empty else tojson end' 2>/dev/null
}

proof_section() {
  jq -r --arg heading "${PROOF_HEADING}" "${_PROOF_JQ_DEFS}"'
    def shown: gsub("<!--"; "&lt;!--");
    def code: "`" + (gsub("`"; "\u0027") | shown) + "`";
    proof_clean
    | if length == 0 then empty else
        $heading + "\n\n"
        + "The tests the author of the change lists for each acceptance criterion. The acceptance check compares them with the issue.\n\n"
        + ([ .[] | "- " + (.criterion | shown) + "\n"
             + (if (.tests | length) > 0 then
                  ([.tests[] | "  - " + (.name | code) + " in " + (.file | code)] | join("\n"))
                elif .no_test then "  - no test: " + (.no_test | shown)
                else "  - no test, and no reason given" end) ] | join("\n"))
        + "\n\n<!-- conductor:criteria-proof "
        + (tojson | gsub(">"; "\\u003e") | gsub("--"; "-\\u002d"))
        + " -->"
      end' <<< "${1:-[]}"
}

proof_from_body() {
  local data
  data=$(printf '%s\n' "$1" | tr -d '\r' | awk -v heading="${PROOF_HEADING}" '
    { line = $0; sub(/[[:space:]]+$/, "", line) }
    line == heading { headings++; inside = 1; next }
    inside && (/^## / || /^(Closes|Fixes|Resolves) #[0-9]/) { inside = 0 }
    inside && /^<!-- conductor:criteria-proof .* -->[[:space:]]*$/ {
      comments++
      sub(/^<!-- conductor:criteria-proof /, "", line)
      sub(/ -->$/, "", line)
      data = line
    }
    END { if (headings == 1 && comments == 1) print data }')
  [ -n "${data}" ] || return 0
  jq -r "${_PROOF_JQ_DEFS}"'proof_clean | if length == 0 then empty else tojson end' \
    <<< "${data}" 2>/dev/null || true
}

proof_splice() {
  printf '%s\n' "$1" | PROOF_SECTION="$2" awk -v heading="${PROOF_HEADING}" '
    function closes(s) { return s ~ /^(Closes|Fixes|Resolves) #[0-9]/ }
    function head_note(s) { return s ~ /^<!-- conductor-summary-head/ }
    { text[NR] = $0; line = $0; sub(/[[:space:]]+$/, "", line); bare[NR] = line }
    END {
      n = NR
      for (i = 1; i <= n; i++) {
        if (bare[i] != heading) continue
        # This section, up to its data comment, else up to what comes after it.
        end = 0
        for (j = i + 1; j <= n; j++) {
          if (bare[j] ~ /^## / || closes(bare[j]) || head_note(bare[j])) break
          if (bare[j] ~ /^<!-- conductor:criteria-proof .*-->$/) { end = j; break }
        }
        if (!end) end = j - 1
        for (k = i; k <= end; k++) gone[k] = 1
        if (!at) at = i
        i = end
      }
      if (!at) {
        count = split("## Verification|## Smokes|## Removed or changed tests|## Workflow diagrams|## Risks and open questions", before, "|")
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
      print ENVIRON["PROOF_SECTION"]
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

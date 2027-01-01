#!/usr/bin/env bash
# lib-needs-person.sh — what an agent says needs a person (#4785): the entries of the change
# reports, the PR's `## Needs a person` section, the merge gate's text about them and the record
# of an approval. Shared by pr-body.sh and update-pr-smokes.sh (the section), needs-person.sh (the
# entries nobody approved yet), merge-gate.sh (the prompt) and record-gate-answer.sh (the approval).
# Source this file: source "$(lib_path lib-needs-person.sh)"
#
# An agent that changes code may return `needs_person` in its change report
# (schemas/change-report.yaml): [{"what", "command"?}], something outside its worktree that it
# changed and couldn't undo, or that only the owner can do. Every step's list counts, not only the
# last one. An entry is cleaned up: `what` and `command` on one line, trimmed; one without a `what`
# is dropped. Two entries are the same when their `what` is (needs_person_key: ASCII case, spacing
# and trailing full stops ignored); the first one is kept, with its `command`. Conductor never runs
# a `command`: it is only shown, as inline code. Shell and jq only, so it works with any conductor.
#
# needs_person_from_contexts     the entries of the history on stdin (the engine's
#                                {{prior_contexts}}), as a JSON array, `[]` when none. Exit 1 when
#                                the input isn't a JSON array.
# needs_person_from_body         the entries the text on stdin (a PR body, or the section) records
#                                in its `<!-- conductor:needs-person <base64> -->` marker, `[]`
#                                without one. Exit 1 when the marker can't be read.
# needs_person_merge OLD NEW     OLD with each entry of NEW it doesn't have added, in order
# needs_person_section ENTRIES   the section: each entry on one line, its command as inline code
#                                on the next, then the marker. Nothing when ENTRIES is empty. A
#                                line break in the text becomes a space, `<` and `<!--` are
#                                defused and a leading Markdown sign is escaped, so no text starts
#                                a heading, a fence, an HTML block or a section of its own.
# needs_person_approved_marker ENTRIES  the hidden line an approval comment carries:
#                                `<!-- conductor:needs-person-approved <base64 of the keys> -->`
# NEEDS_PERSON_JQ_DEFS           a jq prelude: np_key, np_clean, np_unique, np_prompt (the merge
#                                gate's lines about the entries, [] without any) and
#                                np_approved_keys (the keys a comment body's approval marker holds)
# The section goes in with measurements_splice BODY SECTION "## Needs a person"
# (lib-measurements.sh): before ## Measurements, else where that one would go. Bash 3.2 compatible.

NEEDS_PERSON_HEADING="## Needs a person"

NEEDS_PERSON_JQ_DEFS='
  def np_line: (. // "") | tostring | gsub("\\s+"; " ") | gsub("^ | $"; "");
  def np_cut($n): if length > $n then .[0:$n] + "…" else . end;
  def np_key: np_line | ascii_downcase | gsub("[ .]+$"; "");
  def np_clean:
    [ (if type == "array" then .[] else empty end) | objects
      | {what: (.what | np_line | np_cut(2000)), command: (.command | np_line | np_cut(1000))}
      | select(.what != "")
      | if .command == "" then {what} else . end ];
  def np_unique:
    reduce .[] as $e ([]; if any(.[]; (.what | np_key) == ($e.what | np_key)) then . else . + [$e] end);
  def np_defused: gsub("<!--"; "&lt;!--") | gsub("-->"; "--&gt;");
  def np_code: "`" + (gsub("`"; "\u0027") | np_defused) + "`";
  def np_lines(what):
    [ .[] | "- " + (.what | what), (.command // empty | "  " + np_code) ];
  def np_prompt:
    np_clean | if length == 0 then [] else
      [ "**An agent says these need a person:**" ]
      + np_lines(np_defused)
      + [ "", "Approve when they are dealt with, or can wait.", "" ]
    end;
  def np_approved_keys:
    [ (. // "") | tostring | scan("<!-- conductor:needs-person-approved ([A-Za-z0-9+/=]+) -->")[0]
      | try (@base64d | fromjson) catch [] | if type == "array" then .[] | strings else empty end ];
'

needs_person_from_contexts() {
  jq -cRs "${NEEDS_PERSON_JQ_DEFS}"'
    if test("^\\s*$") then error("no history") else fromjson end
    | if type == "array" then . else error("not an array") end
    | [ .[] | objects | .structured_output | if type == "string" then (fromjson? // null) else . end
        | objects | .needs_person | np_clean[] ]
    | np_unique' 2>/dev/null
}

needs_person_from_body() {
  jq -cRs "${NEEDS_PERSON_JQ_DEFS}"'
    [ scan("<!-- conductor:needs-person ([A-Za-z0-9+/=]*) -->")[0] ] | first
    | if . == null then [] else @base64d | fromjson | if type == "array" then np_clean | np_unique else error("not a list") end end' 2>/dev/null
}

needs_person_merge() {
  jq -cn --argjson old "${1:-[]}" --argjson new "${2:-[]}" "${NEEDS_PERSON_JQ_DEFS}"'
    ($old | np_clean) + ($new | np_clean) | np_unique'
}

needs_person_section() {
  jq -rn --argjson e "${1:-[]}" --arg heading "${NEEDS_PERSON_HEADING}" "${NEEDS_PERSON_JQ_DEFS}"'
    ($e | np_clean | np_unique) as $entries
    | if ($entries | length) == 0 then empty else
        ([ $heading, "" ]
         + ($entries | np_lines(gsub("<"; "&lt;") | np_defused
             | if test("^([#>+*=~`|_-]|[0-9]+[.)])") then "\\" + . else . end))
         + [ "<!-- conductor:needs-person \($entries | tojson | @base64) -->" ])
        | join("\n")
      end'
}

needs_person_approved_marker() {
  jq -rn --argjson e "${1:-[]}" "${NEEDS_PERSON_JQ_DEFS}"'
    "<!-- conductor:needs-person-approved \([ $e | np_clean[] | .what | np_key ] | tojson | @base64) -->"'
}

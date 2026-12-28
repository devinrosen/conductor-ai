#!/usr/bin/env bash
# lib-criteria.sh — jq helpers for the criteria in verify-acceptance's report, shared by
# post-verification.sh (the report), merge-gate.sh (the gate before the merge),
# record-prepared.sh and wait-criterion-checks.sh, so they can't disagree on which criteria need
# a person (#3778) or on which entry of prior_contexts holds the report (#4521).
# Source this file: source "$(lib_path lib-criteria.sh)"
#
# CRITERIA_JQ_DEFS is a jq prelude: prepend it to a jq program, as in
#   jq -r "${CRITERIA_JQ_DEFS}"' ...program... '
# It defines:
#   crit_status     a criterion's status, normalised (case and surrounding space ignored):
#                   pass, fail, deferred, after_merge or needs_person. Anything else counts as
#                   needs_person, so an unknown status asks instead of merging. That includes
#                   not_verifiable, which a repo's older brief still writes and which can't say
#                   whether a person could have checked it, and needs_check (#4521), which
#                   wait-criterion-checks.sh turns into pass, fail or needs_person: one still in
#                   a report (a workflow copy without the wait step) asks a person.
#   crit_label      that status as the report shows it
#   crit_key        a criterion's text as two reports are compared: ASCII case, spacing,
#                   backticks, asterisks and trailing full stops ignored, underscores kept
#   crit_line($max) a value on one line: whitespace runs collapsed, cut to $max characters,
#                   HTML comments defused
#   crit_entry_object  a prior_contexts entry's output as an object: its structured_output (an
#                   object, or a JSON string of one), else its context parsed as JSON; empty
#                   when neither is one
#   crit_report_entry  whether a prior_contexts entry holds a verification report (#4521): a
#                   verify-acceptance entry, or a criterion checks wait (wait-for-criterion-checks,
#                   wait-for-fixed-criterion-checks) whose output has a criteria array. The wait
#                   rewrites the report after the agent, so a reader takes the last such entry:
#                   [ .[] | select(crit_report_entry) ] | last. A wait that wrote no report (a
#                   dry run) isn't one.
# Bash 3.2 compatible.

# shellcheck disable=SC2034  # used by the scripts that source this file
CRITERIA_JQ_DEFS='
  def crit_status:
    (.status // "") | tostring | ascii_downcase | gsub("^\\s+|\\s+$"; "")
    | if IN("pass", "fail", "deferred", "after_merge") then . else "needs_person" end;
  def crit_label:
    crit_status
    | if . == "needs_person" then "needs a person"
      elif . == "after_merge" then "after the merge"
      else . end;
  def crit_key:
    (. // "") | tostring | ascii_downcase | gsub("[`*]"; "") | gsub("\\s+"; " ")
    | gsub("^ +|[ .]+$"; "");
  def crit_line($max):
    (. // "") | tostring | gsub("\\s+"; " ") | gsub("^ | $"; "")
    | (if length > $max then .[0:$max] + "…" else . end)
    | gsub("<!--"; "&lt;!--");
  def crit_entry_object:
    [ .structured_output, .context ]
    | map(if type == "string" then (try fromjson catch null) else . end | objects)
    | first // empty;
  def crit_report_entry:
    type == "object"
    and (.step == "verify-acceptance"
      or ((.step == "wait-for-criterion-checks" or .step == "wait-for-fixed-criterion-checks")
        and ([ crit_entry_object | (.criteria | type) == "array" ] | any)));
'

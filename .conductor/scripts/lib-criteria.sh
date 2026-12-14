#!/usr/bin/env bash
# lib-criteria.sh — jq helpers for the criteria in verify-acceptance's report, shared by
# post-verification.sh (the report) and merge-gate.sh (the gate before the merge), so the two
# can't disagree on which criteria need a person (#3778).
# Source this file: source "$(lib_path lib-criteria.sh)"
#
# CRITERIA_JQ_DEFS is a jq prelude: prepend it to a jq program, as in
#   jq -r "${CRITERIA_JQ_DEFS}"' ...program... '
# It defines:
#   crit_status     a criterion's status, normalised (case and surrounding space ignored):
#                   pass, fail, deferred, after_merge or needs_person. Anything else counts as
#                   needs_person, so an unknown status asks instead of merging. That includes
#                   not_verifiable, which a repo's older brief still writes and which can't say
#                   whether a person could have checked it.
#   crit_label      that status as the report shows it
#   crit_key        a criterion's text as two reports are compared: ASCII case, spacing,
#                   backticks, asterisks and trailing full stops ignored, underscores kept
#   crit_line($max) a value on one line: whitespace runs collapsed, cut to $max characters,
#                   HTML comments defused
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
'

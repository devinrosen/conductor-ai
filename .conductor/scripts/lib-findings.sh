#!/usr/bin/env bash
# lib-findings.sh — jq helpers shared by the scripts that match a review's blocking findings
# against triage-reviews entries: review-stop.sh (#3721) and triage-coverage.sh (#3737), or
# against the findings a person accepted: check-pr-ready.sh (#3853). submit-review.sh takes
# from it which answered findings still block, and needs-triage.sh and disputed-reviewers.sh
# read the same set.
#
# FINDINGS_JQ_DEFS is a jq prelude: prepend it to a jq program, as in
#   jq -c "${FINDINGS_JQ_DEFS}"' ...program... '
# It defines:
#   json_obj    a JSON string parsed into an object, or empty
#   parsed      an entry's structured_output (or else context) as an object, {} when neither parses
#   trim        a value as a string without leading and trailing whitespace
#   lineno      .line as a number, 0 when missing or not a number
#   abs         the absolute value
#   near($a;$b) the lines are within 10 of each other, or either is 0 (unknown)
#   names       a finding's reviewer plus its also_raised_by, trimmed, without empty names
#   oneline     a value with its whitespace runs collapsed to one space, trimmed
#   short       oneline, cut to 200 characters
#   where       "`file:line`" (or "`file`" when .line is 0) for a markdown list
#   finding_key a finding as {reviewer, file, line, severity, message}, normalized: what the
#               review stop records as shown, and what check-pr-ready.sh compares (#3853)
#   reblocks    an answered finding that still blocks: a Security finding no person answered
#               (#3624)
#   posted_blocking  each blocking finding of an aggregate as the posted review carries it: its
#               blocking_findings plus the answered ones that reblock
# Bash 3.2 compatible.

# shellcheck disable=SC2034  # used by the scripts that source this file
FINDINGS_JQ_DEFS='
  def json_obj: strings | try fromjson catch empty | objects;
  def parsed:
    ((.structured_output // empty) | json_obj)
    // ((.context // empty) | json_obj)
    // {};
  def trim: tostring | gsub("^\\s+|\\s+$"; "");
  def lineno: (.line // 0) | tonumber? // 0;
  def abs: if . < 0 then -. else . end;
  def near($a; $b): $a == 0 or $b == 0 or (($a - $b) | abs) <= 10;
  def names: [ (.reviewer // empty), ((.also_raised_by // [])[]?) ] | map(strings | trim) | map(select(. != ""));
  def oneline: tostring | gsub("\\s+"; " ") | trim;
  def short: oneline | if length > 200 then .[0:200] + "…" else . end;
  def where: "`" + (.file | tostring) + (if .line > 0 then ":" + (.line | tostring) else "" end) + "`";
  def finding_key: {reviewer: ((.reviewer // "") | trim), file: ((.file // "") | trim),
                    line: (lineno | floor), severity: ((.severity // "warning") | trim),
                    message: ((.message // .title // "") | trim)};
  def reblocks: .reviewer == "Security" and (.answered_by_person != true);
  def posted_blocking:
    ((.blocking_findings // [])[]?),
    ((.answered_findings // [])[]? | objects | select(reblocks) | del(.answered_by, .reply, .answered_by_person));
'

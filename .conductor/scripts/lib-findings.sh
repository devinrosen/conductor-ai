#!/usr/bin/env bash
# lib-findings.sh — jq helpers shared by the scripts that match a review's blocking findings
# against triage-reviews entries: review-stop.sh (#3721) and triage-coverage.sh (#3737), or
# against the findings a person accepted: check-pr-ready.sh (#3853). review-stop.sh and
# pushback-disputed.sh (#3865) build what their gates show and record from it. submit-review.sh takes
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
#   is_sign_off a finding only a person can clear (#3986: an uncited removed or flipped test,
#               `sign_off: true`); submit-review.sh posts a COMMENT and review-stop.sh stops
#   posted_blocking  each blocking finding of an aggregate as the posted review carries it: its
#               blocking_findings plus the answered ones that reblock
#   open_blocking    an aggregate's posted_blocking as an array, with .file trimmed and .line a number
#   finding_bullet   one of open_blocking as a markdown list item
#   run_entries      the engine's prior_contexts as [{idx, step, o}], o being the entry parsed
#   latest_review    run_entries -> the review behind the latest review-aggregator: that entry's
#               own output when the review was reused (it has review_id), else the last
#               submit-review after it; {} when there is none
#   review_record($pr; $review; $blocking)  what a gate that can accept findings records (#3853):
#               review_stop_pr, review_stop_head (the full SHA or ""), review_stop_review_id,
#               review_stop_incomplete ("true", "false", or "" when the review didn't say) and
#               review_stop_findings (the finding_key of each of $blocking) and
#               review_stop_sign_offs (those of them that are is_sign_off, #4312: approving the
#               gate accepts their tests for the rest of the PR). conductor-core's
#               workflow::review_acceptance reads these fields from the step's row.
#   why_not_accepted review_record -> why approving the gate can't accept the findings, "" when it can
#   approve_accepts  review_record -> the prompt's text for an approval that accepts the findings
# NO_REVIEW_RECORD is the review_record of a step that has nothing to record.
# Bash 3.2 compatible.

# shellcheck disable=SC2034  # used by the scripts that source this file
NO_REVIEW_RECORD='{"review_stop_pr": "", "review_stop_head": "", "review_stop_review_id": "", "review_stop_incomplete": "", "review_stop_findings": [], "review_stop_sign_offs": []}'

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
  def is_sign_off: (.sign_off // false) == true;
  def posted_blocking:
    ((.blocking_findings // [])[]?),
    ((.answered_findings // [])[]? | objects | select(reblocks) | del(.answered_by, .reply, .answered_by_person));
  def open_blocking: [ posted_blocking | objects | . + {file: ((.file // "") | trim), line: lineno} ];
  def finding_bullet:
    "- **\(.reviewer // "?")** \(where) (\(.severity // "warning")): \(.message // .title // "" | short)";
  def run_entries:
    [ to_entries[] | .value as $v | select($v | type == "object") | {idx: .key, step: ($v.step // ""), o: ($v | parsed)} ];
  def latest_review:
    . as $entries
    | ([ $entries[] | select(.step == "review-aggregator") ] | last) as $latest
    | if $latest == null then {}
      elif ($latest.o | has("review_id")) then $latest.o
      else ([ $entries[] | select(.step == "submit-review" and .idx > $latest.idx) ] | last // {} | .o // {}) end;
  def review_record($pr; $review; $blocking):
    {review_stop_pr: $pr,
     review_stop_head: (($review.reviewed_sha // "") | tostring | ascii_downcase
                        | if test("^[0-9a-f]{40}$") then . else "" end),
     review_stop_review_id: (($review.review_id // "") | tostring),
     review_stop_incomplete: (if ($review.incomplete | type) == "boolean" then ($review.incomplete | tostring) else "" end),
     review_stop_findings: [ $blocking[] | finding_key ],
     review_stop_sign_offs: [ $blocking[] | select(is_sign_off) | finding_key ]};
  def why_not_accepted:
    if .review_stop_incomplete == "true" then "the review is incomplete (a reviewer that should have run did not)"
    elif .review_stop_incomplete == "" then "the run does not say whether the review was complete"
    elif .review_stop_head == "" then "the reviewed commit is not known"
    elif .review_stop_pr == "" then "the PR number is not known"
    elif (.review_stop_findings | length) == 0 then "the run has no list of the blocking findings"
    else "" end;
  def approve_accepts:
    "**Approve** to accept these findings at commit `\(.review_stop_head[0:7])` and stop iterating. Your answer and note are "
    + "posted on the PR, not sent to the developer. In the queue the PR then goes on to `verify-and-merge`, which "
    + "still checks CI and the acceptance criteria; outside the queue, run `verify-and-merge` yourself. "
    + "New commits need a review as usual. It does not block again on a finding you accept here while the finding\u0027s file, "
    + "and every file it names, stay the same; a finding without a file is accepted at this commit only. "
    + "A change to the review pipeline still needs its sign-off."
    + (if (.review_stop_sign_offs | length) == 0 then ""
       else " A removed or flipped test you accept here is not asked about again on this PR while it stays removed or flipped." end);
'

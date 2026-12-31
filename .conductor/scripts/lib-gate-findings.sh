#!/usr/bin/env bash
# lib-gate-findings.sh — what merge-gate.sh's prompt says about the review findings it asks about:
# removed and flipped tests (#4301), and findings a person accepted before a file they are about
# changed (#4520). Source it after lib-criteria.sh and lib-findings.sh; it defines a variable and
# runs nothing.
#
# GATE_FINDINGS_JQ_DEFS is a jq prelude, to go after CRITERIA_JQ_DEFS and FINDINGS_JQ_DEFS. Its input
# is the list of findings, as check-pr-ready.sh's sign_off_findings has them. A finding accepted
# before has `kind: "accepted_finding"`; one about a test has no kind.
#   is_accepted_before   is it one of the first sort?
#   askable              can the finding be shown? An unknown kind can't
#   asked_key            the finding as asked_findings has it: its finding_key, and its kind
#   answer_head($url; $sha)  the lines that name the PR and the head the answer is for
#   test_changes_text($n; $head)      the lines about the tests, [] without any
#   accepted_before_text($n; $head)   the lines about the others, [] without any. $head is
#                        answer_head's lines, or [] when the prompt has them already
#
# The text of a finding goes on one line after a fixed lead-in, and file names in inline code
# without backticks. A diff is indented, not fenced: PR text could close a fence.
# Bash 3.2 compatible.

# shellcheck disable=SC2034  # used by the scripts that source this file
GATE_FINDINGS_JQ_DEFS='
  def is_accepted_before: .kind == "accepted_finding";
  def askable:
    type == "object" and (.line | type) == "number"
    and all((.reviewer, .file, .severity, .message); type == "string") and .file != ""
    and (if .kind == null then ((.earlier | type) == "null" or (.earlier | type) == "object")
         else is_accepted_before
           and (.earlier | type == "object" and all((.commit, .accepted_by, .diff); type == "string")
             and (.changed_files | type == "array" and length > 0 and all(.[]; type == "string"))) end);
  def asked_key: finding_key + (if is_accepted_before then {kind} else {} end);
  def in_code($max): "`" + (crit_line($max) | gsub("`"; "")) + "`";
  def finding_place: "`" + (.file | crit_line(300) | gsub("`"; "")) + (if .line > 0 then ":\(.line)" else "" end) + "`";
  def finding_text:
    (.message | oneline | length > 1000) as $cut
    | (.message | crit_line(1000) | if . == "" then "no text was given; see the review on the PR" else . end)
      + (if $cut then " (the full text is in the review on the PR)" else "" end);
  def answer_head($url; $sha):
    (if $url == "" then [] else [ $url, "" ] end) + [ "This answer is for head `\($sha[0:7])`.", "" ];
  def test_changes_text($n; $head):
    [ .[] | select(is_accepted_before | not) ] as $all
    | ($all | length) as $tests
    | if $tests == 0 then [] else
        [ "**PR #\($n) removes or flips \(if $tests == 1 then "a test" else "tests" end), and nothing cites the decision for it.** The review leaves that to a person:", "" ]
        + $head
        + [ $all[]
            | "- \(finding_place): \(finding_text)",
              (.earlier | objects
               | "  A finding for the same test was accepted by \(.accepted_by | crit_line(100)) at `\(.commit | tostring | .[0:7])`; "
                 + (if .file_changed == "false" then "the test file hasn\u0027t changed since."
                    elif .file_changed == "true" then "the test file has changed since."
                    else "conductor couldn\u0027t tell whether the test file changed since." end)) ]
        + [ "",
            "**Approve** accepts \(if $tests == 1 then "this change" else "these changes" end) to the tests at this head, which is recorded on the PR. "
              + "A test you accept here is not asked about again on this PR while it stays removed or flipped. "
              + "**Reject** with a note, such as \"restore the test\", to have it changed.",
            "" ]
      end;
  def accepted_before_text($n; $head):
    [ .[] | select(is_accepted_before) ] as $all
    | ($all | length) as $count
    | if $count == 0 then [] else
        [ "**The review of PR #\($n) still has \(if $count == 1 then "a finding" else "\($count) findings" end) that a person accepted before, and the code changed since.**", "" ]
        + $head
        + [ $all[]
            | "**Finding:** \(finding_place) (\(.reviewer | crit_line(100)), \(.severity | crit_line(20))): \(finding_text)  ",
              (.earlier
               | (.changed_files | length) as $files
               | "**Accepted** by \(.accepted_by | crit_line(100)) at `\(.commit[0:7])`. Changed since: "
                 + ([ .changed_files[:10][] | in_code(200) ] | join(", "))
                 + (if $files > 10 then " and \($files - 10) more" else "" end) + ".",
                 "",
                 (if .diff == "" then empty
                  else (.diff | gsub("\r"; "") | gsub("<!--"; "&lt;!--") | split("\n")[] | "    " + .), "" end)) ]
        + [ "**Approve** accepts \(if $count == 1 then "it" else "them" end) again at this head, which is recorded on the PR. "
              + "An accepted finding is not asked about again on this PR while its file, and every file it names, stay the same. "
              + "**Reject** with a note, such as \"fix it\", to have it fixed.",
            "" ]
      end;
'

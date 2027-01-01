#!/usr/bin/env bash
# merge-gate.sh — decides whether verify-and-merge asks a person before the merge, and writes
# the gate's prompt (#3778).
#
# The run asks when the PR's review was withheld because the PR changes the review pipeline
# (#3846), when a criterion of the verification report needs a person, when the fixing agent
# couldn't show whether a failed criterion holds (#4171), when the review of the head is blocked
# only by findings a person can decide on (removed or flipped tests, #4301, and findings accepted
# before a file they are about changed, #4520), when an agent says something needs a person and
# nobody approved it yet (#4785), or when the run was started with confirm=true: one gate covers them all (the workflow language has no `or`, so a script
# combines them). It runs after post-verification, which refuses an incomplete report and a
# failed one that gets no fix. Pure: no gh or git.
#
# A failed report gets here only on the path where the fix agent declined `unclear` (#4171):
# acceptance-fix.sh's check-acceptance-fix emitted accept_unverified and the rest of the fix was
# skipped. It is accepted only when the last check-acceptance-fix entry comes after the last
# report entry (verify-acceptance or its criterion checks wait), has the accept_unverified marker and a readable unverified_criterion,
# the report has exactly one criterion `fail` and it is that criterion (crit_key), every check
# in the report is `pass` and it is no suite report. Then the gate always asks, and the prompt
# shows the criterion, the verifier's evidence and the agent's reason, with any criteria that
# need a person. Any other failed report fails as an unreadable one does.
#
# Those findings are the last check-pr-ready.sh result's in PRIOR_CONTEXTS: the last entry
# with sign_off_findings, for HEAD_SHA. They aren't an env var, because a run with an older
# workflow definition would then pass none and merge without asking. No such entry means none.
#
# What an agent says needs a person (#4785) is the last needs-person.sh entry's needs_person in
# PRIOR_CONTEXTS: the entries of the PR's `## Needs a person` that no trusted approval covers. They
# make the gate ask, and the prompt lists each, with its command as inline code (shown, never run),
# after the criteria (lib-needs-person.sh's np_prompt). No such entry (an older workflow
# definition) means none; one whose list can't be read fails.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array. The report is the latest
#                   verify-acceptance entry, or the criterion checks wait after it when that
#                   rewrote the report (lib-criteria.sh's crit_report_entry, #4521);
#                   prior_output may be refresh-summary's by now. The
#                   sign-off findings are in it too (above).
#   CONFIRM         the workflow's confirm input, true or false
#   PR_NUMBER       from check-pr-ready
#   REVIEW_WITHHELD, WITHHELD_FILES, PR_URL, HEAD_SHA
#                   from check-pr-ready too: whether the review was withheld, the changed
#                   review-pipeline files (a JSON array), the PR's link and the head. An unset
#                   REVIEW_WITHHELD is false: the run's workflow definition is older than it.
#   EARLIER_SIGNED_OFF_SHA, EARLIER_SIGNED_OFF_RUN, BASE_BRANCH
#                   check-pr-ready's earlier_signed_off_sha and earlier_signed_off_run (#4649): an
#                   earlier prepare-merge run's sign-off of the withheld review that still covers
#                   the head, and the base branch. With both valid the prompt leaves the withheld
#                   review out and asked_sign_off is "false": the gate opens only when something else
#                   needs a person, and otherwise the context says when it was signed off. Unset,
#                   empty, a SHA that isn't 40 hex characters or a run ID that
#                   isn't one counts as none, and the gate asks as before.
#   DEVICE_ON_BASE_NOTE  device-on-base.sh's device_on_base_note (#4492): when the device suites
#                   were left to the base branch, a prompt that asks gets a line with it, naming
#                   the commit they last passed on for the PR and how often the base runs them.
#                   It doesn't change whether the gate asks. Empty adds nothing.
#
# Emits merge_gate_prompt (Markdown, "" when not asking), asked_person ("true" or "false", for
# sync-base.sh), shown_criteria (the criteria the prompt lists, as a JSON array in a string, for
# the second check after a conflicting base merge), asked_sign_off ("true" when the prompt asks
# about a withheld review, for record-gate-answer.sh), accepted_unverified (the criterion the
# fix agent couldn't show, as a JSON array in a string, "[]" without one: for
# record-gate-answer.sh's approval comment and the second check), asked_findings (the
# findings the prompt lists, as a JSON array in a string, "[]" without any; one accepted before
# has `kind: "accepted_finding"`), and the ask_person
# marker when asking, and asked_needs_person (the entries an agent says need a person the prompt
# lists, as a JSON array in a string, "[]" without any: for record-gate-answer.sh's approval
# comment, and for conductor, which lets only a person answer such a gate). With findings it also records what `conductor pipeline
# review-acceptance` reads when the gate was approved, as iterate-pr's review stop does:
# review_stop_pr, review_stop_head, review_stop_review_id, review_stop_incomplete,
# review_stop_findings and review_stop_sign_offs (lib-findings.sh); their empty values otherwise.
# The first of these two lists has every finding asked about, the second only the tests. When the prompt
# asks about a withheld review it also records sign_off_pr and sign_off_head, the PR and the head it
# asks a sign-off for, which a later prepare-merge run reads (#4649); empty strings otherwise. From
# review_stop_sign_offs an approval accepts the tests for the rest of the PR (#4381,
# record-gate-answer.sh).
# Fails closed: an unreadable report, findings or file list, or a CONFIRM or REVIEW_WITHHELD that isn't
# true or false, fails the run, which never goes on without a gate it may have needed.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-criteria.sh
source "$(lib_path lib-criteria.sh)"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-gate-findings.sh
source "$(lib_path lib-gate-findings.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# shellcheck source=lib-needs-person.sh
source "$(lib_path lib-needs-person.sh)"

# An error, not a refusal: no FLOW_STOP marker, so the run shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
case "${CONFIRM:-}" in
  true|false) ;;
  *) fail "CONFIRM must be true or false, got \"${CONFIRM:-}\"; nothing was merged" ;;
esac
REVIEW_WITHHELD="${REVIEW_WITHHELD-false}"
case "${REVIEW_WITHHELD}" in
  true|false) ;;
  *) fail "REVIEW_WITHHELD must be true or false, got \"${REVIEW_WITHHELD}\"; nothing was merged" ;;
esac
FILES="[]"
URL=""
if [ "${REVIEW_WITHHELD}" = "true" ]; then
  [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA to ask a sign-off for; nothing was merged"
  FILES=$(jq -ce 'select(type == "array" and all(.[]; type == "string"))' <<< "${WITHHELD_FILES:-}" 2>/dev/null) \
    || fail "could not read which review-pipeline files the PR changes; nothing was merged"
fi
[[ "${PR_URL:-}" =~ ^https://[^[:space:]]+$ ]] && URL="${PR_URL}"
# An earlier run's sign-off that covers the head (header): the withheld review isn't asked about.
EARLIER=""
if [ "${REVIEW_WITHHELD}" = "true" ] && [[ "${EARLIER_SIGNED_OFF_SHA:-}" =~ ^[0-9a-f]{40}$ ]] \
  && [[ "${EARLIER_SIGNED_OFF_RUN:-}" =~ ^[0-9A-Za-z_-]+$ ]]; then
  BASE="${BASE_BRANCH:-}"
  case "${BASE}" in "") BASE="the base branch" ;; esac
  EARLIER="the changes to the review pipeline were signed off at ${EARLIER_SIGNED_OFF_SHA:0:7} in run ${EARLIER_SIGNED_OFF_RUN}"
  [ "${EARLIER_SIGNED_OFF_SHA}" = "${HEAD_SHA}" ] || EARLIER="${EARLIER}, and only merges of ${BASE} came after"
  REVIEW_WITHHELD=false
fi

HEAD_SHA="${HEAD_SHA:-}"
DEVICE_NOTE="${DEVICE_ON_BASE_NOTE:-}"
# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read; nothing was merged"
# SIGN_OFF: {findings, review_id, head} of the last check of the PR (header).
SIGN_OFF=$(jq -ce "${CRITERIA_JQ_DEFS}${FINDINGS_JQ_DEFS}${GATE_FINDINGS_JQ_DEFS}"'
  [ .[] | objects | [ .structured_output, .context ]
    | map(strings | try fromjson catch empty | objects) | first // empty
    | select(has("sign_off_findings")) ] | last
  | if . == null then {findings: [], review_id: "", head: ""}
    else {findings: (.sign_off_findings | if type == "string" then fromjson else . end),
          review_id: (.sign_off_review_id // "" | tostring), head: (.head_sha // "" | tostring)} end
  | select((.findings | type) == "array")
  | select(all(.findings[]; askable))
' <<< "${PRIOR_CONTEXTS:-}" 2>/dev/null) \
  || fail "could not read the sign-off findings of the last check of the PR; nothing was merged"
SIGN_OFF_HEAD=$(jq -r '.head' <<< "${SIGN_OFF}")
if [ "$(jq '.findings | length' <<< "${SIGN_OFF}")" -gt 0 ] || [ -n "${SIGN_OFF_HEAD}" ]; then
  { [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] && [ "${SIGN_OFF_HEAD}" = "${HEAD_SHA}" ]; } \
    || fail "the last check of the PR was for head ${SIGN_OFF_HEAD:0:7}, not ${HEAD_SHA:0:7}, so what to ask about its findings isn't known; nothing was merged"
fi

# NEEDS: the entries no person approved yet (header).
NEEDS=$(jq -ce "${NEEDS_PERSON_JQ_DEFS}"'
  [ .[] | objects | select(.step == "needs-person") ] | last
  | if . == null then [] else
      [ .structured_output, .context ] | map(strings | try fromjson catch empty | objects) | first // {}
      | .needs_person | if type == "string" then fromjson else . end
      | if type == "array" then np_clean | np_unique else error("no list") end
    end
' <<< "${PRIOR_CONTEXTS:-}" 2>/dev/null) \
  || fail "could not read what an agent says needs a person on the PR; nothing was merged"

UNREADABLE="could not read a verified report from verify-acceptance to decide whether a person must check something; nothing was merged"
REPORT=$(jq -ce "${CRITERIA_JQ_DEFS}"'
  [ .[] | select(crit_report_entry) ] | last
  | [ .structured_output, .context ]
  | map(strings | try fromjson catch empty | objects) | first
  | select((.verified | type) == "boolean" and (.criteria | type) == "array" and all(.criteria[]; type == "object"))
' <<< "${PRIOR_CONTEXTS:-}" 2>/dev/null) || fail "${UNREADABLE}"

# UNVERIFIED: null for a verified report; for a failed one, the criterion the fix agent couldn't
# show, with the evidence and its reason, when the report has exactly the accepted shape (header).
UNVERIFIED=null
if [ "$(jq -r '.verified' <<< "${REPORT}")" != "true" ]; then
  UNVERIFIED=$(jq -ce --argjson report "${REPORT}" "${CRITERIA_JQ_DEFS}"'
    def obj: [ .structured_output, .context ] | map(strings | try fromjson catch empty | objects) | first;
    [ to_entries[] | select(.value | type == "object") ] as $e
    | ([ $e[] | select(.value | crit_report_entry) | .key ] | last) as $va
    | ([ $e[] | select(.value.step == "check-acceptance-fix") ] | last) as $fix
    | select($va != null and $fix != null and $fix.key > $va)
    | $fix.value
    | select((.markers | type) == "array" and any(.markers[]; . == "accept_unverified"))
    | obj | .unverified_criterion | strings | try fromjson catch empty | objects
    | select((.criterion | type) == "string") as $u
    | select(($report.suite_failure // false) != true)
    | select((($report.checks // []) | type) == "array"
        and all(($report.checks // [])[]; type == "object" and ((.result // "") | tostring | ascii_downcase) == "pass"))
    | [ $report.criteria[] | select(crit_status == "fail") ] as $failed
    | select(($failed | length) == 1 and ($failed[0].criterion | crit_key) == ($u.criterion | crit_key))
    | { criterion: ($failed[0].criterion | tostring), evidence: ($failed[0].evidence // ""), reason: ($u.reason // "") }
  ' <<< "${PRIOR_CONTEXTS}" 2>/dev/null) || fail "${UNREADABLE}"
fi

# The text of a criterion goes after a fixed bold lead-in and on one line, so it can't open a
# heading, a list or a code fence. It isn't backslash-escaped: some hosts show the prompt as
# plain text. The engine substitutes the prompt in one pass, so a {{name}} in it stays literal.
# File names come from the PR as well: each is one line of inline code, without backticks.
OUTPUT=$(jq -c --argjson confirm "${CONFIRM}" --arg n "${PR_NUMBER}" --argjson withheld "${REVIEW_WITHHELD}" \
  --argjson files "${FILES}" --arg url "${URL}" --arg sha "${HEAD_SHA:-}" --argjson unv "${UNVERIFIED}" \
  --argjson so "${SIGN_OFF}" --argjson norecord "${NO_REVIEW_RECORD}" --arg devnote "${DEVICE_NOTE}" --arg earlier "${EARLIER}" --argjson needs "${NEEDS}" \
  "${CRITERIA_JQ_DEFS}${FINDINGS_JQ_DEFS}${GATE_FINDINGS_JQ_DEFS}${NEEDS_PERSON_JQ_DEFS}"'
  ($needs | length) as $entries
  | ($devnote | crit_line(1000)) as $dev
  | (if $dev == "" then [] else [ "**Device suites:** \($dev).", "" ] end) as $device
  | [ .criteria[] | select(crit_status == "needs_person") ] as $ask
  | ($ask | length) as $count
  | (if $unv == null then [] else [ $unv.criterion ] end) as $accepting
  | (if $unv == null then [] else
       ($unv.criterion | crit_line(300)) as $what
       | ($unv.evidence | crit_line(1000)) as $how
       | ($unv.reason | crit_line(1000)) as $why
       | [ "PR #\($n) passed its checks, but the fixing agent couldn\u0027t show whether this criterion holds:",
           "",
           "**Criterion:** \(if $what == "" then "(not named)" else $what end)  ",
           "**Verifier\u0027s evidence:** \(if $how == "" then "none was given; see the verification report on the PR" else $how end)  ",
           "**Why the fix agent stopped:** \(if $why == "" then "no reason was given" else $why end)",
           "",
           "**Approve** accepts it unverified, which is recorded on the PR, and squash-merges.",
           "" ]
     end) as $unverified
  | (if $withheld then
       [ (if ($files | length) == 0
          then "**The review of PR #\($n) doesn\u0027t count as an approval: conductor couldn\u0027t check whether the PR changes the review pipeline.**"
          else "**PR #\($n) changes the review pipeline that reviewed it, so its review doesn\u0027t count as an approval.**" end),
         "" ]
       + (if $url == "" then [] else [ $url, "" ] end)
       + [ "This answer is for head `\($sha[0:7])`.", "" ]
       + (if ($files | length) == 0 then [ "Check the PR\u0027s changes by hand.", "" ]
          else
            [ "Changed review-pipeline files:", "" ]
            + [ $files[:20][] | "- `" + (crit_line(200) | gsub("`"; "")) + "`" ]
            + (if ($files | length) > 20 then [ "- and \(($files | length) - 20) more" ] else [] end)
            + [ "", "Check these changes by hand.", "" ]
          end)
     else [] end) as $sign_off
  | ($so.findings | length) as $asking
  | ([ $so.findings[] | select(is_accepted_before) ] | length) as $again
  | ($asking - $again) as $tests
  | (if $withheld then [] else answer_head($url; $sha) end) as $head
  | ($so.findings | test_changes_text($n; $head)
      + accepted_before_text($n; if $tests == 0 then $head else [] end)) as $about_findings
  | [ $so.findings[] | asked_key ] as $asked
  | (if $asking == 0 then $norecord else
       {review_stop_pr: $n, review_stop_head: $sha, review_stop_review_id: $so.review_id,
        review_stop_incomplete: "false", review_stop_findings: [ $asked[] | del(.kind) ],
        review_stop_sign_offs: [ $asked[] | select(is_accepted_before | not) ]}
     end) as $record
  | if $withheld or $count > 0 or $unv != null or $asking > 0 or $entries > 0 then
      { markers: ["ask_person"],
        asked_person: "true",
        asked_sign_off: ($withheld | tostring),
        shown_criteria: ([ $ask[] | .criterion ] + $accepting | tojson),
        accepted_unverified: ($accepting | tojson),
        context: ("Asking a person before the merge: "
          + ([ (if $withheld then "the review was withheld (review pipeline)" else empty end),
               (if $tests > 0 then "\($tests) removed or flipped test \(if $tests == 1 then "finding needs" else "findings need" end) a decision" else empty end),
               (if $again > 0 then "\($again) finding(s) accepted before, in code that changed since, need a decision" else empty end),
               (if $unv != null then "1 criterion could not be shown either way" else empty end),
               (if $count > 0 then "\($count) \(if $count == 1 then "criterion needs" else "criteria need" end) a check" else empty end),
               (if $entries > 0 then "\($entries) \(if $entries == 1 then "entry an agent says needs" else "entries an agent says need" end) a person" else empty end) ]
             | join(", and ")) + "."),
        merge_gate_prompt: (
          $sign_off
          + $about_findings
          + $unverified
          + (if $count == 0 then [] else [ "PR #\($n) passed its checks, but \(if $count == 1 then "1 acceptance criterion needs" else "\($count) acceptance criteria need" end) a person to check before the merge:",
            "" ] end)
          + [ $ask | to_entries[]
              | (.value.criterion | crit_line(300)) as $what
              | ((.value.evidence // "") | tostring | gsub("\\s+"; " ") | length > 1000) as $cut
              | (.value.evidence | crit_line(1000)) as $how
              | "\(.key + 1). **Criterion:** \(if $what == "" then "(not named)" else $what end)  ",
                "   **Check:** \(if $how == "" then "no instructions were given; see the verification report on the PR"
                                elif $cut then $how + " (the full text is in the report on the PR)"
                                else $how end)",
                "" ]
          + ($needs | np_prompt)
          + $device
          + [ "**Approve** to squash-merge. **Reject** to leave the PR open, with your note as the reason. "
              + "Your answer and note are posted on the PR, next to the full verification report."
              + (if $withheld then " A merge of the base branch alone needs no new answer; any other new commit does."
                 elif $asking > 0 then " A merge of the base branch alone needs no new answer; other new commits are reviewed again."
                 else "" end) ]
          | join("\n")) }
    elif $confirm then
      { markers: ["ask_person"],
        asked_person: "true",
        asked_sign_off: "false",
        shown_criteria: "[]",
        accepted_unverified: "[]",
        context: "Asking a person before the merge: the run was started with confirm=true.",
        merge_gate_prompt: ("verify-and-merge posted its verification report on the PR (see the post-verification step). The Summary may have been refreshed from the final diff."
          + (if $dev == "" then "" else " **Device suites:** \($dev)." end)
          + " Approve to squash-merge, or reject to leave the PR open.") }
    else
      { markers: [], asked_person: "false", asked_sign_off: "false", shown_criteria: "[]", accepted_unverified: "[]", context: "No criterion needs a person; \(if $earlier == "" then "merging" else "\($earlier). Merging" end) without a gate.", merge_gate_prompt: "" }
    end
  | . + {asked_findings: ($asked | tojson), asked_needs_person: ($needs | tojson), sign_off_pr: (if $withheld then $n else "" end), sign_off_head: (if $withheld then $sha else "" end)} + $record
' <<< "${REPORT}") || fail "could not build the gate prompt; nothing was merged"

printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${OUTPUT}"

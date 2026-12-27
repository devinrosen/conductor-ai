#!/usr/bin/env bash
# check-proof.sh — verify-and-merge: compare the tests a PR lists as the proof of its criteria
# with the issue and with what ran on the head, before the acceptance agent starts (#4365).
#
# The agent that wrote the change lists the tests that prove each acceptance criterion; the PR
# body has the list as `## Proof of the criteria` (lib-criteria-proof.sh). A script can say which
# criteria aren't in it, which listed tests don't exist and which didn't run. Whether a test
# shows what its criterion asks stays the acceptance agent's to judge.
#
# acceptance-checks.sh asked conductor for each listed test's state, in both of its parts
# (PROOF_TESTS, DEVICE_PROOF_TESTS). A test has the first of these that a part gave:
#   failed    it ran on this commit and failed
#   passed    it ran on this commit and passed
#   unclear   nothing says whether a suite that passed included it (every Swift test)
#   not_run   it exists, and no suite ran it
#   missing   the commit has no such file, or the file no such test
#   unknown   conductor couldn't look (older than 0.44.0), or no check ran
#
# The issue's criteria are the items of its checklists (`- [ ]`, `- [x]`) under a heading that
# starts with "Acceptance". They are compared with the list as lib-criteria.sh's crit_key does:
# case, spacing, backticks and a final full stop don't count.
#
# Emits:
#   markers       suites_failed when a listed test failed: the agent is not started, as after a
#                 failed check
#   suite_report  then a failed verification report for post-verification.sh, as
#                 acceptance-checks.sh's; else empty
#   proof_report  for the agent's brief, in Markdown: what doesn't fit, then each listed
#                 criterion with its tests, their state and why
#   probe_copy_script  on every emit: the path of probe-copy.sh (#4563), which the brief runs to
#                 warm a probe worktree; "" when it isn't found. The agent gets no
#                 CONDUCTOR_PIPELINE_BASE, and in a repo that pins the pipeline base the script is
#                 only in the base cache
# Empty outputs in a dry run, without a PR number, when the PR has no list, and for a PR from a
# fork (its author can edit the list). The agent then checks every criterion itself, as before.
# When gh can't read the PR or an issue it warns and says less; it never fails the run.
#
# Env: PR_NUMBER, LINKED_ISSUES (issue numbers), PROOF_TESTS, DEVICE_PROOF_TESTS, HEAD_SHA,
# DRY_RUN.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-criteria.sh
source "$(lib_path lib-criteria.sh)" || exit 1
# shellcheck source=lib-criteria-proof.sh
source "$(lib_path lib-criteria-proof.sh)" || exit 1

fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

PROBE_COPY_SCRIPT=$(lib_path probe-copy) || PROBE_COPY_SCRIPT=""

# emit MARKERS(JSON) CONTEXT SUITE_REPORT PROOF_REPORT
emit() {
  local out
  out=$(jq -n --argjson markers "$1" --arg ctx "$2" --arg suite "$3" --arg report "$4" \
    --arg probe "${PROBE_COPY_SCRIPT}" \
    '{markers: $markers, context: $ctx, suite_report: $suite, proof_report: $report, probe_copy_script: $probe}') \
    || fail "could not write the result"
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${out}"
  exit 0
}

[ "${DRY_RUN:-}" != "true" ] \
  || emit '[]' "dry run: would compare the PR's list of tests with the issue's criteria" "" ""
[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] \
  || emit '[]' "No PR number, so no list of tests to compare with the criteria." "" ""

if ! view=$(gh_retry gh pr view "${PR_NUMBER}" --json body,isCrossRepository); then
  echo "WARNING: could not read PR #${PR_NUMBER}; the acceptance agent gets no proof report" >&2
  emit '[]' "PR #${PR_NUMBER} could not be read, so its list of tests wasn't compared with the criteria." "" ""
fi
[ "$(jq -r '.isCrossRepository == false' <<< "${view}" 2>/dev/null)" = "true" ] \
  || emit '[]' "The PR is from a fork, so a list of tests in its description doesn't count." "" ""
LIST=$(proof_from_body "$(jq -r '.body // ""' <<< "${view}")")
[ -n "${LIST}" ] \
  || emit '[]' "The PR lists no tests as the proof of its criteria." "" ""

# checklist_items — the checklist items under an "Acceptance…" heading of the Markdown on
# stdin, one a line, each with its continuation lines.
checklist_items() {
  tr -d '\r' | awk '
    function flush() { if (item != "") print item; item = "" }
    /^[[:space:]]*(```|~~~)/ { flush(); fenced = !fenced; next }
    fenced { next }
    /^#+[[:space:]]/ {
      flush()
      match($0, /^#+/)
      if (inside && RLENGTH > level) next
      title = tolower(substr($0, RLENGTH + 1))
      sub(/^[[:space:]]+/, "", title)
      inside = (title ~ /^acceptance/)
      level = RLENGTH
      next
    }
    !inside { next }
    /^[[:space:]]*[-*+][[:space:]]+\[[ xX]\][[:space:]]/ {
      flush()
      item = $0
      sub(/^[[:space:]]*[-*+][[:space:]]+\[[ xX]\][[:space:]]+/, "", item)
      next
    }
    /^[[:space:]]*$/ || /^[[:space:]]*([-*+]|[0-9]+[.)])[[:space:]]/ { flush(); next }
    item != "" { line = $0; sub(/^[[:space:]]+/, "", line); item = item " " line }
    END { flush() }'
}

ISSUES='[]'
for n in $(printf '%s' "${LINKED_ISSUES:-}" | tr -c '0-9' ' '); do
  if body=$(gh_retry gh issue view "${n}" --json body --jq '.body // ""'); then
    entry=$(printf '%s\n' "${body}" | checklist_items | jq -cRn --argjson n "${n}" \
      '{number: $n, read: true, criteria: [inputs | select(test("\\S"))]}') \
      || fail "could not read the criteria of issue #${n}"
  else
    echo "WARNING: could not read issue #${n}; its criteria weren't compared with the PR's list" >&2
    entry=$(jq -cn --argjson n "${n}" '{number: $n, read: false, criteria: []}')
  fi
  ISSUES=$(jq -c --argjson e "${entry}" '. + [$e]' <<< "${ISSUES}") || fail "could not collect the criteria"
done

# states JSON — one part's states, `[]` when it gave none.
states() { jq -c 'if type == "array" then . else error("no list") end' <<< "${1:-}" 2>/dev/null || echo '[]'; }
CHECKS_STATES=$(states "${PROOF_TESTS:-}")
DEVICE_STATES=$(states "${DEVICE_PROOF_TESTS:-}")
[ -n "${CHECKS_STATES}" ] || CHECKS_STATES='[]'
[ -n "${DEVICE_STATES}" ] || DEVICE_STATES='[]'

# Everything the outputs need, in one object.
RESULT=$(jq -cn --argjson list "${LIST}" --argjson issues "${ISSUES}" \
  --argjson a "${CHECKS_STATES}" --argjson b "${DEVICE_STATES}" "${CRITERIA_JQ_DEFS}"'
  ["failed", "passed", "unclear", "not_run", "missing", "unknown"] as $order
  | ($a + $b | map(select(type == "object"))) as $states
  | def known($t):
      [ $states[] | select(.file == $t.file and .name == $t.name)
        | . as $s | {state: $s.state, why: ($s.why // ""), rank: ($order | index([$s.state]))}
        | select(.rank != null) ]
      | min_by(.rank) // {state: "unknown", why: "no check before this step says whether it ran"};
  ($list | map(.tests |= map(. + (known(.) | {state, why})))) as $listed
  | ($listed | map(.criterion | crit_key)) as $keys
  | [$issues[] | .number as $n | .criteria[] | {issue: $n, text: ., key: crit_key}] as $wanted
  | {listed: $listed,
     unread: [$issues[] | select(.read | not) | .number],
     no_checklist: [$issues[] | select(.read and .criteria == []) | .number],
     compared: [$issues[] | select(.criteria != []) | .number],
     absent: [$wanted[] | select(.key as $k | $keys | any(.[]; . == $k) | not)],
     foreign: (if $wanted == [] then [] else
       [$listed[] | select((.criterion | crit_key) as $k | $wanted | any(.[]; .key == $k) | not) | .criterion] end),
     bare: [$listed[] | select(.tests == [] and (.no_test | not)) | .criterion],
     failed: [$listed[] | .criterion as $c | .tests[] | select(.state == "failed") | . + {criterion: $c}],
     unproven: ([$listed[].tests[] | select(.state == "missing" or .state == "not_run")] | unique_by([.file, .name]))}') \
  || fail "could not compare the PR's list with the issue"

REPORT=$(jq -r "${CRITERIA_JQ_DEFS}"'
  def text: crit_line(1000);
  def code: "`" + (crit_line(300) | gsub("`"; "\u0027")) + "`";
  def numbers: map("#\(.)") | join(", ");
  def state_label: {not_run: "not run"}[.] // .;
  ([ (.unread[] | "- Issue #\(.) could not be read. Read it yourself and compare its criteria with the list."),
     (.no_checklist[] | "- Issue #\(.) has no checklist under an \"Acceptance\" heading, so its criteria were not compared with the list. Take them from the issue yourself."),
     (.absent[] | "- Not in the list, or worded differently there (issue #\(.issue)): " + (.text | text)),
     (.foreign[] | "- In the list, but not a criterion of the issue: " + text),
     (.bare[] | "- Listed with no test and no reason: " + text),
     (.unproven[] | "- A listed test " + (if .state == "missing" then "does not exist" else "did not run" end)
        + ": " + (.name | code) + " in " + (.file | code)) ]) as $findings
  | (if .compared == [] and .unread == [] and .no_checklist == [] then "No issue is linked, so the list was compared with none.\n\n" else "" end)
    + (if $findings != [] then "What does not fit:\n" + ($findings | join("\n"))
       elif .compared == [] then "Nothing else to report."
       else "Every criterion in the checklist of " + (.compared | numbers) + " is in the list." end)
    + "\n\nThe list:\n"
    + ([.listed | to_entries[] | "\(.key + 1). " + (.value.criterion | text) + "\n"
        + (if .value.tests != [] then
             ([.value.tests[] | "   - " + (.name | code) + " in " + (.file | code) + ": **" + (.state | state_label) + "**"
               + (if .why == "" then "" else " (" + (.why | crit_line(300)) + ")" end)] | join("\n"))
           elif .value.no_test then "   - no test: " + (.value.no_test | text)
           else "   - no test, and no reason given" end)] | join("\n"))' <<< "${RESULT}") \
  || fail "could not write the proof report"

SHA="${HEAD_SHA:-}"
CONTEXT=$(jq -r --arg sha "${SHA:0:7}" '
  [.listed[].tests[]] as $t
  | "Proof of the criteria on \($sha): \(.listed | length) criteria listed with \($t | length) tests, "
    + "\([$t[] | select(.state == "passed")] | length) of them passed; "
    + "\(.absent | length) of the issue\u0027s criteria not in the list, "
    + "\(.unproven | length) listed tests missing or not run."' <<< "${RESULT}") \
  || fail "could not write the context"

if [ "$(jq -r '.failed == []' <<< "${RESULT}")" = "true" ]; then
  emit '[]' "${CONTEXT}" "" "${REPORT}"
fi

SUITE_REPORT=$(jq -c --arg sha "${SHA:0:7}" "${CRITERIA_JQ_DEFS}"'
  (.failed | group_by([.file, .name])) as $tests
  | {verified: false, suite_failure: true, source: "acceptance-checks", issues: [], criteria: [],
     checks: [$tests[] | .[0] as $t | {command: ("proof test: " + ($t.name | crit_line(300))), result: "fail",
       tests: ($t.name | crit_line(300)),
       excerpt: (($t.file | crit_line(300)) + ": " + ($t.why | crit_line(500)) + "\nListed as the proof of: "
         + ([.[].criterion | crit_line(300)] | join("; ")))}],
     summary: ("A test listed as the proof of a criterion failed on \($sha), so the acceptance criteria weren\u0027t checked: "
       + ([$tests[] | .[0] | "\(.name | crit_line(300)) in \(.file | crit_line(300)) (\(.why | crit_line(300)))"] | join("; ")) + "."),
     defects: []}' <<< "${RESULT}") || fail "could not build the failure report"
jq -r '.failed[] | "\(.name) in \(.file) failed: \(.why)"' <<< "${RESULT}" >&2
emit '["suites_failed"]' "${CONTEXT} FAILED: $(jq -r '[.failed[].name] | unique | join(", ")' <<< "${RESULT}")." "${SUITE_REPORT}" "${REPORT}"

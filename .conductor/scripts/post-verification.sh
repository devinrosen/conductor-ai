#!/usr/bin/env bash
# post-verification.sh — posts verify-and-merge's report on the PR (#3407), and stops
# the run when verification failed or was incomplete.
# Env vars: PRIOR_OUTPUT (verify-acceptance's structured output), PRIOR_CONTEXTS (below), SUITE_REPORT
# (below), PR_NUMBER, HEAD_SHA (from check-pr-ready), DRY_RUN (print the comment instead of posting it).
#
# PRIOR_CONTEXTS: the run's prior_contexts. In verify-and-merge the wait for still-running checks
# and its recheck come after verify-acceptance (#4187), so prior_output is then the recheck's
# output, not the report. When PRIOR_CONTEXTS is a JSON array with a report entry (lib-criteria.sh's
# crit_report_entry: verify-acceptance, or the criterion checks wait after it, which rewrote its
# needs_check criteria, #4521), the last such entry's structured_output is the report, used
# instead of PRIOR_OUTPUT. Unset, an unfilled `{{...}}` placeholder, not an array, or no such entry (the
# child workflows' post steps, an older workflow copy) keeps PRIOR_OUTPUT. SUITE_REPORT still wins.
#
# Fails closed: an unreadable report, a verified report with a failed criterion, a head that moved, or a working tree the agent
# changed (the error names the files) exits 1 without posting, so nothing the agent altered can be merged.
# SHOWN_CRITERIA: set only for the second check, after a conflicting base merge: merge-gate.sh's
# shown_criteria. A criterion that needs a person and isn't in it (every one, when nobody was
# asked) stops the run after the report is posted, so it is never merged unasked (#3855).
# ACCEPTED_UNVERIFIED: merge-gate.sh's accepted_unverified, a JSON array of the criteria a person
# accepted unverified at human_review (#4171). Unset, empty or an unfilled `{{...}}` placeholder
# is []; anything else that isn't an array of strings fails. It counts only with SHOWN_CRITERIA:
# a failed verdict whose failed criteria are all in it (compared as lib-criteria.sh's crit_key),
# with no check `fail` or `incomplete` and no suite failure, carries over instead of refusing.
# The report says so, the UNASKED check below still applies, and the run emits verified. Any
# other failure refuses as before.
# TRUSTED_REVIEW_BOTS: bot logins whose earlier report counts as already posted.
#
# Verdicts: pass (verified), fail, incomplete (#3659): not verified, no criterion `fail`,
# no check `fail`, and at least one check `incomplete` (cut short, for example by the agent's
# command timeout). Incomplete still stops the run and never merges, but its report and stop
# reason say that nothing failed, so a resume or a hand merge is safe. And refused (#4077).
#
# A refusal (#4077): the recipe ruled that verify-and-merge must not merge this PR, and the report
# has `refused: {reason}` with `verified: false`. It is a decision, not a failure: the report is a
# short "Refused" one (the reason, the summary and the checks before the verification; no criteria
# table), no fix is tried (no try_fix, even with AUTO_FIX), AFTER_FIX, SHOWN_CRITERIA and the
# full-disk check don't apply, and the run stops with `FLOW_STOP: refused: <reason>`. conductor
# reads that reserved prefix: the run gets a `refused` field, can't be resumed, and the queue hands
# its item off instead of parking it. Fails closed: `refused` that isn't an object, has no
# non-blank `reason`, or comes with `verified: true` exits 1 without posting.
#
# One fix after a failed verification (#3876):
# AUTO_FIX: true, false or empty (an unfilled placeholder counts as empty, which is off). With
# true, a failed verification (verdict fail, with a failed criterion or check) that is not a dry
# run and not the check after a conflicting base merge (no SHOWN_CRITERIA) posts the report with
# a line saying a fix follows, then emits try_fix and first_verification (a compact JSON string
# with the failed criteria and checks, incomplete_checks (the number of checks `incomplete`) and
# the smaller defects) instead of refusing. fix-failed-verification makes the fix, or, when the
# fixing agent can't show whether the one failed criterion holds, a person is asked at
# human_review (acceptance-fix.sh reads incomplete_checks, #4171); an incomplete verification
# still refuses.
# AFTER_FIX: true, false or empty, as AUTO_FIX. With true (reverify-acceptance-fix, the second
# check), a failure refuses with "verification failed after one fix attempt", and never tries
# another fix.
# The report renders the verifier's optional `defects` (smaller problems that fail nothing), and
# each criterion's optional `proven_by` (a "Proven by" column, when any has it) and `test_gap` (in
# the evidence cell) (#4365).
#
# A path-triggered suite that failed after a base merge (#3980):
# SUITE_REPORT: merged-suites.sh's suite_report. When it is non-empty and not an unfilled
# `{{...}}` placeholder (a workflow copy without the step; only a value that starts with `{{`,
# since a real report holds raw test output that may contain it), it is the report, used instead of
# PRIOR_OUTPUT: verified false, no criteria, a failed check per failing suite and
# suite_failure true (verify-acceptance was skipped). The comment says the criteria weren't
# checked because the suite failed first, and the stop reason and the try_fix context name the
# suite and its failing tests. AUTO_FIX, AFTER_FIX and SHOWN_CRITERIA apply as to any failed
# verification. An empty value is the old behaviour.
# A report whose `source` is `acceptance-checks` (#4364, acceptance-checks.sh) is any check of
# verify.toml that failed before verify-acceptance, or a test the PR lists as proof that failed
# (#4365, check-proof.sh): the wordings then say "a check" instead of a
# path-triggered suite after the base merge.
#
# CHECKS_REPORT, DEVICE_REPORT: acceptance-checks.sh's tables of the checks that ran or were
# skipped, with why (#4364), shown under "Checks before the verification". Unset, empty or an
# unfilled `{{...}}` placeholder shows nothing.
# DEVICE_ON_BASE_NOTE: device-on-base.sh's device_on_base_note (#4492). When the device suites
# were left to the base branch it is shown there too, as a "Device suites:" line naming how often
# the base branch runs them and the commit they last passed on for the PR, so the report never
# reads as if they passed on this head. Unset, empty or an unfilled `{{...}}` shows nothing.
#
# A full disk (#4449): when a failed criterion's evidence, or a failed or incomplete check's
# command or excerpt (of the report, which a SUITE_REPORT is), or CHECKS_REPORT, says `No space
# left on device` or `os error 28` (lib-disk-full.sh), the failure isn't the change's. The report
# is posted, no fix is tried (no try_fix, even with AUTO_FIX), and the run stops with a reason
# that says the disk is full and from which step to resume once there is space.
#
# A criterion's status is read through lib-criteria.sh. The report marks the criteria that need
# a person before the merge and those that can only be checked after it (#3778); neither stops
# the first check. merge-gate.sh opens the gate for the first kind.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-criteria.sh
source "$(lib_path lib-criteria.sh)"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# shellcheck source=lib-disk-full.sh
source "$(lib_path lib-disk-full.sh)"

# A deliberate refusal: the PR is left as it is. The `FLOW_STOP:` marker (as the last stderr
# line, with a non-zero exit) makes the engine end the run `stopped`, with this reason, instead
# of failed (#3747; older conductors read the `conductor-stop:` form). Both helpers
# flatten their message to one line, so embedded command output can neither push the marker off
# the last line nor put a line of its own that starts with it.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# A refusal by the recipe (#4077): the run stops with the reserved `refused: ` reason, which
# conductor shows as refused and never resumes. Flattened to one line, as above.
refused_stop() { printf 'FLOW_STOP: refused: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# An error (a failed gh/git call, a bad input): no marker, so the run still shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{7,40}$ ]] || fail "no valid head SHA"
# dry_run is an engine built-in, always set.
DRY_RUN="${DRY_RUN:-}"
# flag NAME: a true/false/empty input; an unfilled `{{...}}` placeholder (a workflow copy older
# than the input) counts as empty, so the behaviour stays as before.
flag() {
  local v="${!1:-}"
  [[ "${v}" == *"{{"* ]] && v=""
  case "${v}" in true | false | "") printf '%s' "${v}" ;; *) fail "$1 must be true, false or empty, got '${v}'" ;; esac
}
AUTO_FIX=$(flag AUTO_FIX)
AFTER_FIX=$(flag AFTER_FIX)
# Fails closed: a merge-gate.sh that doesn't emit it leaves the placeholder here.
if [ -n "${SHOWN_CRITERIA+set}" ]; then
  echo "${SHOWN_CRITERIA}" | jq -e 'type == "array"' >/dev/null 2>&1 \
    || fail "could not read the criteria shown at human_review; nothing was merged"
fi
ACCEPTED="[]"
if [ -n "${ACCEPTED_UNVERIFIED:-}" ] && [[ "${ACCEPTED_UNVERIFIED}" != "{{"* ]]; then
  ACCEPTED=$(jq -ce 'select(type == "array" and all(.[]; type == "string"))' <<< "${ACCEPTED_UNVERIFIED}" 2>/dev/null) \
    || fail "could not read the criteria accepted unverified at human_review; nothing was merged"
fi

# The step names are fixed in lib-criteria.sh's crit_report_entry, shared with merge-gate.sh. A
# structured_output that isn't a JSON object becomes null, which the report check below refuses. Too large for the environment, the history
# arrives as PRIOR_CONTEXTS_FILE (#4413); a file that can't be read is an error.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read; nothing was merged"
if [ -n "${PRIOR_CONTEXTS:-}" ] && [[ "${PRIOR_CONTEXTS}" != "{{"* ]] \
  && jq -e "${CRITERIA_JQ_DEFS}"'type == "array" and any(.[]; crit_report_entry)' \
    <<< "${PRIOR_CONTEXTS}" >/dev/null 2>&1; then
  PRIOR_OUTPUT=$(jq -c "${CRITERIA_JQ_DEFS}"'
    [ .[] | select(crit_report_entry) ] | last
    | .structured_output
    | if type == "string" then (try fromjson catch null) else . end
  ' <<< "${PRIOR_CONTEXTS}" 2>/dev/null) || PRIOR_OUTPUT=""
fi

SUITE_FAILED=""
CHECKS_SOURCE="" # the suite report is acceptance-checks.sh's
if [ -n "${SUITE_REPORT:-}" ] && [[ "${SUITE_REPORT}" != "{{"* ]]; then
  echo "${SUITE_REPORT}" | jq -e '.suite_failure == true and .verified == false' >/dev/null 2>&1 \
    || fail "the path-triggered suite report is unreadable; nothing was merged"
  PRIOR_OUTPUT="${SUITE_REPORT}"
  SUITE_FAILED=1
  if echo "${SUITE_REPORT}" | jq -e '.source == "acceptance-checks"' >/dev/null 2>&1; then
    CHECKS_SOURCE=1
  fi
fi
[[ "${CHECKS_REPORT:-}" != "{{"* ]] || CHECKS_REPORT=""
[[ "${DEVICE_REPORT:-}" != "{{"* ]] || DEVICE_REPORT=""
DEVICE_ON_BASE_NOTE="${DEVICE_ON_BASE_NOTE:-}"
case "${DEVICE_ON_BASE_NOTE}" in *"{{"*) DEVICE_ON_BASE_NOTE="" ;; esac

echo "${PRIOR_OUTPUT:-}" | jq -e '(.verified | type) == "boolean" and (.criteria | type) == "array" and all(.criteria[]; type == "object")' >/dev/null 2>&1 \
  || fail "verification report unreadable (verify-acceptance gave no verified/criteria)"

# A report claiming verified while a criterion failed must never reach the merge.
echo "${PRIOR_OUTPUT}" | jq -e "${CRITERIA_JQ_DEFS}"'.verified == true and ([.criteria[] | select(crit_status == "fail")] | length) > 0' >/dev/null 2>&1 \
  && fail "report says verified but a criterion has status fail; nothing was merged"

[ "$(git rev-parse HEAD)" = "${HEAD_SHA}" ] || refuse "the branch head moved during verification; re-run verify-and-merge"
[ -z "$(git status --porcelain)" ] || fail "verify-acceptance left changes in the worktree; nothing was merged: $(dirty_files)"

VERIFIED=$(echo "${PRIOR_OUTPUT}" | jq -r '.verified')
# One verdict drives the heading, the Verdict cell, the duplicate check and the stop reason.
VERDICT=$(echo "${PRIOR_OUTPUT}" | jq -r "${CRITERIA_JQ_DEFS}"'
  def lc: tostring | ascii_downcase;
  if .verified then "pass"
  elif ([.criteria[] | select(crit_status == "fail")] | length) == 0
       and ([(.checks // [])[] | select(type == "object") | select((.result // "") | lc == "fail")] | length) == 0
       and ([(.checks // [])[] | select(type == "object") | select((.result // "") | lc == "incomplete")] | length) > 0
  then "incomplete"
  else "fail" end')
# A refusal by the recipe (#4077). null counts as no refusal; anything else must be an object with
# a non-blank reason, on a report that isn't verified.
REFUSED_REASON=""
if echo "${PRIOR_OUTPUT}" | jq -e '.refused != null' >/dev/null 2>&1; then
  REFUSED_REASON=$(echo "${PRIOR_OUTPUT}" | jq -r '
    if (.refused | type) == "object" and (.refused.reason | type) == "string" then .refused.reason else "" end') \
    || REFUSED_REASON=""
  [[ "${REFUSED_REASON}" =~ [^[:space:]] ]] \
    || fail "verification report unreadable (refused has no reason); nothing was merged"
  [ "${VERIFIED}" = "false" ] || fail "report says verified but also refused; nothing was merged"
  VERDICT=refused
fi
# A failure on a full disk (#4449) is nobody's to fix: a person frees space and resumes.
DISK_FULL=""
UNREADABLE_FAILURE=""
if [ "${VERDICT}" != "pass" ] && [ "${VERDICT}" != "refused" ]; then
  FAILED_TEXT=$(echo "${PRIOR_OUTPUT}" | jq -r "${CRITERIA_JQ_DEFS}"'
    [ (.criteria[] | select(crit_status == "fail") | (.evidence // "")),
      ((.checks // [])[] | select(type == "object")
        | select((.result // "") | tostring | ascii_downcase | IN("fail", "incomplete"))
        | "\(.command // "") \(.excerpt // "")") ]
    | map(tostring) | join("\n")') || {
    # An unreadable report can't be told from a full disk: say so, and try no fix on it.
    echo "post-verification: could not read the failed text for the full-disk check; no fix is tried" >&2
    FAILED_TEXT=""
    UNREADABLE_FAILURE=1
  }
  if disk_full_in "${FAILED_TEXT}" "${CHECKS_REPORT:-}"; then
    DISK_FULL=1
  fi
fi
# One fix attempt: only for a real failure (a criterion or a check failed), never in a dry run,
# after a fix, after a conflicting base merge (SHOWN_CRITERIA), or on a full disk.
TRY_FIX=false
if [ "${VERDICT}" = "fail" ] && [ -z "${DISK_FULL}" ] && [ -z "${UNREADABLE_FAILURE}" ] && [ "${AUTO_FIX}" = "true" ] && [ "${AFTER_FIX}" != "true" ] \
  && [ "${DRY_RUN}" != "true" ] && [ -z "${SHOWN_CRITERIA+set}" ] \
  && echo "${PRIOR_OUTPUT}" | jq -e "${CRITERIA_JQ_DEFS}"'
    ([.criteria[] | select(crit_status == "fail")] | length)
    + ([(.checks // [])[] | select(type == "object") | select((.result // "") | tostring | ascii_downcase == "fail")] | length) > 0' >/dev/null 2>&1; then
  TRY_FIX=true
fi
# After a conflicting base merge (SHOWN_CRITERIA), the criteria a person accepted unverified at
# human_review carry over when they are the only failure (#4171): CARRIED is their number.
CARRIED=""
if [ "${VERDICT}" = "fail" ] && [ -n "${SHOWN_CRITERIA+set}" ] && [ -z "${SUITE_FAILED}" ]; then
  CARRIED=$(echo "${PRIOR_OUTPUT}" | jq -r --argjson accepted "${ACCEPTED}" "${CRITERIA_JQ_DEFS}"'
    ($accepted | map(crit_key)) as $ok
    | [ .criteria[] | select(crit_status == "fail") ] as $failed
    | if .suite_failure == true
         or ([(.checks // [])[] | select(type != "object" or ((.result // "") | tostring | ascii_downcase | IN("fail", "incomplete")))] | length) > 0
         or ($failed | length) == 0
         or any($failed[]; (.criterion | crit_key) as $k | any($ok[]; . == $k) | not)
      then "" else ($failed | length | tostring) end') \
    || fail "could not compare the failed criteria with those accepted at human_review"
fi
BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/verify_report.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT

# Evidence is agent text: keep table cells to one line and escape the separator.
echo "${PRIOR_OUTPUT}" | jq -r --arg sha "${HEAD_SHA}" --arg verdict "${VERDICT}" --arg refused "${REFUSED_REASON}" --arg try_fix "${TRY_FIX}" --arg after_fix "${AFTER_FIX}" --arg carried "${CARRIED}" \
  --arg checks_report "${CHECKS_REPORT:-}" --arg device_report "${DEVICE_REPORT:-}" --arg device_note "${DEVICE_ON_BASE_NOTE}" "${CRITERIA_JQ_DEFS}"'
  # No HTML comment opener from agent text: the comment is posted as a trusted author, so one
  # could forge a pipeline marker. Every agent-written field goes through it (#3989).
  def inert: tostring | gsub("<!--"; "&lt;!--");
  def cell: inert | gsub("\r?\n"; " ") | gsub("\\|"; "\\|");
  # A check read from CI links its job (#3684). The link is agent text, so only a plain
  # https URL (no quotes, angle brackets or whitespace) is rendered; anything else is dropped.
  def ci_link: if type == "string" and test("\\Ahttps://[^\"<>\\s]+\\z") then " — <a href=\"\(.)\">CI run</a>" else "" end;
  # What the verdict on a criterion rests on, and a listed test that passed but does not show it
  # (#4365). Both are optional; without proven_by on any criterion the table has no such column.
  def proven_by: {test_read: "a test it read", own_check: "its own check"}[(.proven_by // "") | tostring] // "—";
  def test_gap: (.test_gap // "" | cell) | if . == "" then "" else " **Test gap:** " + . end;
  # "1 criterion <one>" or "N criteria <many>", and nothing for none.
  def count_line($status; $one; $many):
    ([ .criteria[] | select(crit_status == $status) ] | length) as $n
    | if $n == 0 then empty elif $n == 1 then "1 criterion \($one)", "" else "\($n) criteria \($many)", "" end;
  "<!-- conductor-verification -->",
  "## verify-and-merge — \({pass: "Verified", incomplete: "Verification incomplete", refused: "Refused"}[$verdict] // "Verification failed")",
  "",
  "Head: `\($sha[0:7])`. Verdict: `\($verdict)`. Issues: \((.issues // []) | map("#\(.)") | join(", ") | if . == "" then "none" else . end).",
  "",
  (if $verdict == "refused" then "Refused: \($refused | inert | gsub("\r?\n"; " "))", "", "The recipe rules that verify-and-merge doesn\u0027t merge this PR, so nothing was checked or merged and no fix is tried. The PR is left open.", "" else empty end),
  (if $after_fix == "true" and $verdict != "refused" then "This is the second verification, after one fix attempt; the first report is above.", "" else empty end),
  (.summary // "" | inert),
  "",
  (if .suite_failure == true and .source == "acceptance-checks" then "A check failed on this head, so verify-acceptance didn\u0027t run and the acceptance criteria weren\u0027t checked.", ""
   elif .suite_failure == true then "A path-triggered test suite failed on this head after the base merge, so verify-acceptance didn\u0027t run and the acceptance criteria weren\u0027t checked.", "" else empty end),
  (if $try_fix == "true" then "The run tries one fix; a second report follows.", "" else empty end),
  (if $carried == "" then empty
   elif $carried == "1" then "1 criterion accepted unverified at human_review carries over.", ""
   else "\($carried) criteria accepted unverified at human_review carry over.", "" end),
  (if $verdict == "refused" then empty else
    count_line("needs_person"; "needs a person to check it before the merge."; "need a person to check them before the merge."),
    count_line("after_merge"; "can only be checked after the merge."; "can only be checked after the merge.") end),
  (if $verdict == "refused" or (.suite_failure == true and (.criteria | length) == 0) then empty else
    "### Acceptance criteria",
    "",
    (any(.criteria[]; (.proven_by // "") != "") as $proven
     | "| Criterion | Status |" + (if $proven then " Proven by |" else "" end) + " Evidence |",
       "| --- | --- |" + (if $proven then " --- |" else "" end) + " --- |",
       (.criteria[] | "| \(.criterion | cell) | \(crit_label) |" + (if $proven then " \(proven_by) |" else "" end)
         + " \(.evidence | cell)\(test_gap) |")),
    "" end),
  ((.defects // []) | if type == "array" then . else [] end | map(select(. != null) | inert | gsub("\r?\n"; " ")) | select(length > 0)
   | "### Other defects", "", (.[] | "- \(.)"), ""),
  # Each is a Markdown table built by the script, not by an agent; test and job names are in it.
  # The device suites left to the base branch (#4492): the text from conductor, on one line.
  (([$checks_report, $device_report] | map(select(. != "") | inert))
   + (if $device_note == "" then [] else [ "**Device suites:** \($device_note | cell)." ] end)
   | if length == 0 then empty else "### Checks before the verification", "", (.[] | ., "") end),
  (if ((.checks // []) | length) > 0 then
     "### Checks run", "",
     ((.checks)[] | "<details><summary>\(.result | ascii_upcase | inert): <code>\(.command | cell)</code>\(.link | ci_link)</summary>\n\n```\n\(.excerpt // "" | inert)\n```\n\n</details>")
   else empty end),
  (if ((.run_ids // []) | length) > 0 then "", "Dry-run smoke runs: " + ((.run_ids) | map("`\(inert)`") | join(", ")) else empty end)
' > "${BODY_FILE}"

if [ "${DRY_RUN:-}" = "true" ]; then
  echo "[dry run] would comment on PR #${PR_NUMBER}:"
  cat "${BODY_FILE}"
else
  # A resume or re-run must not post a second report for the same head and verdict;
  # a pass or fail after an earlier fail or incomplete at the same head still posts.
  OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || fail "could not resolve the repository"
  # Only a report from a trusted author counts (the same rule as check-pr-ready's review
  # check): anyone else's look-alike comment must not suppress the real report.
  EXISTING=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments" | jq -s --arg sha "${HEAD_SHA:0:7}" --arg verdict "${VERDICT}" --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
    [ add // [] | .[] | select((.body // "") | contains("<!-- conductor-verification -->"))
      | select(trusted_author($bots))
      | select((.body // "") | contains("Head: `" + $sha + "`. Verdict: `" + $verdict + "`")) ] | length') \
    || fail "could not list the comments of PR #${PR_NUMBER}"
  if [ "${EXISTING}" -gt 0 ]; then
    echo "A verification report for ${HEAD_SHA:0:7} is already on PR #${PR_NUMBER}; not posting another." >&2
  else
    check_text_before_post "${OWNER_REPO}" "${BODY_FILE}" \
      || fail "did not post the report on PR #${PR_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md"
    gh_retry gh pr comment "${PR_NUMBER}" --body-file "${BODY_FILE}" >/dev/null || fail "could not post the report on PR #${PR_NUMBER}"
  fi
fi

if [ "${VERDICT}" = "refused" ]; then
  refused_stop "${REFUSED_REASON}"
fi
if [ -n "${DISK_FULL}" ]; then
  refuse "the disk is full (No space left on device) during verification on ${HEAD_SHA:0:7}; nothing failed in the change and no fix was tried: free disk space, then resume the run from the step that ran the checks (a resume of this step stops here again); PR #${PR_NUMBER} left open"
fi
if [ "${VERDICT}" = "incomplete" ]; then
  # The brief starts such a summary with "verification incomplete:"; don't say it twice.
  refuse "verification incomplete: $(echo "${PRIOR_OUTPUT}" | jq -r '(.summary // "see the report") | tostring | sub("^verification incomplete:\\s*"; ""; "i")'); nothing failed, so a resume or a hand merge is safe once the cut-short check passes; PR #${PR_NUMBER} left open"
fi
# SUITES: for a suite report, the failing suites as `<check> (failing tests: a, b)`.
SUITES=""
if [ -n "${SUITE_FAILED}" ]; then
  SUITES=$(echo "${PRIOR_OUTPUT}" | jq -r '[ (.checks // [])[] | select(type == "object") | select((.result // "") == "fail")
    | "\(.command // "a suite") (failing tests: \(if (.tests // "") == "" then "not recognised in the output" else .tests end))" ] | join("; ")')
fi
if [ "${TRY_FIX}" = "true" ]; then
  # Evidence and excerpts are cut short, so the report fits in a workflow input and a prompt.
  FIRST=$(echo "${PRIOR_OUTPUT}" | jq -c --arg sha "${HEAD_SHA}" "${CRITERIA_JQ_DEFS}"'
    def short($n): tostring | if length > $n then .[0:$n] + " [...]" else . end;
    { head: $sha, issues: (.issues // []), summary: ((.summary // "") | short(1500)),
      failed_criteria: [ .criteria[] | select(crit_status == "fail")
        | {criterion: (.criterion | short(500)), evidence: ((.evidence // "") | short(1500))} ],
      failed_checks: [ (.checks // [])[] | select(type == "object")
        | select((.result // "") | tostring | ascii_downcase == "fail")
        | {command: ((.command // "") | short(500)), excerpt: ((.excerpt // "") | short(1500))} ],
      incomplete_checks: ([ (.checks // [])[] | select(type == "object")
        | select((.result // "") | tostring | ascii_downcase == "incomplete") ] | length),
      defects: [ (.defects // []) | if type == "array" then .[] else empty end | select(. != null) | short(500) ] }') \
    || fail "could not summarise the failed report for the fix"
  WHAT="Verification failed"
  [ -z "${SUITE_FAILED}" ] || WHAT="A path-triggered suite failed on ${HEAD_SHA:0:7} after the base merge: ${SUITES}"
  [ -z "${CHECKS_SOURCE}" ] || WHAT="A check failed on ${HEAD_SHA:0:7}: ${SUITES}"
  jq -n --arg n "${PR_NUMBER}" --arg first "${FIRST}" --arg what "${WHAT}" \
    '{markers: ["try_fix"], context: "\($what); the report is on PR #\($n), and the run tries one fix.", first_verification: $first}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
fi
if [ "${VERIFIED}" != "true" ] && [ -z "${CARRIED}" ]; then
  if [ -n "${SUITE_FAILED}" ]; then
    AFTER=""
    [ "${AFTER_FIX}" != "true" ] || AFTER=" after one fix attempt"
    [ -z "${CHECKS_SOURCE}" ] \
      || refuse "a check failed on ${HEAD_SHA:0:7}${AFTER}: ${SUITES}; the acceptance criteria weren't checked; PR #${PR_NUMBER} left open"
    refuse "a path-triggered suite failed on ${HEAD_SHA:0:7} after the base merge${AFTER}: ${SUITES}; the acceptance criteria weren't checked; PR #${PR_NUMBER} left open"
  fi
  if [ "${AFTER_FIX}" = "true" ]; then
    refuse "verification failed after one fix attempt: $(echo "${PRIOR_OUTPUT}" | jq -r '.summary // "see the report"'); both reports are on PR #${PR_NUMBER}, left open"
  fi
  refuse "verification failed: $(echo "${PRIOR_OUTPUT}" | jq -r '.summary // "see the report"'); PR #${PR_NUMBER} left open"
fi

if [ -n "${SHOWN_CRITERIA+set}" ]; then
  UNASKED=$(echo "${PRIOR_OUTPUT}" | jq -r --argjson shown "${SHOWN_CRITERIA}" "${CRITERIA_JQ_DEFS}"'
    ($shown | map(crit_key)) as $seen
    | [ .criteria[] | select(crit_status == "needs_person")
        | (.criterion | crit_key) as $k | select(any($seen[]; . == $k) | not) ]
    | length') || fail "could not compare the criteria with those shown at human_review"
  # The report on the PR names them. A new run verifies the merged head and asks.
  [ "${UNASKED}" = "0" ] \
    || refuse "${UNASKED} of the criteria that need a person after the base merge had not been shown at human_review; run verify-and-merge again to be asked; PR #${PR_NUMBER} left open"
fi

jq -n --arg n "${PR_NUMBER}" --arg carried "${CARRIED}" '{markers: ["verified"],
  context: ("Verification report posted on PR #\($n)."
    + (if $carried == "" then "" else " \($carried) criterion(s) accepted unverified at human_review carry over." end))}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

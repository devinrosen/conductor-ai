#!/usr/bin/env bash
# record-gate-answer.sh — posts a person's answer at verify-and-merge's human_review gate on
# the PR, then lets the run go on to the merge or stops it (#3778).
#
# Env:
#   DECISION             approved or rejected
#   NOTE                 the gate's feedback ({{human_review.feedback}}); empty without one
#   PR_NUMBER, HEAD_SHA  from check-pr-ready
#   ASKED_SIGN_OFF       merge-gate's asked_sign_off: "true" when the gate asked about a withheld
#                        review (#3846). Unset (an older workflow definition) is false
#   ACCEPTED_UNVERIFIED  merge-gate's accepted_unverified: a JSON array of the criteria the fixing
#                        agent couldn't show either way (#4171). Unset or empty is []; any
#                        other value that isn't an array of
#                        strings fails an approval and is ignored on a rejection
#   ASKED_FINDINGS       merge-gate's asked_findings: a JSON array of the findings the gate asked about:
#                        removed or flipped tests (#4301), and with `kind: "accepted_finding"`
#                        those accepted before their code changed (#4520). Read as
#                        ACCEPTED_UNVERIFIED is
#   ASKED_NEEDS_PERSON   merge-gate's asked_needs_person: a JSON array of the entries an agent says
#                        need a person that the gate showed (#4785), read as ACCEPTED_UNVERIFIED is
#                        (an array of objects)
#   WORKFLOW_RUN_ID      names the run in the comment's hidden marker
#   TRUSTED_REVIEW_BOTS  bot logins whose earlier comment counts as already posted
#   DRY_RUN              "true" prints the comment instead of posting it
#
# approved: the comment must be posted before the merge, so a failed post fails the run, and a
# resume tries again. rejected: the run always ends as a refusal whose reason is the note (the
# milestone queue parks the item with it), so a failed post is only a warning on stderr.
# An approval emits signed_off_sha: HEAD_SHA when the gate asked about a withheld review, and
# empty otherwise, since a person who only checked a criterion didn't sign off the pipeline change.
# check-pr-ready.sh and squash-merge.sh need it to let such a PR through. An approval's comment
# lists each criterion accepted unverified, with the head it was accepted for, so the PR records
# it before the merge. It lists the accepted findings in the same way (#4301), the tests apart from the others, and emits
# accepted_findings_sha: HEAD_SHA when the gate asked about them, else empty. record-prepared.sh
# needs it. Once the comment is on the PR it also emits the acceptance_recorded marker, without
# which `conductor pipeline review-acceptance` doesn't count the approval as recorded.
# An approval also emits accepted_tests (#4381), as record-review-acceptance.sh does at
# iterate-pr's review stop: one record per removed or flipped test the asked findings are about,
# from `conductor pipeline accepted-tests --gate-run`. Later reviews of the PR don't ask about
# such a test again while it stays removed or flipped. conductor reads the records from this
# step's row; the comment and the PR body's `## Removed or changed tests` section only show them.
# When the tests can't be listed, the approval counts all the same, with a warning, and the next
# review asks about them again. A rejection, and an approval that asked about no such finding,
# record none.
# An approval's comment lists the entries an agent says need a person that the gate showed (#4785),
# and carries `<!-- conductor:needs-person-approved … -->` with their keys (lib-needs-person.sh):
# needs-person.sh reads it from a trusted comment, so a later commit or merge preparation doesn't
# ask about them again. A rejection records no approval. An entry's command is only shown.
# A finding accepted again holds for later commits while the files it is about stay the same
# (#4520). conductor reads that from the gate's own rows, so it needs no record here.
# A resume re-runs an unfinished step, so the comment carries a marker with the run, the
# decision and the note's checksum, and a trusted comment with the same marker isn't repeated.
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
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-removed-tests.sh
source "$(lib_path lib-removed-tests.sh)"
# shellcheck source=lib-needs-person.sh
source "$(lib_path lib-needs-person.sh)"

# A deliberate refusal ends the run `stopped`: the FLOW_STOP marker must be the last stderr
# line, and the message is flattened to one line (see post-verification.sh, #3747).
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# An error: no marker, so the run shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

DECISION="${DECISION:-}"
case "${DECISION}" in
  approved|rejected) ;;
  *) fail "DECISION must be approved or rejected, got \"${DECISION}\"; nothing was merged" ;;
esac

# A rejection doesn't depend on it, and must end as a refusal with the note.
ASKED_SIGN_OFF="${ASKED_SIGN_OFF-false}"
case "${ASKED_SIGN_OFF}" in
  true|false) ;;
  *) [ "${DECISION}" = "rejected" ] \
       || fail "ASKED_SIGN_OFF must be true or false, got \"${ASKED_SIGN_OFF}\"; nothing was merged" ;;
esac

# The same: a rejection ignores an unreadable list.
ACCEPTED="[]"
if [ -n "${ACCEPTED_UNVERIFIED:-}" ]; then
  if ! ACCEPTED=$(jq -ce 'select(type == "array" and all(.[]; type == "string"))' <<< "${ACCEPTED_UNVERIFIED}" 2>/dev/null); then
    ACCEPTED="[]"
    [ "${DECISION}" = "rejected" ] \
      || fail "could not read the criteria accepted unverified at human_review; nothing was merged"
  fi
fi

FINDINGS="[]"
if [ -n "${ASKED_FINDINGS:-}" ]; then
  if ! FINDINGS=$(jq -ce "${FINDINGS_JQ_DEFS}"'select(type == "array" and all(.[]; type == "object")) | map(finding_key + (if .kind == "accepted_finding" then {kind} else {} end))' <<< "${ASKED_FINDINGS}" 2>/dev/null); then
    FINDINGS="[]"
    [ "${DECISION}" = "rejected" ] \
      || fail "could not read the findings accepted at human_review; nothing was merged"
  fi
fi

NEEDS="[]"
if [ -n "${ASKED_NEEDS_PERSON:-}" ]; then
  if ! NEEDS=$(jq -ce "${NEEDS_PERSON_JQ_DEFS}"'select(type == "array" and all(.[]; type == "object")) | np_clean' <<< "${ASKED_NEEDS_PERSON}" 2>/dev/null); then
    NEEDS="[]"
    [ "${DECISION}" = "rejected" ] \
      || fail "could not read what an agent says needs a person at human_review; nothing was merged"
  fi
fi
NEEDS_MARKER=""
[ "${DECISION}" != "approved" ] || [ "${NEEDS}" = "[]" ] || NEEDS_MARKER=$(needs_person_approved_marker "${NEEDS}")

NOTE="${NOTE:-}"
[[ "${NOTE}" =~ [^[:space:]] ]] || NOTE=""

# The tests an approval accepts for the rest of the PR, and the PR body's section (#4381).
TESTS="[]"
SECTION=""

BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/gate_answer.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT

# post_answer — posts the comment once. On a failure it sets POST_ERROR and returns 1. Called
# in a condition, where `set -e` is off, so each step checks its own status.
POST_ERROR=""
post_answer() {
  local marker owner_repo existing
  [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || { POST_ERROR="no valid PR number"; return 1; }
  [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{7,40}$ ]] || { POST_ERROR="no valid head SHA"; return 1; }
  [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] || { POST_ERROR="no valid workflow run ID"; return 1; }

  marker="<!-- conductor-gate-answer run=${WORKFLOW_RUN_ID} decision=${DECISION} note=$(printf '%s' "${NOTE}" | cksum | cut -d' ' -f1) -->"
  jq -nr --arg marker "${marker}" --arg decision "${DECISION}" --arg sha "${HEAD_SHA}" --arg note "${NOTE}" \
    --arg asked "${ASKED_SIGN_OFF}" --argjson accepted "${ACCEPTED}" --argjson findings "${FINDINGS}" --argjson tests "${TESTS}" \
    --argjson needs "${NEEDS}" --arg needs_marker "${NEEDS_MARKER}" \
    "${CRITERIA_JQ_DEFS}${FINDINGS_JQ_DEFS}${REMOVED_TESTS_JQ_DEFS}${NEEDS_PERSON_JQ_DEFS}"'
    $marker,
    (if $needs_marker == "" then empty else $needs_marker end),
    "## verify-and-merge — \(if $decision == "approved" then "Approved" else "Rejected" end) at the gate",
    "",
    (if $decision == "approved"
     then "A person approved the merge of `\($sha[0:7])`"
       + (if $asked == "true" then ", including its changes to the review pipeline." else "." end)
     else "A person rejected the merge of `\($sha[0:7])`. The PR stays open." end),
    "",
    (if $decision == "approved" and ($accepted | length) > 0 then
       "Accepted unverified at `\($sha[0:7])`: the fixing agent couldn\u0027t show whether "
         + (if ($accepted | length) == 1 then "this criterion holds" else "these criteria hold" end)
         + ", and a person accepted "
         + (if ($accepted | length) == 1 then "it" else "them" end) + " without proof:",
       "",
       ($accepted[] | "- " + crit_line(300)),
       ""
     else empty end),
    ([ $findings[] | select(.kind == "accepted_finding") ] as $again | ($findings - $again) as $gone
     | def listed: [ .[] | "- `" + (.file | crit_line(300) | gsub("`"; "")) + (if .line > 0 then ":\(.line)" else "" end) + "`: "
         + (.message | crit_line(1000)) ] | join("\n") | if length > 15000 then .[0:15000] + "…" else . end;
     if $decision == "approved" and ($findings | length) > 0 then
       (if $gone == [] then empty else
         "Accepted at `\($sha[0:7])`: "
           + (if ($gone | length) == 1 then "this removed or flipped test" else "these removed or flipped tests" end)
           + ", for which nothing cited a decision:",
         "", ($gone | listed), "" end),
       (if $again == [] then empty else
         "Accepted again at `\($sha[0:7])`: "
           + (if ($again | length) == 1 then "this review finding, whose code" else "these review findings, whose code" end)
           + " changed since a person accepted it before. It is not asked about again while its file, and every file it names, stay the same:",
         "", ($again | listed), "" end),
       "This covers the findings above at this commit, and a plain merge of the base into it.",
       "",
       ($tests | accepted_tests_text)
     else empty end),
    (if $needs_marker == "" then empty else
       "Approved as dealt with or able to wait, at `\($sha[0:7])`: what an agent says needs a person. It is not asked about again:",
       "", ($needs | np_lines(np_defused))[], "" end),
    (if $note == "" then "No note was given."
     else "Note:", "",
       # GitHub refuses a body over 65536 characters.
       ((if ($note | length) > 20000 then $note[0:20000] + "…" else $note end)
        | gsub("\r"; "") | gsub("<!--"; "&lt;!--") | split("\n")[] | "> " + .)
     end)
  ' > "${BODY_FILE}" || { POST_ERROR="could not build the comment"; return 1; }

  if [ "${DRY_RUN:-}" = "true" ]; then
    echo "[dry run] would comment on PR #${PR_NUMBER}:"
    cat "${BODY_FILE}"
    return 0
  fi

  owner_repo=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
    || { POST_ERROR="could not resolve the repository"; return 1; }
  # Only a trusted author's comment counts: a look-alike must not suppress the real one.
  existing=$(gh_retry gh api --paginate "repos/${owner_repo}/issues/${PR_NUMBER}/comments" \
    | jq -s --arg marker "${marker}" --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
      [ add // [] | .[] | select((.body // "") | contains($marker)) | select(trusted_author($bots)) ] | length') \
    || { POST_ERROR="could not list the comments of PR #${PR_NUMBER}"; return 1; }
  if [ "${existing}" -gt 0 ]; then
    echo "This answer is already on PR #${PR_NUMBER}; not posting it again." >&2
    return 0
  fi
  check_text_before_post "${owner_repo}" "${BODY_FILE}" \
    || { POST_ERROR="did not post the answer on PR #${PR_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md"; return 1; }
  gh_retry gh pr comment "${PR_NUMBER}" --body-file "${BODY_FILE}" >/dev/null \
    || { POST_ERROR="could not post the answer on PR #${PR_NUMBER}"; return 1; }
}

if [ "${DECISION}" = "rejected" ]; then
  post_answer || echo "warning: ${POST_ERROR}; the rejection is not recorded on the PR" >&2
  if [ -z "${NOTE}" ]; then
    refuse "rejected at human_review (no note)"
  fi
  # The comment has the whole note; the stop reason is one line in lists and notifications.
  refuse "rejected at human_review: $(jq -nr --arg note "${NOTE}" '
    $note | gsub("\\s+"; " ") | gsub("^ | $"; "") | if length > 1000 then .[0:1000] + "…" else . end')"
fi

SIGNED_OFF_SHA=""
if [ "${ASKED_SIGN_OFF}" = "true" ]; then
  [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA to record the sign-off for; nothing was merged"
  SIGNED_OFF_SHA="${HEAD_SHA}"
fi

ACCEPTED_FINDINGS_SHA=""
if [ "${FINDINGS}" != "[]" ]; then
  [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA to record the accepted findings for; nothing was merged"
  ACCEPTED_FINDINGS_SHA="${HEAD_SHA}"
fi

# load_tests — sets TESTS and SECTION. Never fails the step: the person has approved this head, and
# without the records the next review only asks again.
load_tests() {
  local base
  [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ && "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] || return 0 # post_answer fails.
  base=$(gh_retry gh pr view "${PR_NUMBER}" --json baseRefName --jq .baseRefName) || base=""
  if [ -z "${base}" ]; then
    echo "WARNING: could not read the base branch of PR #${PR_NUMBER}; the accepted tests are not recorded, and the next review asks about them again" >&2
  elif load_accepted_tests --gate-run "${WORKFLOW_RUN_ID}" --base "origin/${base}" --patterns-from "origin/${base}"; then
    TESTS=$(jq -c '.new_acceptances' <<< "${ACCEPTED_STATE}")
    SECTION=$(jq -r '.section // ""' <<< "${ACCEPTED_STATE}")
  else
    echo "WARNING: the accepted tests are not recorded, and the next review asks about them again: ${ACCEPTED_ERROR}" >&2
  fi
}
! jq -e 'any(.[]; .kind != "accepted_finding")' >/dev/null <<< "${FINDINGS}" || load_tests

post_answer || fail "${POST_ERROR}; nothing was merged, resume the run to try again"

RECORDED=false
[ -z "${ACCEPTED_FINDINGS_SHA}" ] || [ "${DRY_RUN:-}" = "true" ] || RECORDED=true
CONTEXT="A person approved the merge; the answer is recorded on PR #${PR_NUMBER}."
TEST_COUNT=$(jq 'length' <<< "${TESTS}")
if [ "${RECORDED}" = "true" ] && [ "${TEST_COUNT}" -gt 0 ]; then
  CONTEXT="${CONTEXT} ${TEST_COUNT} removed or flipped test(s) are accepted for the rest of the PR."
  update_removed_tests_body "${PR_NUMBER}" "${SECTION}"
  CONTEXT="${CONTEXT}${BODY_NOTE:+ ${BODY_NOTE}}"
fi
jq -n --arg signed "${SIGNED_OFF_SHA}" --arg findings "${ACCEPTED_FINDINGS_SHA}" --argjson recorded "${RECORDED}" \
  --argjson tests "${TESTS}" --arg context "${CONTEXT}" '
  {markers: (["answer_recorded"] + (if $recorded then ["acceptance_recorded"] else [] end)),
   signed_off_sha: $signed, accepted_findings_sha: $findings, accepted_tests: $tests, context: $context}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

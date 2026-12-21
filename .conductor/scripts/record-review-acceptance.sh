#!/usr/bin/env bash
# record-review-acceptance.sh — posts a person's approval of iterate-pr's review stop or pushback
# gate on the PR: who accepted which findings at which commit, with the note (#3853, #3865).
#
# Runs in iterate-pr after the human_approval gate, unless it was rejected, and after an approved
# human_review gate (a rejection of that one ends the run). The acceptance is the
# gate's own row in conductor's database, which `conductor pipeline review-acceptance` reads;
# the comment only shows it. Nothing reads the comment as proof, so a forged one has no effect.
#
# Env:
#   WORKFLOW_RUN_ID      the iterate-pr run whose gate was answered
#   TRUSTED_REVIEW_BOTS  bot logins whose earlier comment counts as already posted
#   DRY_RUN              "true" prints the comment instead of posting it
#
# The queue runner and check-pr-ready.sh act on an acceptance only once this step completed with
# the acceptance_recorded marker, so a failed post fails the run, and a resume tries again. The
# comment carries a marker with the gate's ID so that a resume doesn't post it twice.
# An approval that can't be an acceptance (an incomplete review, no known commit) or a conductor
# without the subcommand: nothing is posted, the step completes without the marker and its
# context says why.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

fail() { printf 'record-review-acceptance: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

emit() { # MARKERS_JSON CONTEXT
  jq -cn --argjson markers "$1" --arg context "$2" '{markers: $markers, context: $context}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

[[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] || fail "no valid workflow run ID"

if ! pipeline_conductor pipeline review-acceptance --gate-run "${WORKFLOW_RUN_ID}"; then
  if pipeline_conductor_unavailable; then
    echo "warning: ${PC_CMD_TEXT} has no \`pipeline review-acceptance\` (conductor 0.31.0 or later); the approval is not recorded" >&2
    emit '[]' "The approval only ends the loop: this conductor can't read an acceptance (it needs 0.31.0 or later), so the PR will not merge on it."
    exit 0
  fi
  fail "could not read the gate's answer: $(printf '%s\n' "${PC_ERR}" | tail -n 1); resume the run to try again"
fi
ACCEPTANCE="${PC_OUT}"
jq -e 'type == "object" and (.accepted | type) == "boolean"' >/dev/null 2>&1 <<< "${ACCEPTANCE}" \
  || fail "unreadable answer from conductor pipeline review-acceptance; resume the run to try again"

if [ "$(jq -r '.accepted' <<< "${ACCEPTANCE}")" != "true" ]; then
  emit '[]' "The approval only ends the loop and the PR will not merge on it: $(jq -r '.reason // ""' <<< "${ACCEPTANCE}")."
  exit 0
fi

PR_NUMBER=$(jq -r '.pr_number' <<< "${ACCEPTANCE}")
GATE_ID=$(jq -r '.gate_step_id' <<< "${ACCEPTANCE}")
COUNT=$(jq -r '.findings | length' <<< "${ACCEPTANCE}")
SHORT_SHA=$(jq -r '.head_sha[0:7]' <<< "${ACCEPTANCE}")
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid PR number in the acceptance"

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || fail "could not resolve the repository"
DELIVERY=$(review_delivery) || fail "could not read the review delivery setting"
ANCHOR="pullrequestreview-"
[ "${DELIVERY}" = "comment" ] && ANCHOR="issuecomment-"

BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/review_acceptance.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT

# The findings and the note are free text: "<!--" is defused so that neither can plant a
# conductor marker, and both are capped (GitHub refuses a body over 65536 characters).
MARKER="<!-- conductor-review-acceptance gate=${GATE_ID} -->"
jq -r --arg marker "${MARKER}" --arg repo "${OWNER_REPO}" --arg anchor "${ANCHOR}" "${FINDINGS_JQ_DEFS}"'
  def defuse: gsub("\r"; "") | gsub("<!--"; "&lt;!--");
  def cut($n): if length > $n then .[0:$n] + "…" else . end;
  (.findings | length) as $n
  | [ .findings[]
      | "- **\(.reviewer)**" + (if .file == "" then "" else " " + where end)
        + " (\(.severity)): \(.message | oneline | cut(1000))" ] as $lines
  | $marker,
    "## Review findings accepted",
    "",
    "A person accepted \(if $n == 1 then "this finding" else "these \($n) findings" end) at `\(.head_sha[0:7])` "
      + "instead of another review round (answered by `\(.accepted_by | gsub("`"; "") | defuse)`, \(.accepted_at)).",
    "",
    ($lines | join("\n") | cut(35000) | defuse),
    "",
    (if (.review_id | test("^[0-9]+$"))
     then "From [this review](https://github.com/\($repo)/pull/\(.pr_number)#\($anchor)\(.review_id)). " else "" end)
      + "This covers the findings above at this commit, and a plain merge of the base into it. New commits need a review, "
      + "and CI, the acceptance criteria and a sign-off for a review pipeline change are still checked before the merge.",
    "",
    (if ((.note // "") | oneline) == "" then "No note was given."
     else "Note:", "", (.note | cut(20000) | defuse | split("\n")[] | "> " + .) end)
' <<< "${ACCEPTANCE}" > "${BODY_FILE}" || fail "could not build the comment"

if [ "${DRY_RUN:-}" = "true" ]; then
  echo "[dry run] would comment on PR #${PR_NUMBER}:"
  cat "${BODY_FILE}"
  emit '[]' "Dry run: the acceptance was not posted."
  exit 0
fi

# Only a trusted author's comment counts as posted: a look-alike must not suppress the real one.
EXISTING=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments" \
  | jq -s --arg marker "${MARKER}" --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
    [ add // [] | .[] | select((.body // "") | contains($marker)) | select(trusted_author($bots)) ] | length') \
  || fail "could not list the comments of PR #${PR_NUMBER}; resume the run to try again"
if [ "${EXISTING}" -gt 0 ]; then
  echo "This acceptance is already on PR #${PR_NUMBER}; not posting it again." >&2
else
  check_text_before_post "${OWNER_REPO}" "${BODY_FILE}" \
    || fail "did not post the acceptance on PR #${PR_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}); reword it (docs/private-names.md) and resume the run"
  gh_retry gh pr comment "${PR_NUMBER}" --body-file "${BODY_FILE}" >/dev/null \
    || fail "could not post the acceptance on PR #${PR_NUMBER}; resume the run to try again"
fi

emit '["acceptance_recorded"]' "A person accepted ${COUNT} blocking finding(s) at ${SHORT_SHA}; the acceptance is recorded on PR #${PR_NUMBER}."

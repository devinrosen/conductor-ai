#!/usr/bin/env bash
# needs-person.sh — what an agent says needs a person and nobody has approved yet (#4785), for
# prepare-merge's merge-gate.
#
# The PR body's `## Needs a person` section carries the entries of every change report of the PR
# (pr-body.sh, update-pr-smokes.sh) in its `<!-- conductor:needs-person … -->` marker. An approval
# at the merge gate records the entries it showed in its comment (record-gate-answer.sh), as a
# `<!-- conductor:needs-person-approved … -->` marker. This step reads both from the PR and emits
# the entries no trusted comment approved (lib-trusted-review.sh: a member's, or a bot's of
# TRUSTED_REVIEW_BOTS). An entry is matched by its `what` (lib-needs-person.sh's key), not by a
# commit, so a later commit or a second merge preparation doesn't ask about it again, and a new
# `what` is asked about. merge-gate.sh, which is pure, reads this step's output from
# PRIOR_CONTEXTS. Nothing here runs an entry's command.
#
# Env: PR_NUMBER, TRUSTED_REVIEW_BOTS, DRY_RUN ("true" reads nothing and emits no entry).
# Emits needs_person (the open entries, a JSON array in a string, "[]" without any),
# needs_person_pr (the PR) and context. Fails closed: a PR or comments that can't be read, or a
# marker that can't be decoded, fails the run, which never merges without a gate it may need.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)" || exit 1
# shellcheck source=lib-needs-person.sh
source "$(lib_path lib-needs-person.sh)" || exit 1

# An error, not a refusal: no FLOW_STOP marker, so the run shows as failed.
fail() { printf 'needs-person: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

# emit ENTRIES CONTEXT
emit() {
  jq -cn --arg entries "$1" --arg pr "${PR_NUMBER:-}" --arg context "$2" \
    '{markers: [], needs_person: $entries, needs_person_pr: $pr, context: $context}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${DRY_RUN:-}" = "true" ]; then
  emit "[]" "Dry run: the PR isn't read for what an agent says needs a person."
  exit 0
fi
[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number; nothing was merged"

body=$(gh_retry gh pr view "${PR_NUMBER}" --json body --jq .body) \
  || fail "could not read the body of PR #${PR_NUMBER}; nothing was merged"
entries=$(needs_person_from_body <<< "${body}") \
  || fail "could not read the ## Needs a person record in the body of PR #${PR_NUMBER}; nothing was merged"
if [ "${entries}" = "[]" ]; then
  emit "[]" "No agent says something of PR #${PR_NUMBER} needs a person."
  exit 0
fi

owner_repo=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "could not resolve the repository; nothing was merged"
comments=$(gh_retry gh api --paginate "repos/${owner_repo}/issues/${PR_NUMBER}/comments") \
  || fail "could not list the comments of PR #${PR_NUMBER}; nothing was merged"
# Only a trusted author's approval counts: anyone may write the marker in a comment.
open=$(jq -cs --argjson entries "${entries}" --arg bots "${TRUSTED_REVIEW_BOTS:-}" \
  "$(trusted_author_jq)${NEEDS_PERSON_JQ_DEFS}"'
  [ add // [] | .[] | objects | select(trusted_author($bots)) | .body | np_approved_keys[] ] as $ok
  | [ $entries[] | select((.what | np_key) as $k | any($ok[]; . == $k) | not) ]' <<< "${comments}") \
  || fail "could not read the comments of PR #${PR_NUMBER}; nothing was merged"

total=$(jq 'length' <<< "${entries}")
count=$(jq 'length' <<< "${open}")
if [ "${count}" -eq 0 ]; then
  emit "[]" "A person approved each of the ${total} entries an agent says need a person on PR #${PR_NUMBER}."
else
  emit "${open}" "${count} of the ${total} entries an agent says need a person on PR #${PR_NUMBER} are not approved yet."
fi

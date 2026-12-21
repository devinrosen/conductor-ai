#!/usr/bin/env bash
# update-pr-summary.sh — write refresh-summary's result into the PR body (#3471).
# Env vars: PRIOR_OUTPUT (refresh-summary's structured output), PR_NUMBER, HEAD_SHA,
# DRY_RUN (print the new body instead of editing the PR).
#
# When `changed` is true the `## Summary` section is replaced by the rewrite. Either way the
# trailing `<!-- conductor-summary-head: SHA -->` marker is set to HEAD_SHA, so a re-run at
# this head skips the agent. squash-merge re-reads the body, so the commit and the PR
# agree. Fails closed: unreadable output, a moved head or a failed edit exits 1, because
# merging then would squash a message the PR body doesn't show.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

# A deliberate refusal: the PR is left as it is. The `FLOW_STOP:` marker (as the last stderr
# line, with a non-zero exit) makes the engine end the run `stopped`, with this reason, instead
# of failed (#3747; older conductors read the `conductor-stop:` form). Both helpers
# flatten their message to one line, so embedded command output can neither push the marker off
# the last line nor put a line of its own that starts with it.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# An error (a failed gh/git call, a bad input): no marker, so the run still shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{7,40}$ ]] || fail "no valid head SHA"
DRY_RUN="${DRY_RUN:-}"
case "${DRY_RUN}" in *"{{"*) DRY_RUN='' ;; esac

echo "${PRIOR_OUTPUT:-}" | jq -e '(.changed | type) == "boolean"' >/dev/null 2>&1 \
  || fail "refresh-summary output unreadable (no boolean changed)"
CHANGED=$(echo "${PRIOR_OUTPUT}" | jq -r '.changed')
NEW_SUMMARY=$(echo "${PRIOR_OUTPUT}" | jq -r '.summary // ""' | tr -d '\r')
if [ "${CHANGED}" = "true" ]; then
  grep -q '[^[:space:]]' <<< "${NEW_SUMMARY}" || fail "refresh-summary rewrote the Summary to nothing"
  # A heading or comment in the text would break the section or the marker.
  NEW_SUMMARY=$(printf '%s\n' "${NEW_SUMMARY}" | sed -e '/^## Summary[[:space:]]*$/d' -e 's/<!--.*-->//g' | sed -e '/./,$!d')
fi
REASON=$(echo "${PRIOR_OUTPUT}" | jq -r '.reason // ""' | tr '\n' ' ')

[ "$(git rev-parse HEAD)" = "${HEAD_SHA}" ] || refuse "the branch head moved; re-run verify-and-merge"

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) \
  || fail "could not resolve the repository"
PR=$(gh_retry gh pr view "${PR_NUMBER}" --repo "${OWNER_REPO}" --json body) \
  || fail "could not read PR #${PR_NUMBER}"
BODY=$(echo "${PR}" | jq -r '.body // ""' | tr -d '\r')

if [ "${CHANGED}" = "true" ]; then
  BODY=$(SUMMARY_TEXT="${NEW_SUMMARY}" awk '
    BEGIN { new = ENVIRON["SUMMARY_TEXT"] }
    /^## Summary[[:space:]]*$/ { print; print ""; print new; print ""; skip = 1; found = 1; next }
    skip && /^## / { skip = 0 }
    !skip { print }
    END { if (!found) exit 3 }' <<< "${BODY}") \
    || fail "PR #${PR_NUMBER} has no ## Summary section to rewrite"
fi

# Drop every existing marker line, then append the one for this head.
BODY=$(printf '%s\n' "${BODY}" | grep -v '^<!-- conductor-summary-head: [0-9a-f]* -->[[:space:]]*$' || true)
BODY=$(printf '%s\n' "${BODY}" | cat -s)
BODY=$(printf '%s\n' "${BODY}" | awk 'NF { last = NR } { l[NR] = $0 } END { for (i = 1; i <= last; i++) print l[i] }')
NEW_BODY=$(printf '%s\n\n<!-- conductor-summary-head: %s -->' "${BODY}" "${HEAD_SHA}")

emit() {
  jq -cn --arg context "$1" '{markers: [], context: $context}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${CHANGED}" = "true" ]; then
  MSG="Summary rewritten: ${REASON}"
else
  MSG="Summary still matches the diff."
fi

if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would set the body of PR #${PR_NUMBER} to:"
  printf '%s\n' "${NEW_BODY}"
  emit "[dry run] ${MSG}"
  exit 0
fi

BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/pr_summary_body.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT
printf '%s\n' "${NEW_BODY}" > "${BODY_FILE}"
check_text_before_post "${OWNER_REPO}" "${BODY_FILE}" \
  || refuse "the rewritten PR description names a private registered repo (${CHECK_TEXT_MATCHES}); reword it (docs/private-names.md) and re-run verify-and-merge"
gh_retry gh pr edit "${PR_NUMBER}" --repo "${OWNER_REPO}" --body-file "${BODY_FILE}" >/dev/null \
  || fail "could not update the body of PR #${PR_NUMBER}; nothing was merged"
emit "${MSG}"

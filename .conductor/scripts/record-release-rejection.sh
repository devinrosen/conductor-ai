#!/usr/bin/env bash
# record-release-rejection.sh — the `release` workflow's step after a rejection at its gate
# (#3842): posts the person's note on the release PR, leaves the PR open and stops the run with
# the note as the reason. Nothing is merged.
#
# The comment carries a hidden marker with the run and the note's checksum, so a resume doesn't
# post it twice. A failed post is only a warning: the run must still stop with the note.
#
# Env: NOTE ({{human_review.feedback}}), PR_NUMBER, REPO (owner/name), HEAD_SHA (the head the
#      answer was for), WORKFLOW_RUN_ID, DRY_RUN ("true" prints the comment instead).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
NOTE="${NOTE:-}"
[ "${NOTE}" = '{{human_review.feedback}}' ] && NOTE=""
[[ "${NOTE}" =~ [^[:space:]] ]] || NOTE=""
PR_NUMBER=$(clean PR_NUMBER)
REPO=$(clean REPO)
HEAD_SHA=$(clean HEAD_SHA)
WORKFLOW_RUN_ID=$(clean WORKFLOW_RUN_ID)
DRY_RUN=$(clean DRY_RUN)

REASON="release rejected at the gate${NOTE:+: ${NOTE}}; the PR stays open"
stop() {
  printf 'FLOW_STOP: %s\n' "$(release_flat "${REASON}")" >&2
  exit 1
}

if ! [[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || ! [[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]]; then
  echo "Warning: no release PR to post the note on." >&2
  stop
fi

MARKER="<!-- conductor-release-gate run=${WORKFLOW_RUN_ID:-none} note=$(printf '%s' "${NOTE}" | cksum | cut -d' ' -f1) -->"
BODY=$(printf '%s\n## Release: rejected at the gate\n\nA person rejected the merge of `%s`. The PR stays open.\n' \
  "${MARKER}" "${HEAD_SHA:0:7}")
if [ -n "${NOTE}" ]; then
  BODY="${BODY}

${NOTE}"
fi

if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would comment on PR #${PR_NUMBER}:" >&2
  printf '%s\n' "${BODY}" >&2
  stop
fi

if COMMENTS=$(gh_retry gh api --paginate "repos/${REPO}/issues/${PR_NUMBER}/comments") \
   && [ "$(jq -s --arg m "${MARKER}" '[ add // [] | .[] | select((.body // "") | contains($m)) ] | length' <<< "${COMMENTS}" 2>/dev/null)" != "0" ]; then
  echo "The rejection is already posted on PR #${PR_NUMBER}." >&2
else
  BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/release_reject.XXXXXX")
  printf '%s\n' "${BODY}" > "${BODY_FILE}"
  if ! check_text_before_post "${REPO}" "${BODY_FILE}"; then
    echo "Warning: did not post the rejection on PR #${PR_NUMBER}: it names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md" >&2
  else
    gh_retry gh pr comment "${PR_NUMBER}" --repo "${REPO}" --body-file "${BODY_FILE}" >/dev/null \
      || echo "Warning: could not post the rejection on PR #${PR_NUMBER}." >&2
  fi
  rm -f "${BODY_FILE}"
fi
stop

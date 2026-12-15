#!/usr/bin/env bash
# release-test-smokes.sh — conductor-ai's release-test-smokes step (hook-release-test, #3842):
# dry-run smokes of ticket-to-pr, iterate-pr, review-pr and verify-and-merge, and of the workflows
# that call them, with the release branch's build. It hands those paths to smoke-workflows.sh,
# which runs through lib-branch-home.sh, so a release that adds a migration smokes against a copy
# of the home and never migrates the real database. The context lists each smoke and its run ID.
# Not in the pipeline base.
#
# Env: DRY_RUN ("true" runs nothing).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"

emit() { # CONTEXT
  jq -n --arg c "$1" '{markers: [], context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}
if [ "${DRY_RUN:-}" = "true" ]; then
  emit "[dry run] the smokes did not run."
  exit 0
fi

SMOKE_SCRIPT=$(lib_path smoke-workflows.sh) || exit 1
ERR=$(mktemp "${TMPDIR:-/tmp}/release_smokes.XXXXXX")
trap 'rm -f "${ERR}"' EXIT
OUT=$(printf '%s\n' .conductor/workflows/ticket-to-pr.wf .conductor/workflows/iterate-pr.wf \
  .conductor/workflows/review-pr.wf .conductor/workflows/verify-and-merge.wf \
  | bash "${SMOKE_SCRIPT}" 2>"${ERR}")
RC=$?
if ! jq -e '(.smokes | type) == "array"' >/dev/null 2>&1 <<< "${OUT}"; then
  tail -n 20 "${ERR}" >&2
  echo "release: the smokes did not run (exit ${RC})" >&2
  exit 1
fi
SUMMARY=$(jq -r '[ .smokes[] | "`\(.workflow)` \(.status)\(if (.run_id // "") != "" then " \(.run_id)" else "" end)" ] | join(", ")' <<< "${OUT}")
DB_NOTE=$(jq -r '[ .smokes[] | .db_note // empty ] | first // ""' <<< "${OUT}")
LINE="Smokes with the branch build: ${SUMMARY}."
[ -z "${DB_NOTE}" ] || LINE="${LINE} ${DB_NOTE}"
if [ "${RC}" -ne 0 ] || jq -e 'any(.smokes[]; .status == "fail")' >/dev/null <<< "${OUT}"; then
  jq -r '.smokes[] | select(.status == "fail") | "\(.workflow): \(.detail)"' <<< "${OUT}" >&2
  echo "release: a smoke failed: ${SUMMARY}" >&2
  exit 1
fi
emit "${LINE}"

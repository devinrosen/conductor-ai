#!/usr/bin/env bash
# release-test-smokes.sh — conductor-ai's release-test-smokes step (hook-release-test, #3842):
# dry-run smokes of ticket-to-pr, iterate-pr, review-pr and verify-and-merge, and of the workflows
# that call them, with the release branch's build. It hands those paths to smoke-workflows.sh,
# which runs through lib-branch-home.sh, so a release that adds a migration smokes against a copy
# of the home and never migrates the real database. The context lists each smoke and its run ID,
# and each skip with its reason: "`resolve-base-conflict` skip (no value for required input …)".
# Not in the pipeline base.
#
# The ticket (#3966): ticket-to-pr and quick-fix-pr require ticket_id, which the CLI fills from
# the worktree's linked ticket. The release worktree has none, so when TICKET_ID is empty this
# script reads the repo's oldest open synced ticket (lowest issue number) from the real database,
# read-only (sqlite3 -readonly, at lib-branch-home.sh's real_db_path), and passes its ULID to every
# smoke as SMOKE_INPUTS="ticket_id=<ULID>". A dry run stops at the first agent step, so nothing is
# written to the issue. With no open synced ticket (or a database it can't read) nothing is passed;
# the smokes that need ticket_id skip, and their reason says why. A worktree with a linked ticket
# (TICKET_ID set) passes nothing, so its smokes use its own ticket.
#
# Env: DRY_RUN ("true" runs nothing), TICKET_ID (the worktree's linked ticket, may be empty),
# REPO_ID (the repo's ULID), REPO_NAME (its slug: the fallback when REPO_ID didn't render, and the
# name in the skip reason), RELEASE_SMOKE_SCRIPT (tests: the smoke script to run instead of
# smoke-workflows.sh). A value still holding an unrendered "{{…}}" counts as empty.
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

# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1

clean() { # VALUE — empty when it still holds an unrendered {{…}}
  case "$1" in *"{{"*) printf '' ;; *) printf '%s' "$1" ;; esac
}
is_ulid() { [[ "$1" =~ ^[0-9A-HJKMNP-TV-Z]{26}$ ]]; }

TICKET_ID=$(clean "${TICKET_ID:-}")
REPO_ID=$(clean "${REPO_ID:-}")
REPO_NAME=$(clean "${REPO_NAME:-}")
REPO_LABEL="${REPO_NAME:-the repo}"

CHOSEN_ID=""
CHOSEN_NUM=""
NO_TICKET_REASON=""

# choose_ticket — sets CHOSEN_ID and CHOSEN_NUM to the repo's oldest open synced ticket, or
# NO_TICKET_REASON and returns 1.
choose_ticket() {
  local db repo out
  db=$(real_db_path)
  if ! command -v sqlite3 > /dev/null 2>&1; then
    NO_TICKET_REASON="sqlite3 is not installed, so no open synced issue of ${REPO_LABEL} could be chosen"
    return 1
  fi
  if [ ! -e "${db}" ]; then
    NO_TICKET_REASON="no conductor database at ${db} to choose an open synced issue of ${REPO_LABEL} from"
    return 1
  fi
  repo="${REPO_ID}"
  if ! is_ulid "${repo}" && [[ "${REPO_NAME}" =~ ^[A-Za-z0-9._-]+$ ]]; then
    repo=$(sqlite3 -readonly "${db}" "SELECT id FROM repos WHERE slug = '${REPO_NAME}' LIMIT 1" 2>/dev/null)
  fi
  if ! is_ulid "${repo}"; then
    NO_TICKET_REASON="the repo's id is unknown (REPO_ID '${REPO_ID}'), so no open synced issue could be chosen"
    return 1
  fi
  if ! out=$(sqlite3 -readonly -separator '|' "${db}" \
      "SELECT id, source_id FROM tickets WHERE repo_id = '${repo}' AND state = 'open'
       ORDER BY CAST(source_id AS INTEGER) ASC, source_id ASC LIMIT 1" 2>&1); then
    NO_TICKET_REASON="the conductor database could not be read for an open synced issue: $(printf '%s\n' "${out}" | head -n 1)"
    return 1
  fi
  if [ -z "${out}" ]; then
    NO_TICKET_REASON="${REPO_LABEL} has no open synced issue to smoke with"
    return 1
  fi
  CHOSEN_ID="${out%%|*}"
  CHOSEN_NUM="${out#*|}"
  if ! is_ulid "${CHOSEN_ID}"; then
    NO_TICKET_REASON="the oldest open synced issue of ${REPO_LABEL} has no usable id ('${CHOSEN_ID}')"
    CHOSEN_ID=""
    CHOSEN_NUM=""
    return 1
  fi
  return 0
}

if [ -z "${TICKET_ID}" ] && choose_ticket; then
  export SMOKE_INPUTS="ticket_id=${CHOSEN_ID}"
else
  unset SMOKE_INPUTS
fi

SMOKE_SCRIPT="${RELEASE_SMOKE_SCRIPT:-}"
[ -n "${SMOKE_SCRIPT}" ] || SMOKE_SCRIPT=$(lib_path smoke-workflows.sh) || exit 1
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
# No ticket could be chosen: say why on each skip that wanted ticket_id.
if [ -n "${NO_TICKET_REASON}" ]; then
  OUT=$(jq -c --arg r "${NO_TICKET_REASON}" \
    '.smokes |= map(if .status == "skip" and ((.detail // "") | test("ticket_id")) then .detail = "\(.detail): \($r)" else . end)' \
    <<< "${OUT}")
fi
SUMMARY=$(jq -r '
  def flat: tostring | gsub("[\\r\\n\\t]+"; " ") | if length > 150 then .[:150] + "…" else . end;
  [ .smokes[]
    | "`\(.workflow)` \(.status)"
      + (if (.run_id // "") != "" then " \(.run_id)" else "" end)
      + (if .status == "skip" and (.detail // "") != "" then " (\(.detail | flat))" else "" end) ]
  | join(", ")' <<< "${OUT}")
DB_NOTE=$(jq -r '[ .smokes[] | .db_note // empty ] | first // ""' <<< "${OUT}")
LINE="Smokes with the branch build: ${SUMMARY}."
[ -z "${CHOSEN_NUM}" ] || LINE="${LINE} Ticket smokes used #${CHOSEN_NUM}, the oldest open synced issue."
[ -z "${DB_NOTE}" ] || LINE="${LINE} ${DB_NOTE}"
if [ "${RC}" -ne 0 ] || jq -e 'any(.smokes[]; .status == "fail")' >/dev/null <<< "${OUT}"; then
  jq -r '.smokes[] | select(.status == "fail") | "\(.workflow): \(.detail)"' <<< "${OUT}" >&2
  echo "release: a smoke failed: ${SUMMARY}" >&2
  exit 1
fi
emit "${LINE}"

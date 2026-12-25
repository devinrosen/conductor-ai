#!/usr/bin/env bash
# detect-removed-tests.sh — list the tests a PR removes, renames, moves or flips (#3986).
#
# Runs as review-pr's detect-removed-tests step. Never name it review-*: aggregate-reviews.sh
# counts every review-* step as a reviewer. Always the whole PR diff (origin/BASE_BRANCH...HEAD),
# whatever the review's scope: the list is a property of the PR, and a removal made in an earlier
# commit still needs its cited decision on an incremental round.
#
# The listing is `conductor pipeline removed-tests` (conductor-core's pipeline::removed_tests,
# conductor 0.34.0 or later): the test names in each changed file at the merge base and at HEAD,
# with the `[[test_pattern]]` entries of the BASE branch's .conductor/verify.toml (never the PR's,
# so a PR can't hide its own removals). A test removed with no similar new name is removed; a
# similar new name in the same file is a rename, flipped when the names suggest the opposite
# expectation; the same name in another file is moved.
#
# A test a person already accepted on this PR (#4312) stays in the list, under its own heading, so
# the reviewer raises nothing about it. The acceptances recorded so far come from `conductor
# pipeline accepted-tests` (conductor 0.44.0 or later); this round's replies are read later, by
# accepted-tests.sh. The aggregator decides, not the reviewer.
#
# Env: BASE_BRANCH (from resolve-pr-base), PR_NUMBER, TICKET_SOURCE_ID (the ticket the PR
# implements, "" or a placeholder for none), WORKFLOW_RUN_ID (this run, whose repo is searched for
# acceptances; without it none are looked up), DRY_RUN ("true": don't edit the PR body).
#
# Exports, always all of them (exported variables persist across iterate-pr's loop iterations):
#   removed_tests        markdown for the Test Coverage reviewer ({{removed_tests}}): the ticket,
#                        then the Removed, Flipped, Accepted, Renamed and Moved lists; "None."
#                        when empty, or a note saying why no list could be made
#   removed_tests_count  the number of removed and flipped tests that need a cited decision
#                        (not the accepted ones), as a string; "0" when no list could be made
#   removed_tests_listed "true" when a complete list was made; "false" when none was, or the
#                        base's [[test_pattern]] entries were not used. review-state sets a
#                        previous sign-off finding aside only on "true"
#   marker has_removed_tests when that count is above 0
#
# PR body: unless DRY_RUN is "true" or there is no PR number, the `## Removed or changed tests`
# section is put in the body, naming who accepted which test, or taken out when the list is empty
# (update_removed_tests_body, lib-removed-tests.sh). The body is edited only when it changes.
#
# Never fails the review: an older conductor (no `pipeline removed-tests`), a git error or a gh
# error exports a note and leaves the body alone. pipeline/base.toml's min_conductor is the guard
# against an older conductor.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)" || exit 1
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)" || exit 1
# shellcheck source=lib-removed-tests.sh
source "$(lib_path lib-removed-tests.sh)" || exit 1

emit() { # MARKERS_JSON CONTEXT REMOVED_TESTS COUNT LISTED
  jq -cn --argjson markers "$1" --arg context "$2" --arg list "$3" --arg count "$4" --arg listed "$5" \
    '{markers: $markers, context: $context, removed_tests: $list, removed_tests_count: $count,
      removed_tests_listed: $listed}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# note WHY — no list could be made: tell the reviewer to fall back to its weakened-test rule.
note() {
  local text="No list: ${1}. Apply the weakened-test rule to the diff by hand: a deleted test or one rewritten to assert the opposite still needs a cited decision."
  echo "WARNING: detect-removed-tests: $1" >&2
  emit '[]' "Could not list the removed or changed tests: $1" "${text}" "0" "false"
  exit 0
}

BASE="${BASE_BRANCH:-}"
if [ -z "${BASE}" ] || [[ "${BASE}" == *"{{"* ]]; then
  note "BASE_BRANCH is not set (the workflow must run resolve-pr-base first)"
fi

TICKET="${TICKET_SOURCE_ID:-}"
[[ "${TICKET}" == *"{{"* ]] && TICKET=""
if [ -z "${TICKET}" ]; then
  TICKET_LINE="Ticket: none"
elif [[ "${TICKET}" =~ ^[0-9]+$ ]]; then
  TICKET_LINE="Ticket: #${TICKET}"
else
  TICKET_LINE="Ticket: ${TICKET}"
fi

if ! pipeline_conductor pipeline removed-tests --base "origin/${BASE}" \
     --patterns-from "origin/${BASE}" --format json; then
  if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
    note "could not create a temp file"
  elif pipeline_conductor_unavailable; then
    note "\`${PC_CMD_TEXT}\` has no \`pipeline removed-tests\` (conductor older than 0.34.0; run ./install-cli.sh)"
  else
    note "\`${PC_CMD_TEXT} pipeline removed-tests\` failed (exit ${PC_RC}): $(printf '%s' "${PC_ERR}" | tail -n 3 | tr '\n' ' ')"
  fi
fi
REPORT="${PC_OUT}"
if ! jq -e 'type == "object" and (.removed | type) == "array"' >/dev/null 2>&1 <<< "${REPORT}"; then
  note "\`${PC_CMD_TEXT} pipeline removed-tests\` printed no readable list"
fi

COUNT=$(jq -r '(.removed | length) + (.flipped | length)' <<< "${REPORT}")
TOTAL=$(jq -r '[.removed, .flipped, .renamed, .moved][] | length' <<< "${REPORT}" | awk '{s += $1} END {print s + 0}')
CONFIG_ERROR=$(jq -r '.config_error // ""' <<< "${REPORT}")
SECTION=$(jq -r '.section // ""' <<< "${REPORT}")

PR="${PR_NUMBER:-}"
[[ "${PR}" == *"{{"* ]] && PR=""

# The tests a person accepted earlier on this PR (#4312).
ACCEPTED="[]"
if [ "${COUNT}" -gt 0 ] && [[ "${PR}" =~ ^[0-9]+$ ]] && [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]]; then
  # Without PRIOR_CONTEXTS: this round's replies aren't read yet. PRIOR_CONTEXTS_FILE is cleared
  # too, or the command would read the history from the file the engine wrote for it (#4413).
  if PRIOR_CONTEXTS="" PRIOR_CONTEXTS_FILE="" load_accepted_tests --for-run "${WORKFLOW_RUN_ID}" --pr "${PR}" --base "origin/${BASE}" \
       --patterns-from "origin/${BASE}"; then
    ACCEPTED=$(jq -c '.accepted_tests' <<< "${ACCEPTED_STATE}")
    COUNT=$(jq -r '.open_tests | length' <<< "${ACCEPTED_STATE}")
    SECTION=$(jq -r '.section // ""' <<< "${ACCEPTED_STATE}")
  else
    echo "WARNING: detect-removed-tests: no accepted tests are known: ${ACCEPTED_ERROR}" >&2
  fi
fi
ACCEPTED_COUNT=$(jq -r '[.[].lines | length] | add // 0' <<< "${ACCEPTED}")

LIST=$(jq -r --arg ticket "${TICKET_LINE}" --argjson accepted "${ACCEPTED}" '
  def is_accepted($kind; $name; $new):
    . as $t | any($accepted[]; .file == $t.file and .kind == $kind and .name == $name and .new_name == $new);
  def lines($title; $items; f): if ($items | length) == 0 then empty else "", $title, ($items[] | f) end;
  if ([.removed, .flipped, .renamed, .moved] | map(length) | add) == 0 then "None."
  else
    $ticket,
    lines("**Removed** (each needs a cited decision):"; [.removed[] | select(is_accepted("removed"; .name; null) | not)];
          "- `\(.file):\(.line)` (line in the base): `\(.name)`"),
    lines("**Flipped** (each needs a cited decision):"; [.flipped[] | select(is_accepted("flipped"; .old_name; .new_name) | not)];
          "- `\(.file):\(.line)`: `\(.old_name)` → `\(.new_name)`"),
    lines("**Accepted by a person** (raise nothing about these):"; $accepted;
          "- `\(.file):\(.lines | map(tostring) | join(", "))`: `\(.name)`"
          + (if .kind == "flipped" then " → `\(.new_name)` (flipped)" else " (removed)" end)),
    lines("**Renamed** (expectation kept, never blocks):"; .renamed;
          "- `\(.file):\(.line)`: `\(.old_name)` → `\(.new_name)`"),
    lines("**Moved** (never blocks):"; .moved;
          "- `\(.name)` from `\(.from_file)` to `\(.to_file)`")
  end' <<< "${REPORT}")
LISTED="true"
if [ -n "${CONFIG_ERROR}" ]; then
  LISTED="false"
  echo "WARNING: the base branch's [[test_pattern]] entries were not used: ${CONFIG_ERROR}" >&2
  LIST="${LIST}

Note: the base branch's \`[[test_pattern]]\` entries were not used (${CONFIG_ERROR}); only the built-in Rust, Swift and JS/TS patterns ran."
fi

MARKERS='[]'
[ "${COUNT}" -gt 0 ] && MARKERS='["has_removed_tests"]'
CONTEXT="${TOTAL} removed or changed test(s) in the PR diff against origin/${BASE}, ${COUNT} removed or flipped."
[ "${ACCEPTED_COUNT}" -eq 0 ] || CONTEXT="${CONTEXT} ${ACCEPTED_COUNT} more were accepted by a person."

# --- the PR body section --------------------------------------------------------------------
if [ "${DRY_RUN:-false}" = "true" ]; then
  CONTEXT="${CONTEXT} Dry run: PR body not updated."
elif ! [[ "${PR}" =~ ^[0-9]+$ ]]; then
  CONTEXT="${CONTEXT} No PR number: PR body not updated."
else
  update_removed_tests_body "${PR}" "${SECTION}"
  CONTEXT="${CONTEXT}${BODY_NOTE:+ ${BODY_NOTE}}"
fi

emit "${MARKERS}" "${CONTEXT}" "${LIST}" "${COUNT}" "${LISTED}"
exit 0

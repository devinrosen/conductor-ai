#!/usr/bin/env bash
# lib-removed-tests.sh — the PR body's `## Removed or changed tests` section (#3986) and the
# tests a person accepted (#4312), for detect-removed-tests.sh, accepted-tests.sh and
# record-review-acceptance.sh. Source it after lib-gh-retry.sh, lib-pipeline-conductor.sh and
# lib-check-text.sh; it defines functions and runs nothing.
#
# load_accepted_tests ARGS...
#   Runs `conductor pipeline accepted-tests ARGS...` and sets ACCEPTED_STATE to its JSON
#   (accepted_tests, open_tests, new_acceptances, section, warnings). Each warning goes to
#   stderr. When the command can't answer (an older conductor, an unreadable database, a git
#   error) it returns 1 with the reason in ACCEPTED_ERROR: nothing counts as accepted, and the
#   tests are asked about again.
#
# update_removed_tests_body PR SECTION
#   Puts SECTION in the body of PR (`conductor pipeline pr-body --section removed-tests
#   --replace-in`), or takes the old one out when SECTION is empty. The body is edited only when
#   it changes. Never fails: BODY_NOTE says what happened ("" when there was nothing to do), and
#   a body left alone because of an error is also a warning on stderr.
# Bash 3.2 compatible.

REMOVED_TESTS_HEADING="## Removed or changed tests"

_removed_tests_last_error() {
  printf '%s' "${PC_ERR}" | tail -n 3 | tr '\n' ' '
}

load_accepted_tests() {
  ACCEPTED_STATE=""
  ACCEPTED_ERROR=""
  if ! pipeline_conductor pipeline accepted-tests "$@"; then
    if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
      ACCEPTED_ERROR="could not create a temp file"
    elif pipeline_conductor_unavailable; then
      ACCEPTED_ERROR="\`${PC_CMD_TEXT}\` has no \`pipeline accepted-tests\` (conductor older than 0.44.0; run ./install-cli.sh)"
    else
      ACCEPTED_ERROR="\`${PC_CMD_TEXT} pipeline accepted-tests\` failed (exit ${PC_RC}): $(_removed_tests_last_error)"
    fi
    return 1
  fi
  if ! jq -e 'type == "object" and all(.accepted_tests, .open_tests, .new_acceptances; type == "array")' \
       >/dev/null 2>&1 <<< "${PC_OUT}"; then
    ACCEPTED_ERROR="\`${PC_CMD_TEXT} pipeline accepted-tests\` printed no readable answer"
    return 1
  fi
  ACCEPTED_STATE="${PC_OUT}"
  jq -r '(.warnings // [])[] | "WARNING: accepted tests: \(.)"' <<< "${ACCEPTED_STATE}" >&2
  return 0
}

_removed_tests_body_failed() { # WHY
  echo "WARNING: $1; PR body not updated" >&2
  BODY_NOTE="PR body not updated: $1."
}

update_removed_tests_body() {
  local pr="$1" section="$2" body dir
  BODY_NOTE=""
  if ! body=$(gh_retry gh pr view "${pr}" --json body --jq .body); then
    _removed_tests_body_failed "could not read the body of PR #${pr}"
    return 0
  fi
  if [ -z "${section}" ] && ! grep -qE "^${REMOVED_TESTS_HEADING}[[:space:]]*$" <<< "${body}"; then
    return 0 # Nothing to list and no section to take out.
  fi
  dir=$(mktemp -d "${TMPDIR:-/tmp}/removed-tests.XXXXXX") || {
    _removed_tests_body_failed "could not create a temp directory"
    return 0
  }
  printf '%s\n' "${body}" > "${dir}/body"
  printf '%s' "${section}" > "${dir}/section"
  if ! pipeline_conductor pipeline pr-body --section removed-tests --replace-in "${dir}/body" \
       --section-file "${dir}/section"; then
    _removed_tests_body_failed "\`${PC_CMD_TEXT} pipeline pr-body --section removed-tests\` failed (exit ${PC_RC}): $(_removed_tests_last_error)"
  elif [ "${PC_OUT}" = "${body}" ]; then
    BODY_NOTE="PR body unchanged."
  else
    printf '%s\n' "${PC_OUT}" > "${dir}/body"
    if ! check_text_before_post "" "${dir}/body"; then
      _removed_tests_body_failed "did not edit the body of PR #${pr}: it names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md"
    elif gh_retry gh pr edit "${pr}" --body-file "${dir}/body" >/dev/null; then
      if [ -n "${section}" ]; then
        BODY_NOTE="Updated the ${REMOVED_TESTS_HEADING} section of PR #${pr}."
      else
        BODY_NOTE="Removed the ${REMOVED_TESTS_HEADING} section from PR #${pr}."
      fi
    else
      _removed_tests_body_failed "could not edit the body of PR #${pr}"
    fi
  fi
  rm -rf "${dir}"
  return 0
}

#!/usr/bin/env bash
# Read a PR's required checks. Source this file after lib-gh-retry.sh:
#   source "$(lib_path lib-pr-checks.sh)"
#
# read_required_checks PR_NUMBER [REPO]
#   REPO (owner/name), when given, is passed as --repo (squash-merge passes it on every
#   gh call, #3414). Sets CHECKS to a JSON array of {name, bucket} and returns 0. gh pr checks exits 1
#   for a failing check and 8 for a pending one, still printing the JSON: that JSON is
#   used whatever the exit code. Only gh's own "no required checks reported" message, or
#   "no checks reported" (a repo with no CI, or a push whose checks aren't registered yet,
#   #3782), means an empty list. CHECKS_EMPTY_REASON says which of the two it was, for the
#   caller's warning; it is only meaningful when CHECKS is empty. Any other failure with no
#   JSON returns 1 with the reason in CHECKS_ERROR.
# Shared by check-pr-ready.sh, wait-for-pr-checks.sh and squash-merge.sh so they can't drift (#3436).

read_required_checks() {
  local pr="$1" repo="${2:-}" err_file rc=0
  local repo_args=()
  [ -z "${repo}" ] || repo_args=(--repo "${repo}")
  CHECKS="[]"
  CHECKS_ERROR=""
  CHECKS_EMPTY_REASON="no required checks reported"
  err_file=$(mktemp "${TMPDIR:-/tmp}/pr_checks_err.XXXXXX")
  CHECKS=$(gh_retry gh pr checks "${pr}" ${repo_args[@]+"${repo_args[@]}"} --required --json name,bucket 2>"${err_file}") || rc=$?
  if ! printf '%s' "${CHECKS}" | jq -e 'type == "array"' >/dev/null 2>&1; then
    CHECKS="[]"
    if [ "${rc}" -ne 0 ] && ! grep -qiE '^no (required )?checks reported' "${err_file}"; then
      CHECKS_ERROR="could not read required checks for PR #${pr} (gh exit ${rc}): $(head -c 300 "${err_file}" | tr '\n' ' ')"
      rm -f "${err_file}"
      return 1
    fi
    if grep -qi '^no checks reported' "${err_file}"; then
      CHECKS_EMPTY_REASON="no checks reported"
    fi
  fi
  rm -f "${err_file}"
  return 0
}

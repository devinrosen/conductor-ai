#!/usr/bin/env bash
# Read a PR's checks. Source this file after lib-gh-retry.sh:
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
#
# read_all_checks PR_NUMBER [REPO]
#   Reads every check, required or not (#4105). Sets ALL_CHECKS to a JSON array of
#   {name, bucket, link} and returns 0, or returns 1 with the reason in ALL_CHECKS_ERROR, by the
#   same rules as read_required_checks, whose variables it leaves alone.
#
# pr_runs_no_ci BASE_BRANCH
#   Returns 0 only when .conductor/pipeline.toml on origin/BASE_BRANCH says that the repo's
#   PRs run no CI (#3812):
#     [ci]
#     pr_checks = false   # default: true
#   The caller then doesn't wait for checks to register. Call it only once the required checks
#   were read and either none are reported, or all have passed and only checks that aren't
#   required would be waited for (the release run's WAIT_ALL_CHECKS, #4105): a required check
#   that is reported always counts. The base branch is fetched and is
#   the only place read, never the worktree or the environment, so a PR can't change the setting
#   for its own merge. Anything else returns 1 (wait): no file, no key or true silently, a
#   failed fetch or any other value with a note on stderr.
# Shared by check-pr-ready.sh, wait-for-pr-checks.sh and squash-merge.sh so they can't drift (#3436).

# _read_pr_checks PR_NUMBER REPO LABEL GH_ARGS...
#   The gh call and error handling both readers share. GH_ARGS go to gh pr checks and LABEL
#   names the list in the error. Sets _PR_CHECKS, _PR_CHECKS_ERROR and _PR_CHECKS_NONE (true
#   when gh said "no checks reported"), and returns as read_required_checks does.
_read_pr_checks() {
  local pr="$1" repo="$2" label="$3" err_file rc=0
  shift 3
  local repo_args=()
  [ -z "${repo}" ] || repo_args=(--repo "${repo}")
  _PR_CHECKS="[]"
  _PR_CHECKS_ERROR=""
  _PR_CHECKS_NONE=false
  err_file=$(mktemp "${TMPDIR:-/tmp}/pr_checks_err.XXXXXX")
  _PR_CHECKS=$(gh_retry gh pr checks "${pr}" ${repo_args[@]+"${repo_args[@]}"} "$@" 2>"${err_file}") || rc=$?
  if ! printf '%s' "${_PR_CHECKS}" | jq -e 'type == "array"' >/dev/null 2>&1; then
    _PR_CHECKS="[]"
    if [ "${rc}" -ne 0 ] && ! grep -qiE '^no (required )?checks reported' "${err_file}"; then
      _PR_CHECKS_ERROR="could not read ${label} for PR #${pr} (gh exit ${rc}): $(head -c 300 "${err_file}" | tr '\n' ' ')"
      rm -f "${err_file}"
      return 1
    fi
    if grep -qi '^no checks reported' "${err_file}"; then
      _PR_CHECKS_NONE=true
    fi
  fi
  rm -f "${err_file}"
  return 0
}

read_required_checks() {
  local rc=0
  _read_pr_checks "$1" "${2:-}" "required checks" --required --json name,bucket || rc=$?
  CHECKS="${_PR_CHECKS}"
  CHECKS_ERROR="${_PR_CHECKS_ERROR}"
  CHECKS_EMPTY_REASON="no required checks reported"
  [ "${_PR_CHECKS_NONE}" = false ] || CHECKS_EMPTY_REASON="no checks reported"
  return "${rc}"
}

read_all_checks() {
  local rc=0
  _read_pr_checks "$1" "${2:-}" "all checks" --json name,bucket,link || rc=$?
  ALL_CHECKS="${_PR_CHECKS}"
  ALL_CHECKS_ERROR="${_PR_CHECKS_ERROR}"
  return "${rc}"
}

pr_runs_no_ci() {
  local base="$1" text value err
  [ -n "${base}" ] || return 1
  if ! err=$(git fetch --quiet origin "${base}" 2>&1); then
    echo "Note: could not fetch origin/${base} to read [ci] pr_checks, so waiting for checks as usual: $(printf '%s' "${err}" | tr '\r\n' '  ' | head -c 300)" >&2
    return 1
  fi
  text=$(git show "origin/${base}:.conductor/pipeline.toml" 2>/dev/null) || return 1
  # Prints "=VALUE" for a bare `pr_checks = VALUE` in the [ci] table, nothing without one.
  value=$(awk '
    { line = $0; sub(/\r$/, "", line); sub(/^[ \t]+/, "", line) }
    line ~ /^\[/ { in_ci = (line ~ /^\[[ \t]*ci[ \t]*\][ \t]*(#.*)?$/); next }
    in_ci && line ~ /^pr_checks[ \t]*=/ {
      sub(/^pr_checks[ \t]*=[ \t]*/, "", line); sub(/[ \t]*(#.*)?$/, "", line)
      print "=" line; exit
    }' <<< "${text}") || return 1
  case "${value}" in
    "=false") return 0 ;;
    "" | "=true") return 1 ;;
    *)
      echo "Note: [ci] pr_checks in .conductor/pipeline.toml on origin/${base} must be true or false, got ${value#=}; waiting for checks as usual." >&2
      return 1 ;;
  esac
}

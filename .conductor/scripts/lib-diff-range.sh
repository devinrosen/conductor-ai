#!/usr/bin/env bash
# Shared diff range for review-pr's detect-* steps.
# Source this file: source "$(lib_path lib-diff-range.sh)"

# resolve_diff_range
# Reads BASE_BRANCH (required), SCOPE, SINCE and SCOPE_PATHS (review-pr's scope and since
# inputs, and resolve-scope's scope_paths). Sets DIFF_ARGS (an array for `git diff`),
# DIFF_PATHS (the pathspec, an array, empty for no limit) and DIFF_DESC (a short
# description for the step context).
#
# An incremental review with a usable `since` decides from the commits since
# the last review, the same `git diff <since> HEAD` the reviewers run (#3252).
# Otherwise, including when `since` is missing, unresolved or no longer an
# ancestor of HEAD (rebase, force-push), it falls back to the whole PR.
#
# SCOPE_PATHS is a JSON array of paths that limits an incremental diff, as a re-review
# after a base conflict sets it (scope `resolution`, #4211): only those files are
# reviewed, so the files the base brought in are not. Empty, `[]`, an unfilled {{…}}
# or an unreadable value means no limit. A full diff is never limited.
resolve_diff_range() {
  if [ -z "${BASE_BRANCH:-}" ]; then
    echo "ERROR: BASE_BRANCH env var not set — workflow must run resolve-pr-base first." >&2
    return 1
  fi

  DIFF_PATHS=()
  local scope="${SCOPE:-full}" since="${SINCE:-}"
  if [ "$scope" = "incremental" ] && [ -n "$since" ] && [[ "$since" != *"{{"* ]]; then
    if git merge-base --is-ancestor "$since" HEAD 2>/dev/null; then
      DIFF_ARGS=("$since" HEAD)
      DIFF_DESC="commits since ${since:0:8}"
      _diff_range_paths
      if [ "${#DIFF_PATHS[@]}" -gt 0 ]; then
        DIFF_DESC="commits since ${since:0:8} in ${#DIFF_PATHS[@]} PR file(s)"
      fi
      return 0
    fi
    echo "since ${since:0:8} is not an ancestor of HEAD; using the full PR diff." >&2
  fi

  DIFF_ARGS=("origin/${BASE_BRANCH}...HEAD")
  DIFF_DESC="the PR diff against origin/${BASE_BRANCH}"
}

# _diff_range_paths — fills DIFF_PATHS from SCOPE_PATHS (see resolve_diff_range).
_diff_range_paths() {
  DIFF_PATHS=()
  local raw="${SCOPE_PATHS:-}" path
  [ -n "$raw" ] && [[ "$raw" != *"{{"* ]] || return 0
  if ! printf '%s' "$raw" | jq -e 'type == "array" and all(.[]; type == "string")' >/dev/null 2>&1; then
    echo "SCOPE_PATHS is not a JSON array of paths; not limiting the diff." >&2
    return 0
  fi
  while IFS= read -r -d '' path; do
    [ -n "$path" ] && DIFF_PATHS+=(":(literal)$path")
  done < <(printf '%s' "$raw" | jq -j '.[] | . + "\u0000"')
}

# changed_files_to FILE [git diff option...]
# Writes the NUL-separated names of the files changed in DIFF_ARGS to FILE, limited to
# DIFF_PATHS (after the options, behind `--`).
# A failed diff (for example a missing base ref) must fail the step: reading
# it as an empty list would skip every conditional reviewer without any error.
changed_files_to() {
  if ! git diff "${DIFF_ARGS[@]}" --name-only -z "${@:2}" ${DIFF_PATHS[@]+-- "${DIFF_PATHS[@]}"} > "$1"; then
    echo "ERROR: git diff ${DIFF_ARGS[*]} failed." >&2
    return 1
  fi
}

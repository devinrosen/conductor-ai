#!/usr/bin/env bash
# Retry a gh command when it fails with an error that looks transient.
# Source this file: source "$(lib_path lib-gh-retry.sh)"
#
# gh_retry gh <args...>
#   Runs the command and passes its stdout through. On failure, retries when
#   stderr looks transient: network errors, timeouts, HTTP 5xx, HTTP 429, a rate
#   limit or GitHub's generic GraphQL failure ("Something went wrong while
#   executing your query", #3306). Any other failure (a 422 validation error,
#   a missing PR, a 404) returns at once. The last attempt's stderr is written to stderr and its exit
#   status is returned, so callers still see the real gh error (#3239).
#
#   The wait before the k-th retry is the k-th word of a schedule picked from
#   the error just seen:
#   - a GitHub server error (HTTP 5xx, "No server is currently available",
#     bad gateway, service unavailable, server error): GH_RETRY_5XX_DELAYS,
#     default "2 5 10 20 30 30 30" (up to 8 attempts, 127 s of waiting), so a
#     brief GitHub outage is ridden out (#4265). When the caller set only
#     GH_RETRY_DELAYS, the 5xx schedule is that one too, so a fixture that sets
#     GH_RETRY_DELAYS=0 stays fast.
#   - any other transient error: GH_RETRY_DELAYS, default "2 5 10" (up to 4
#     attempts).
#
#   When it gives up on a transient error, after the last attempt's stderr it
#   writes one fixed line to stderr, which the queue runner looks for in a
#   failed merge step's log to retry the merge itself (#4265):
#     gh-retry: gave up on a transient error after <n> tries (<s>s): <first line of the error>
#   <s> is the sum of the waits. A non-transient error never prints it.
#
# gh_retry_relay_marker FILE
#   Writes the gave-up line from FILE (a gh_retry stderr capture) to stderr, so
#   a script that captures gh_retry's stderr still lets the runner see it.
#
# Only wrap calls that are safe to repeat. A write whose request reached GitHub
# but whose response was lost can land twice when retried; for a conductor
# review that means one extra review, which the next review run dismisses.

# The 5xx schedule falls back to GH_RETRY_DELAYS when the caller set only that
# one. Decide before GH_RETRY_DELAYS gets its default.
if [ -z "${GH_RETRY_5XX_DELAYS:-}" ]; then
  if [ -n "${GH_RETRY_DELAYS+set}" ]; then
    GH_RETRY_5XX_DELAYS="${GH_RETRY_DELAYS:-2 5 10}"
  else
    GH_RETRY_5XX_DELAYS="2 5 10 20 30 30 30"
  fi
fi
GH_RETRY_DELAYS="${GH_RETRY_DELAYS:-2 5 10}"

# The start of the line gh_retry writes when it gives up on a transient error.
# conductor-core's GH_RETRY_GAVE_UP_MARKER matches it.
GH_RETRY_GAVE_UP_MARKER="gh-retry: gave up on a transient error"

# gh_is_transient_error STDERR_TEXT
gh_is_transient_error() {
  grep -qiE \
    'HTTP 5[0-9][0-9]|HTTP 429|rate limit|timed? ?out|timeout|connection (reset|refused)|could not resolve host|no such host|TLS handshake|unexpected EOF|i/o timeout|error connecting to|network is unreachable|temporary failure|server error|bad gateway|service unavailable|no server is currently available|something went wrong while executing your query' <<< "$1"
}

# gh_is_server_error STDERR_TEXT: a GitHub 5xx, which gets the longer schedule.
gh_is_server_error() {
  grep -qiE \
    'HTTP 5[0-9][0-9]|no server is currently available|service unavailable|bad gateway|server error' <<< "$1"
}

# _gh_retry_nth N WORD... prints the N-th word, or nothing when there are fewer.
_gh_retry_nth() {
  local n="$1"
  shift
  [ "$#" -ge "$n" ] || return 0
  shift $((n - 1))
  printf '%s' "$1"
}

gh_retry() {
  local err_file status=0 delay err schedule tries=0 slept=0 transient=0 first
  err_file=$(mktemp "${TMPDIR:-/tmp}/gh_retry_err.XXXXXXXXXX")
  while :; do
    tries=$((tries + 1))
    status=0
    "$@" 2>"$err_file" || status=$?
    if [ "$status" -eq 0 ]; then
      cat "$err_file" >&2
      rm -f "$err_file"
      return 0
    fi
    err=$(cat "$err_file")
    transient=0
    gh_is_transient_error "$err" && transient=1
    [ "$transient" -eq 1 ] || break
    if gh_is_server_error "$err"; then
      schedule="$GH_RETRY_5XX_DELAYS"
    else
      schedule="$GH_RETRY_DELAYS"
    fi
    # shellcheck disable=SC2086 # the schedule is a word list
    delay=$(_gh_retry_nth "$tries" $schedule)
    [ -n "$delay" ] || break
    echo "gh failed with a transient-looking error (exit ${status}); retrying in ${delay}s: ${err}" >&2
    sleep "$delay"
    case "$delay" in
      *[!0-9]*) ;;
      *) slept=$((slept + delay)) ;;
    esac
  done
  cat "$err_file" >&2
  rm -f "$err_file"
  if [ "$transient" -eq 1 ]; then
    first=$(awk 'NF { print; exit }' <<< "$err")
    echo "${GH_RETRY_GAVE_UP_MARKER} after ${tries} tries (${slept}s): ${first}" >&2
  fi
  return "$status"
}

gh_retry_relay_marker() {
  [ -f "$1" ] || return 0
  grep -E "^${GH_RETRY_GAVE_UP_MARKER}" "$1" >&2 || true
}

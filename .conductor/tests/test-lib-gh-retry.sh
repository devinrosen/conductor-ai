#!/usr/bin/env bash
# lib-gh-retry.sh unit cases: the longer schedule for a GitHub 5xx, the shorter one for other
# transient errors, no retry for a 404 or 422, the 5xx schedule's fallback to GH_RETRY_DELAYS,
# and the fixed line it writes to stderr when it gives up on a transient error (#4265).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

MARKER="gh-retry: gave up on a transient error"
UNAVAILABLE="HTTP 503: No server is currently available to service your request"

# new_stub — a gh stub on $D/bin. It answers $D/fail_times calls (default: all) with $D/err on
# stderr and exit 1, then prints `ok`. Each call appends a line to $D/calls.
new_stub() {
  D=$(scratch_dir)
  mkdir -p "$D/bin"
  cat > "$D/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
n=$(wc -l < "$d/calls" | tr -d ' ')
limit=$(cat "$d/fail_times" 2>/dev/null || echo 1000000)
if [ "$n" -le "$limit" ]; then
  cat "$d/err" >&2
  exit 1
fi
echo ok
STUB
  chmod +x "$D/bin/gh"
}

# run_retry [ENV=VAL...] — source the lib in a fresh bash with only the given GH_RETRY_* settings,
# with a `sleep` that logs its argument to $D/slept, and run `gh_retry gh pr view 7`.
run_retry() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(env -u GH_RETRY_DELAYS -u GH_RETRY_5XX_DELAYS PATH="$D/bin:$PATH" GH_STUB_DIR="$D" "$@" \
    bash -c 'source "$1"; sleep() { echo "$1" >> "$GH_STUB_DIR/slept"; }; gh_retry gh pr view 7' \
    _ "$SCRIPTS/lib-gh-retry.sh" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

calls() { wc -l < "$D/calls" | tr -d ' '; }
slept() { [ -f "$D/slept" ] && tr '\n' ' ' < "$D/slept" | sed 's/ $//'; }
assert_no_gave_up() {
  case "$STDERR" in *"$MARKER"*) fail "gave-up line printed: $STDERR" ;; esac
}

case_begin "a 503 four times, then success: retried on the 5xx schedule, no gave-up line"
new_stub
echo "$UNAVAILABLE" > "$D/err"
echo 4 > "$D/fail_times"
run_retry
assert_exit 0
assert_eq "ok" "$STDOUT" "stdout"
assert_eq "5" "$(calls)" "tries"
assert_eq "2 5 10 20" "$(slept)" "sleeps"
assert_no_gave_up

case_begin "a 503 every time: gives up after 8 tries and 127 s, with the gave-up line"
new_stub
echo "$UNAVAILABLE" > "$D/err"
run_retry
assert_exit 1
assert_eq "8" "$(calls)" "tries"
assert_eq "2 5 10 20 30 30 30" "$(slept)" "sleeps"
assert_stderr_contains "$UNAVAILABLE"
assert_stderr_contains "$MARKER after 8 tries (127s): $UNAVAILABLE"
assert_eq "$MARKER after 8 tries (127s): $UNAVAILABLE" "$(printf '%s\n' "$STDERR" | tail -n 1)" "last stderr line"

case_begin "a timeout every time: keeps the short schedule, with the gave-up line"
new_stub
printf '\nPost "https://api.github.com/graphql": dial tcp: i/o timeout\n' > "$D/err"
run_retry
assert_exit 1
assert_eq "4" "$(calls)" "tries"
assert_eq "2 5 10" "$(slept)" "sleeps"
assert_stderr_contains "$MARKER after 4 tries (17s): Post \"https://api.github.com/graphql\": dial tcp: i/o timeout"

for code in 404 422; do
  case_begin "an HTTP ${code}: one try, no sleep, the real error and no gave-up line"
  new_stub
  echo "HTTP ${code}: Not Found or Unprocessable (https://api.github.com/repos/o/r/pulls/7)" > "$D/err"
  run_retry
  assert_exit 1
  assert_eq "1" "$(calls)" "tries"
  assert_eq "" "$(slept)" "sleeps"
  assert_stderr_contains "HTTP ${code}: Not Found or Unprocessable"
  assert_no_gave_up
done

case_begin "GH_RETRY_DELAYS=0 alone: a 503 uses that schedule too"
new_stub
echo "$UNAVAILABLE" > "$D/err"
run_retry GH_RETRY_DELAYS=0
assert_exit 1
assert_eq "2" "$(calls)" "tries"
assert_eq "0" "$(slept)" "sleeps"
assert_stderr_contains "$MARKER after 2 tries (0s): $UNAVAILABLE"

case_begin "GH_RETRY_5XX_DELAYS set: a 503 uses it, a timeout keeps GH_RETRY_DELAYS"
new_stub
echo "$UNAVAILABLE" > "$D/err"
run_retry GH_RETRY_DELAYS=0 GH_RETRY_5XX_DELAYS="1 1 1"
assert_eq "4" "$(calls)" "tries"
assert_eq "1 1 1" "$(slept)" "5xx sleeps"
new_stub
echo "i/o timeout" > "$D/err"
run_retry GH_RETRY_DELAYS=0 GH_RETRY_5XX_DELAYS="1 1 1"
assert_eq "2" "$(calls)" "tries"
assert_eq "0" "$(slept)" "timeout sleeps"

case_begin "the classifiers"
(
  source "$SCRIPTS/lib-gh-retry.sh"
  for text in "HTTP 503: x" "HTTP 502 Bad Gateway" "No server is currently available to service your request" \
    "service unavailable" "HTTP 500: Internal Server Error"; do
    gh_is_server_error "$text" || echo "FAIL: not a server error: $text"
    gh_is_transient_error "$text" || echo "FAIL: not transient: $text"
  done
  for text in "i/o timeout" "HTTP 429: too many" "API rate limit exceeded" \
    "Something went wrong while executing your query"; do
    gh_is_transient_error "$text" || echo "FAIL: not transient: $text"
    ! gh_is_server_error "$text" || echo "FAIL: a server error: $text"
  done
  for text in "HTTP 404: Not Found" "HTTP 422: Validation Failed" "HTTP 401: Bad credentials"; do
    ! gh_is_transient_error "$text" || echo "FAIL: transient: $text"
    ! gh_is_server_error "$text" || echo "FAIL: a server error: $text"
  done
) > "$TEST_TMP/classify.out" 2>&1
assert_eq "" "$(cat "$TEST_TMP/classify.out")" "classifier failures"

case_begin "gh_retry_relay_marker writes only the gave-up line, and nothing for a missing file"
f="$(scratch_dir)/err"
printf 'HTTP 503: x\n%s after 2 tries (0s): HTTP 503: x\n' "$MARKER" > "$f"
got=$(source "$SCRIPTS/lib-gh-retry.sh"; gh_retry_relay_marker "$f" 2>&1 >/dev/null)
assert_eq "$MARKER after 2 tries (0s): HTTP 503: x" "$got" "relayed"
got=$(source "$SCRIPTS/lib-gh-retry.sh"; gh_retry_relay_marker "$f.missing" 2>&1; echo "rc=$?")
assert_eq "rc=0" "$got" "missing file"

finish

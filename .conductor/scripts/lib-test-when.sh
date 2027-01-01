#!/usr/bin/env bash
# lib-test-when.sh — the runner of verify.toml's [[test_when]] suites (#3785), used by
# merged-suites.sh (#3980); verify's own suites run in `conductor pipeline verify`. Source it;
# it defines functions and runs nothing.
#
#   cmd_errors LOG          the first error-like lines of a command's log, else its tail
#   nextest_failing LOG     every test nextest counts as failed in LOG, one per line, sorted,
#                           unique, not capped (#4131). A test that didn't just fail carries
#                           the reason:
#                             FAIL, FAIL + LEAK, LEAK-FAIL   crate path::name
#                             TIMEOUT                        crate path::name (timed out)
#                             SIGTERM, SIGKILL, SIGABRT, …   crate path::name (SIGTERM)
#                             ABORT SIG 40                   crate path::name (signal 40)
#                             ABORT (Windows)                crate path::name (aborted)
#                             XFAIL                          crate path::name (could not execute)
#                           No duration: verify-progress.sh compares these names between runs.
#   tw_failing_tests LOG    the failing test names a test runner printed in LOG, one per
#                           line, sorted, unique, at most 20 (best effort; nothing when no
#                           format below is recognised):
#                             xcodebuild/XCTest  Test Case '-[Suite test]' failed
#                             Swift Testing      ✘ Test name() failed
#                             cargo test         test path::name ... FAILED
#                             nextest            FAIL [ 0.1s] crate path::name (nextest_failing)
#                             pytest             FAILED path::name
#                             jest/vitest        ✕ name, or ● Suite › name
#   tw_run NAME CMD REPEAT LOGDIR N
#                           run CMD with bash -c from the current directory, stdin closed and
#                           FEATURE_BASE_BRANCH exported (from FEATURE_BASE_BRANCH, else
#                           main), up to REPEAT times, stopping at the first failure. Each run
#                           logs to LOGDIR/test-when-N-<run>.log. Sets
#                             TW_STATUS   pass, fail, or signal when a run exited 143, 130
#                                         or 129 (stopped by SIGTERM, SIGINT or SIGHUP, #4767):
#                                         no repeat, no failing tests, and the caller passes
#                                         the stop on as exit 143 instead of a failure
#                             TW_SUMMARY  ok / passed R of R runs / exited S /
#                                         failed run I of R (exited S)
#                             TW_DETAIL   empty on a pass; on a failure `Command: CMD`, then
#                                         `Failing tests: a, b` (or `Failing tests: not
#                                         recognised in the output`), then the failing run's
#                                         error lines
#                             TW_TESTS    the failing test names, comma-separated (empty when
#                                         none were recognised or it passed)
#                           Returns 0 either way.

# cmd_errors LOG — the first error-like lines of a configured command's log, else its tail.
cmd_errors() {
  local out
  out=$(grep -iE '(^|[^a-z])(error|fail(ed|ure)?)[: ]' "$1" | head -n 40)
  [ -n "${out}" ] || out=$(tail -n 30 "$1")
  printf '%s' "${out}"
}

# nextest_failing LOG — see the header. SLOW, TERMINATING, LEAK and TIMEOUT-PASS aren't failures.
# nextest prints a failing test again after its Summary line, hence the sort -u. LC_ALL=C so
# that bytes which aren't UTF-8 in a test's output don't stop BSD sed.
nextest_failing() {
  LC_ALL=C sed -n -E \
    -e 's/^[[:space:]]*(FAIL|FAIL [+] LEAK|LEAK-FAIL|TIMEOUT|XFAIL|SIG[A-Z0-9]+|ABORT SIG [0-9]+|ABORT) \[[^]]*\][[:space:]]*(\([[:space:]]*[0-9]+\/[0-9]+\)[[:space:]]*)?/\1|/' \
    -e 't hit' \
    -e 'd' \
    -e ':hit' \
    -e 's/[[:space:]]+$//' \
    -e 's/^(FAIL|FAIL [+] LEAK|LEAK-FAIL)[|]//' \
    -e 's/^TIMEOUT[|](.*)$/\1 (timed out)/' \
    -e 's/^XFAIL[|](.*)$/\1 (could not execute)/' \
    -e 's/^(SIG[A-Z0-9]+)[|](.*)$/\2 (\1)/' \
    -e 's/^ABORT SIG ([0-9]+)[|](.*)$/\2 (signal \1)/' \
    -e 's/^ABORT[|](.*)$/\1 (aborted)/' \
    -e 'p' "$1" | LC_ALL=C sort -u
}

# tw_failing_tests LOG — see the header.
tw_failing_tests() {
  {
    # XCTest, through xcodebuild: Test Case '-[App.LoginTests testSignIn]' failed (1.2 seconds).
    sed -n -E "s/.*Test [Cc]ase '-\[([^]]+)\]' failed.*/\1/p" "$1"
    # Swift Testing: ✘ Test signIn() failed after 0.1 seconds with 1 issue.
    sed -n -E 's/.*✘ Test ([^ ].*\)) (failed|recorded).*/\1/p' "$1"
    # cargo test (libtest): test tests::foo ... FAILED
    sed -n -E 's/^test ([^ ]+) \.\.\. FAILED.*/\1/p' "$1"
    # nextest: FAIL [   0.1s] (1/3) crate tests::foo, and its other failing statuses
    nextest_failing "$1"
    # pytest: FAILED tests/test_x.py::test_y - AssertionError
    sed -n -E 's/^FAILED ([^ ]+::[^ ]+).*/\1/p' "$1"
    # jest/vitest: ✕ renders the card (12 ms) / × renders, and ● Suite › renders the card
    sed -n -E 's/^[[:space:]]*(✕|×) (.+[^ ])( \([0-9.]+ ?m?s\))?$/\2/p' "$1" | sed -E 's/ \([0-9.]+ ?m?s\)$//'
    sed -n -E 's/^[[:space:]]*● (.+ › .+[^ ])[[:space:]]*$/\1/p' "$1"
  } 2>/dev/null | sed -E 's/[[:space:]]+$//' | grep . | sort -u | head -n 20 || true
}

# tw_run NAME CMD REPEAT LOGDIR N — see the header.
tw_run() {
  local name="$1" cmd="$2" repeat="$3" logdir="$4" n="$5" i=1 log status tests
  TW_STATUS=pass
  TW_SUMMARY=""
  TW_DETAIL=""
  TW_TESTS=""
  : "${name}"
  while [ "${i}" -le "${repeat}" ]; do
    log="${logdir}/test-when-${n}-${i}.log"
    status=0
    FEATURE_BASE_BRANCH="${FEATURE_BASE_BRANCH:-main}" bash -c "${cmd}" > "${log}" 2>&1 < /dev/null || status=$?
    case "${status}" in
      129 | 130 | 143)
        TW_STATUS=signal
        TW_SUMMARY="stopped by a signal (exited ${status})"
        return 0
        ;;
    esac
    if [ "${status}" -ne 0 ]; then
      TW_STATUS=fail
      TW_SUMMARY="exited ${status}"
      [ "${repeat}" -eq 1 ] || TW_SUMMARY="failed run ${i} of ${repeat} (exited ${status})"
      tests=$(tw_failing_tests "${log}")
      TW_TESTS=$(printf '%s\n' "${tests}" | grep . | paste -sd '|' - | sed 's/|/, /g')
      TW_DETAIL="Command: ${cmd}
Failing tests: ${TW_TESTS:-not recognised in the output}
$(cmd_errors "${log}")"
      return 0
    fi
    i=$((i + 1))
  done
  if [ "${repeat}" -eq 1 ]; then
    TW_SUMMARY="ok"
  else
    TW_SUMMARY="passed ${repeat} of ${repeat} runs"
  fi
  return 0
}

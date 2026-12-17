#!/usr/bin/env bash
# lib-test-when.sh — the runner of verify.toml's [[test_when]] suites (#3785), shared by
# verify.sh and merged-suites.sh (#3980). Source it; it defines functions and runs nothing.
#
#   cmd_errors LOG          the first error-like lines of a command's log, else its tail
#   tw_failing_tests LOG    the failing test names a test runner printed in LOG, one per
#                           line, sorted, unique, at most 20 (best effort; nothing when no
#                           format below is recognised):
#                             xcodebuild/XCTest  Test Case '-[Suite test]' failed
#                             Swift Testing      ✘ Test name() failed
#                             cargo test         test path::name ... FAILED
#                             nextest            FAIL [ 0.1s] crate path::name
#                             pytest             FAILED path::name
#                             jest/vitest        ✕ name, or ● Suite › name
#   tw_run NAME CMD REPEAT LOGDIR N
#                           run CMD with bash -c from the current directory, stdin closed and
#                           FEATURE_BASE_BRANCH exported (from FEATURE_BASE_BRANCH, else
#                           main), up to REPEAT times, stopping at the first failure. Each run
#                           logs to LOGDIR/test-when-N-<run>.log. Sets
#                             TW_STATUS   pass or fail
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

# tw_failing_tests LOG — see the header.
tw_failing_tests() {
  {
    # XCTest, through xcodebuild: Test Case '-[App.LoginTests testSignIn]' failed (1.2 seconds).
    sed -n -E "s/.*Test [Cc]ase '-\[([^]]+)\]' failed.*/\1/p" "$1"
    # Swift Testing: ✘ Test signIn() failed after 0.1 seconds with 1 issue.
    sed -n -E 's/.*✘ Test ([^ ].*\)) (failed|recorded).*/\1/p' "$1"
    # cargo test (libtest): test tests::foo ... FAILED
    sed -n -E 's/^test ([^ ]+) \.\.\. FAILED.*/\1/p' "$1"
    # nextest: FAIL [   0.1s] crate tests::foo (and its (1/3) retry counter)
    sed -n -E 's/^[[:space:]]*FAIL \[[^]]*\][[:space:]]*(\([0-9]+\/[0-9]+\)[[:space:]]*)?//p' "$1"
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

#!/usr/bin/env bash
# fail-verify.sh: the stop message gives the documented resume rule (#4128); a run of
# verify itself resumes from its first stage, verify-build, since #4115.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

case_begin "the failure summary carries verify's context and the run fails"
run_script fail-verify.sh VERIFY_CONTEXT="FAIL: cargo test (2 failed)"
assert_exit_nonzero
assert_stderr_contains "stopping before push-and-pr"
assert_stderr_contains "FAIL: cargo test (2 failed)"

case_begin "an unset context says verify gave none"
run_script fail-verify.sh
assert_exit_nonzero
assert_stderr_contains "(verify gave no context)"

case_begin "the message names the root run's outermost step, not a blanket workflow:verify"
run_script fail-verify.sh VERIFY_CONTEXT="FAIL: clippy"
assert_exit_nonzero
assert_stderr_contains "commit any change you make to tracked files"
assert_stderr_contains "resume the root run"
assert_stderr_contains "the outermost call that led here"
for step in workflow:verify workflow:iterate-pr verify-build; do
  assert_stderr_contains "--from-step $step"
done
assert_stderr_contains "A plain resume fails again here."
assert_stderr_contains "Under verify-and-merge, push the fix and start a new run instead."

finish

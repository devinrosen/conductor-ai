#!/usr/bin/env bash
# ci-status.sh (#4786): whether fix-ci has something to fix, over the real wait-for-pr-checks.sh and
# the stub gh of lib-verify-and-merge.sh. The workflow around it runs in Rust
# (workflow::tests::fix_ci).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

run_status() { # [ENV=VAL...]
  echo 0 > "$stub/clock"
  run_script ci-status.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    FAKE_CLOCK="$stub/clock" PR_NUMBER=7 DRY_RUN=false POLL_INTERVAL=1 WAIT_TIMEOUT=5 EMPTY_GRACE=1 "$@"
}

case_begin "every check passed: no marker, so nothing is fixed"
new_case
seq 0 "$ALL_PASS"
echo "$ALL_PASS" > "$stub/all_checks.json"
run_status
assert_exit 0
assert_no_markers
assert_jq '.ci_failures == ""'
assert_context_contains "required checks green on $(git rev-parse --short=7 HEAD)"

case_begin "a required check failed: has_failures, with every failed check and its link"
new_case
seq 0 '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' 1
echo '[{"name":"Clippy","bucket":"fail","link":"https://ci/c"},{"name":"Test","bucket":"pass","link":"https://ci/t"},{"name":"Docs","bucket":"fail","link":"https://ci/d"}]' \
  > "$stub/all_checks.json"
run_status
assert_exit 0
assert_marker has_failures
assert_eq "CI checks that failed on $(git rev-parse --short=7 HEAD):
- Clippy (https://ci/c)
- Docs (https://ci/d)" "$(flow_output | jq -r '.ci_failures')" "ci_failures"

case_begin "a required check failed and the links can't be read: its name is enough"
new_case
seq 0 '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' 1
: > "$stub/all_checks.json"
echo "HTTP 500" > "$stub/all_checks.err"
echo 1 > "$stub/all_checks.rc"
run_status
assert_exit 0
assert_marker has_failures
assert_jq '.ci_failures | endswith("\n- Clippy")'
assert_stderr_contains "WARNING: ci-status"

case_begin "a check that isn't required failed: has_failures too"
new_case
seq 0 "$ALL_PASS"
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"},{"name":"Docs","bucket":"fail","link":"https://ci/d"}]' \
  > "$stub/all_checks.json"
run_status
assert_exit 0
assert_marker has_failures
assert_jq '.ci_failures | endswith(":\n- Docs (https://ci/d)")'

case_begin "required checks still run at the limit: it fails, and asks for no fix"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
run_status
assert_exit 1
assert_stderr_contains "ci-status: CI did not finish: required checks still running"
assert_eq "" "$(flow_output)" "the output"

case_begin "a dry run waits for nothing and asks for no fix"
new_case
run_status DRY_RUN=true
assert_exit 0
assert_no_markers
[ ! -f "$stub/checks.calls" ] || fail "a dry run read the checks"

cd / || exit 1
finish

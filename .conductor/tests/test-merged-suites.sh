#!/usr/bin/env bash
# merged-suites.sh (#3980): the [[test_when]] suites verify-and-merge runs on the merged head
# after a base merge, matched against the PR's own diff and the changes since the head before
# the merge. Each case has a scratch repo with an `origin` remote and a verify.toml in command
# mode (no cargo); the suite is a stub, tw-suite, that logs each run and fails on request.
# Which entries match is `conductor pipeline verify-plan`'s decision (VERIFY_CONFIG_CONDUCTOR,
# set by run.sh), tested in Rust; these cases check what is passed to it and what comes out.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB_DIR=$(scratch_dir)
export STUB_DIR
mkdir -p "$STUB_DIR/bin"
# tw-suite: appends $FEATURE_BASE_BRANCH to $STUB_DIR/calls; fails, with xcodebuild-style
# output, on the call numbered in $STUB_DIR/fail_on; kills itself with SIGTERM, as a shutdown
# stops it (#4767), on the call numbered in $STUB_DIR/term_on.
cat > "$STUB_DIR/bin/tw-suite" <<'STUB'
#!/usr/bin/env bash
echo "${FEATURE_BASE_BRANCH:-unset}" >> "$STUB_DIR/calls"
n=$(grep -c . "$STUB_DIR/calls")
if [ -f "$STUB_DIR/term_on" ] && [ "$(cat "$STUB_DIR/term_on")" = "$n" ]; then
  echo "Test Case '-[AppUITests.CardTests testCardHeight]' started."
  kill -TERM $$
fi
if [ -f "$STUB_DIR/fail_on" ] && [ "$(cat "$STUB_DIR/fail_on")" = "$n" ]; then
  echo "Test Case '-[AppUITests.CardTests testCardHeight]' started."
  echo "/src/CardTests.swift:30: error: -[AppUITests.CardTests testCardHeight] : XCTAssertEqual failed"
  echo "Test Case '-[AppUITests.CardTests testCardHeight]' failed (2.1 seconds)."
  echo "** TEST FAILED **"
  exit 65
fi
echo "** TEST SUCCEEDED **"
STUB
chmod +x "$STUB_DIR/bin/tw-suite"
export PATH="$STUB_DIR/bin:$PATH"

CONFIG='[commands]

[[test_when]]
paths = ["ui/**"]
run = "tw-suite"'

calls() { paste -sd, - < "$STUB_DIR/calls" 2>/dev/null; }

# new_repo [CONFIG] — a repo on main with CONFIG as .conductor/verify.toml (default $CONFIG;
# "" means none), pushed to a bare origin, then on branch feature with one commit of its own
# (src/App.swift). Sets repo and FROM (the feature head, before any merge); cd's into it.
new_repo() {
  local origin
  rm -f "$STUB_DIR/calls" "$STUB_DIR/fail_on" "$STUB_DIR/term_on"
  origin=$(scratch_dir)
  git init -q --bare "$origin" || die "git init --bare failed"
  repo=$(scratch_repo)
  commit_file "$repo" README.md "readme" init
  [ -z "${1-$CONFIG}" ] || commit_file "$repo" .conductor/verify.toml "${1-$CONFIG}" config
  git -C "$repo" remote add origin "$origin"
  git -C "$repo" push -q origin main 2>/dev/null || die "push failed"
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" src/App.swift "let app = 1" "feat: the PR's change"
  cd "$repo" || die "cd failed"
  FROM=$(git rev-parse HEAD)
}

# base_moves PATH — another PR adds PATH to main; it is merged into feature. Sets HEAD_SHA.
base_moves() {
  git checkout -q main
  commit_file "$repo" "$1" "new" "feat: another PR"
  git push -q origin main 2>/dev/null || die "push failed"
  git checkout -q feature
  git fetch -q origin || die "fetch failed"
  git merge -q --no-edit origin/main || die "merge failed"
  HEAD_SHA=$(git rev-parse HEAD)
}

run_suites() { # ON_FAIL [ENV=VAL...]
  local mode="$1"
  shift
  run_script merged-suites.sh MERGED_FROM="$FROM" HEAD_SHA="$HEAD_SHA" BASE_BRANCH=main ON_FAIL="$mode" DRY_RUN=false "$@"
}

assert_noop() {
  assert_exit 0
  assert_no_markers
  assert_jq '.suite_report == "" and .suites_passed == "" and .suites_head == "" and .suites_passed_record == ""'
  assert_eq "" "$(calls)" "suite runs"
}

case_begin "no base merge this run (empty MERGED_FROM): nothing runs, empty outputs"
new_repo
base_moves ui/NewTests.swift
run_suites report MERGED_FROM=
assert_noop
assert_context_contains "No base merge to check"

case_begin "verified_sha_script names verified-sha.sh, which runs without CONDUCTOR_PIPELINE_BASE"
helper=$(printf '%s\n' "$STDOUT" | sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' | sed '1d;$d' | jq -r .verified_sha_script)
case "$helper" in /*/verified-sha.sh) ;; *) fail "verified_sha_script: $helper" ;; esac
printf '## Summary\n' | env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$helper" --body-file - --head "$FROM" >/dev/null 2>&1
assert_eq 1 "$?" "helper exit on a body without a record"

case_begin "probe_copy_script names probe-copy.sh, on an early exit and after a suite runs (#4563)"
new_repo
base_moves ui/NewTests.swift
run_suites report MERGED_FROM=
helper=$(flow_output | jq -r .probe_copy_script)
case "$helper" in /*/probe-copy.sh) ;; *) fail "probe_copy_script on an early exit: [$helper]" ;; esac
[ -f "$helper" ] || fail "probe_copy_script names no file: $helper"
run_suites report
assert_exit 0
assert_eq "main" "$(calls)" "suite runs"
assert_jq ".probe_copy_script == \"$helper\""

case_begin "verified_sha_script follows the pipeline layers after a suite runs"
# merged-suites.sh alone in a folder, as a pinned repo's override of it: the helper comes from a layer.
alone=$(scratch_dir)
cp "$SCRIPTS/merged-suites.sh" "$alone/"
base=$(dirname "$SCRIPTS")
override=$(scratch_dir)
mkdir -p "$override/scripts"
cp "$SCRIPTS/verified-sha.sh" "$override/scripts/"
for layer in "" "$override"; do
  new_repo
  base_moves ui/NewTests.swift
  SCRIPTS="$alone" run_suites report CONDUCTOR_PIPELINE_BASE="$base" CONDUCTOR_PIPELINE_REPO="$layer"
  assert_exit 0
  assert_eq "main" "$(calls)" "suite runs"
  assert_jq ".verified_sha_script == \"${layer:-$base}/scripts/verified-sha.sh\""
done

case_begin "two repo files for verified-sha are named on stderr and the helper is empty (#4127)"
twice=$(scratch_dir)
mkdir -p "$twice/scripts"
cp "$SCRIPTS/verified-sha.sh" "$twice/scripts/"
cp "$SCRIPTS/verified-sha.sh" "$twice/scripts/verified-sha.py"
new_repo
base_moves ui/NewTests.swift
run_suites report CONDUCTOR_PIPELINE_BASE="$(dirname "$SCRIPTS")" CONDUCTOR_PIPELINE_REPO="$twice"
assert_exit 0
assert_stderr_contains "verified-sha.py"
assert_stderr_contains "verified-sha.sh"
assert_jq '.verified_sha_script == ""'

case_begin "a dry run does nothing"
new_repo
base_moves ui/NewTests.swift
run_suites report DRY_RUN=true
assert_noop
assert_context_contains "dry run"

case_begin "no verify.toml: nothing runs"
new_repo ""
base_moves ui/NewTests.swift
run_suites report
assert_noop

case_begin "the merge brings in a change under paths and the PR has none there: the suite runs and passes"
new_repo
base_moves ui/NewTests.swift
run_suites report
assert_exit 0
assert_no_markers
assert_eq "main" "$(calls)" "suite runs (FEATURE_BASE_BRANCH)"
assert_jq ".suites_head == \"$HEAD_SHA\""
assert_jq '.suite_report == ""'
assert_jq '.suites_passed == "- `test_when: tw-suite`: `tw-suite` (ok)"'
assert_context_contains "Ran: test_when: tw-suite: ok"

# The device suites left to the base branch (#4492): tw-device logs its runs to $STUB_DIR/device.
cat > "$STUB_DIR/bin/tw-device" <<'STUB'
#!/usr/bin/env bash
echo ran >> "$STUB_DIR/device"
echo "** TEST SUCCEEDED **"
STUB
chmod +x "$STUB_DIR/bin/tw-device"
DEVICE_CONFIG="$CONFIG

[[test_when]]
paths = [\"ui/**\"]
run = \"tw-device\"
stage = \"device\""
device_runs() { grep -c . "$STUB_DIR/device" 2>/dev/null || echo 0; }

case_begin "DEVICE_ON_BASE=true: the device-stage suites don't run, are listed as left to the base branch and aren't in the record; the others run (#4492)"
new_repo "$DEVICE_CONFIG"
rm -f "$STUB_DIR/device"
base_moves ui/NewTests.swift
run_suites report DEVICE_ON_BASE=true CONDUCTOR_WORKFLOW_RUN_ID=run-1 CONDUCTOR_STEP=merged-base-suites
assert_exit 0
assert_no_markers
assert_eq "main" "$(calls)" "the test-stage suite ran"
assert_eq "0" "$(device_runs)" "device suite runs"
assert_context_contains "Left to the base branch, where the queue runs the device suites: test_when: tw-device."
assert_jq '.suites_passed_record | fromjson | .suites == ["test_when: tw-suite"]'
assert_jq '.suites_passed | contains("tw-device") | not'

case_begin "DEVICE_ON_BASE false or empty: the device-stage suites run as before (#4492)"
for v in false ""; do
  new_repo "$DEVICE_CONFIG"
  rm -f "$STUB_DIR/device"
  base_moves ui/NewTests.swift
  run_suites report "DEVICE_ON_BASE=$v"
  assert_exit 0
  assert_eq "main" "$(calls)" "the test-stage suite ran ($v)"
  assert_eq "1" "$(device_runs)" "device suite runs ($v)"
  case "$(flow_output | jq -r .context)" in *"Left to the base branch"*) fail "listed as left with [$v]" ;; esac
done

case_begin "a suite sees the five variables clean_env keeps and no other CONDUCTOR_* or FLOW_* one (#4403)"
cat > "$STUB_DIR/bin/tw-env" <<'STUB'
#!/usr/bin/env bash
env | grep -E '^(CONDUCTOR|FLOW)_' | LC_ALL=C sort > "$STUB_DIR/suite_env"
STUB
chmod +x "$STUB_DIR/bin/tw-env"
rm -f "$STUB_DIR/suite_env"
new_repo "${CONFIG/tw-suite/tw-env}"
base_moves ui/NewTests.swift
home=$(scratch_dir)
# CONDUCTOR_STEP_ID starts with a kept name. lib_path reads CONDUCTOR_PIPELINE_BASE, so it is real.
run_suites report CONDUCTOR_HOME="$home" CONDUCTOR_DB_PATH="$home/other.db" \
  CONDUCTOR_WORKFLOW_RUN_ID=run-1 CONDUCTOR_STEP=merged-base-suites CONDUCTOR_POOL_HOLDER=holder-1 \
  CONDUCTOR_BASE_BRANCH=main CONDUCTOR_STEP_ID=step-1 CONDUCTOR_PIPELINE_BASE="$(dirname "$SCRIPTS")" \
  FLOW_STEP=flow-1
assert_exit 0
assert_no_markers
assert_eq "CONDUCTOR_DB_PATH=$home/other.db
CONDUCTOR_HOME=$home
CONDUCTOR_POOL_HOLDER=holder-1
CONDUCTOR_STEP=merged-base-suites
CONDUCTOR_WORKFLOW_RUN_ID=run-1" "$(cat "$STUB_DIR/suite_env")" "the suite's variables"

case_begin "the PR's own diff touches paths and the merge doesn't: the suite runs"
new_repo
commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
FROM=$(git rev-parse HEAD)
base_moves docs/notes.md
run_suites report
assert_exit 0
assert_no_markers
assert_eq "main" "$(calls)" "suite runs"

case_begin "neither touches paths: the suite is listed as skipped and not run"
new_repo
base_moves docs/notes.md
run_suites report
assert_noop
assert_context_contains "Skipped: test_when: tw-suite (no change under ui/**)"

case_begin "report mode: a failure emits suites_failed and a failed report naming the tests"
new_repo
base_moves ui/NewTests.swift
echo 1 > "$STUB_DIR/fail_on"
run_suites report
assert_exit 0
assert_marker suites_failed
assert_jq '.suite_report | fromjson | .verified == false and .suite_failure == true and .criteria == []'
assert_jq '.suite_report | fromjson | .checks | length == 1 and .[0].command == "test_when: tw-suite" and .[0].result == "fail"'
assert_jq '.suite_report | fromjson | .checks[0].tests == "AppUITests.CardTests testCardHeight"'
assert_jq '.suite_report | fromjson | .checks[0].excerpt | contains("Failing tests: AppUITests.CardTests testCardHeight") and contains("XCTAssertEqual failed")'
assert_jq '.suite_report | fromjson | .summary | contains("acceptance criteria weren'"'"'t checked")'
assert_context_contains "FAILED: test_when: tw-suite exited 65, failing tests: AppUITests.CardTests testCardHeight"

case_begin "stop mode: a failure stops the run naming the suite and the tests"
new_repo
base_moves ui/NewTests.swift
echo 1 > "$STUB_DIR/fail_on"
run_suites stop
assert_exit 1
last=$(printf '%s\n' "$STDERR" | tail -n 1)
case "$last" in
  "FLOW_STOP: not merged: a path-triggered suite failed on ${HEAD_SHA:0:7} after the merge of main: test_when: tw-suite exited 65, failing tests: AppUITests.CardTests testCardHeight"*) ;;
  *) fail "last stderr line: $last" ;;
esac

case_begin "a suite stopped by SIGTERM exits 143 with no suites_failed or FLOW_STOP, in report and stop mode (#4767)"
for mode in report stop; do
  new_repo '[commands]

[[test_when]]
paths = ["ui/**"]
run = "tw-suite"
repeat = 3'
  base_moves ui/NewTests.swift
  echo 2 > "$STUB_DIR/term_on"
  run_suites "$mode"
  assert_exit 143
  assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"
  assert_stdout_not_contains "suites_failed"
  case "$STDERR" in *FLOW_STOP*) fail "$mode: a signal stopped the run: $STDERR" ;; esac
  assert_stderr_contains "stopped by a signal (exited 143)"
  assert_eq "main,main" "$(calls)" "$mode: suite runs (no run after the signal)"
done

case_begin "repeat = 3, failing on run 2: the summary says run 2 of 3"
new_repo '[commands]

[[test_when]]
paths = ["ui/**"]
run = "tw-suite"
repeat = 3'
base_moves ui/NewTests.swift
echo 2 > "$STUB_DIR/fail_on"
run_suites report
assert_marker suites_failed
assert_eq "main,main" "$(calls)" "suite runs"
assert_context_contains "test_when: tw-suite failed run 2 of 3 (exited 65)"

case_begin "a head before the merge that git doesn't know: every suite runs"
new_repo
base_moves docs/notes.md
run_suites report MERGED_FROM=0123456789abcdef0123456789abcdef01234567
assert_exit 0
assert_eq "main" "$(calls)" "suite runs"
assert_context_contains "Every suite ran: could not list the changes since 0123456"
assert_stderr_contains "running every [[test_when]] suite"
assert_stderr_contains "Not a valid object name"

case_begin "a base that git doesn't know: every suite runs and git's error is printed"
new_repo
base_moves docs/notes.md
run_suites report BASE_BRANCH=nope
assert_exit 0
assert_eq "nope" "$(calls)" "suite runs"
assert_stderr_contains "could not list the PR's diff against origin/nope"
assert_stderr_contains "origin/nope"
assert_stderr_contains "fatal:"

case_begin "a verify.toml error fails the step with no stop marker"
new_repo '[commands]
bogus = 1'
base_moves ui/NewTests.swift
run_suites report
assert_exit 1
assert_stderr_contains "verify-and-merge: could not decide which suites to run"
case "$STDERR" in *FLOW_STOP*) fail "a config error stopped the run: $STDERR" ;; esac
assert_eq "" "$(calls)" "suite runs"

case_begin "a working tree with changes is refused"
new_repo
base_moves ui/NewTests.swift
echo dirty > ui/NewTests.swift
run_suites report
assert_exit 1
assert_stderr_contains "FLOW_STOP: not merged: the worktree has uncommitted changes"
assert_stderr_contains '`ui/NewTests.swift`'
assert_eq "" "$(calls)" "suite runs"

case_begin "an untracked sed backup is refused, named and marked; another untracked file is named unmarked (#4142)"
new_repo
commit_file "$repo" src/a.rs "fn a() {}" "feat: a tracked file"
FROM=$(git rev-parse HEAD)
base_moves ui/NewTests.swift
echo "fn a() {}" > src/a.rs-E
echo note > notes.txt
run_suites report
assert_exit 1
assert_stderr_contains "FLOW_STOP: not merged: the worktree has uncommitted changes"
assert_stderr_contains '`src/a.rs-E` (untracked; likely a `sed -i` backup of `src/a.rs`: delete it)'
assert_stderr_contains '`notes.txt` (untracked)'
case "$STDERR" in *'`notes.txt` (untracked; likely'*) fail "notes.txt marked as a sed backup: $STDERR" ;; esac
assert_eq "" "$(calls)" "suite runs"

case_begin "a local HEAD other than HEAD_SHA fails"
new_repo
base_moves ui/NewTests.swift
run_suites report HEAD_SHA="$FROM"
assert_exit 1
assert_stderr_contains "verify-and-merge: the local HEAD"
case "$STDERR" in *FLOW_STOP*) fail "a moved head stopped the run: $STDERR" ;; esac
assert_eq "" "$(calls)" "suite runs"

case_begin "a bad ON_FAIL fails"
new_repo
base_moves ui/NewTests.swift
run_suites maybe
assert_exit 1
assert_stderr_contains "ON_FAIL must be report or stop"

# --- verify after merged-base-suites (#4410) ---------------------------------------------------
# merge-prepared runs merged-suites.sh as merged-base-suites and then verify.sh with its
# suites_passed_record as VERIFY_PASSED_SUITES, both in one run. These cases run the two scripts
# in a row, verify with the checkout's conductor (VERIFY_CONFIG_CONDUCTOR, set by run.sh).
SUITE='test_when: tw-suite'

in_run() { # [ENV=VAL...] — merged-suites.sh as merged-base-suites of run run-1
  run_suites report CONDUCTOR_WORKFLOW_RUN_ID=run-1 CONDUCTOR_STEP=merged-base-suites "$@"
}
passed_record() { flow_output | jq -r .suites_passed_record; }
# verify_in_run RECORD [ENV=VAL...] — verify.sh as merge-prepared's verify of run run-1.
verify_in_run() {
  local record="$1"
  shift
  run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_WORKFLOW_RUN_ID=run-1 CONDUCTOR_STEP=verify \
    "VERIFY_PASSED_SUITES=${record}" "$@"
}
# assert_suite_check STATUS SUMMARY — verify's check of the suite.
assert_suite_check() {
  assert_jq "[.checks[] | select(.name == \"${SUITE}\")] | length == 1 and .[0].status == \"$1\" and .[0].summary == \"$2\""
}

case_begin "the record of a pass names the run, the step, the head and the suites that passed"
new_repo
base_moves ui/NewTests.swift
in_run
assert_exit 0
assert_jq ".suites_passed_record | fromjson | . == {run: \"run-1\", step: \"merged-base-suites\", head: \"${HEAD_SHA}\", suites: [\"${SUITE}\"]}"

case_begin "the record is empty when nothing ran"
new_repo
base_moves docs/notes.md
in_run
assert_exit 0
assert_jq '.suites_passed_record == ""'

case_begin "the record is empty when the suite left the tracked files changed"
cat > "$STUB_DIR/bin/tw-dirty" <<'STUB'
#!/usr/bin/env bash
echo "changed" >> README.md
STUB
chmod +x "$STUB_DIR/bin/tw-dirty"
new_repo "${CONFIG/tw-suite/tw-dirty}"
base_moves ui/NewTests.swift
in_run
assert_exit 0
assert_jq '.suites_passed != "" and .suites_passed_record == ""'

case_begin "a suite the PR's diff matches that passed in merged-base-suites runs once in the merge, and verify says where it passed"
new_repo
commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
FROM=$(git rev-parse HEAD)
base_moves docs/notes.md
in_run
assert_exit 0
assert_no_markers
record=$(passed_record)
verify_in_run "${record}"
assert_exit 0
assert_jq '.passed'
assert_eq "main" "$(calls)" "suite runs in the whole merge"
assert_suite_check pass "passed in merged-base-suites on ${HEAD_SHA:0:7}"

case_begin "a suite that failed in merged-base-suites is run again by verify"
new_repo
commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
FROM=$(git rev-parse HEAD)
base_moves docs/notes.md
echo 1 > "$STUB_DIR/fail_on"
in_run
assert_marker suites_failed
record=$(passed_record)
assert_eq "" "${record}" "the record after a failure"
verify_in_run "${record}"
assert_exit 0
assert_eq "main,main" "$(calls)" "suite runs"
assert_suite_check pass "ok"

case_begin "a suite the record doesn't list as passed (skipped, or none passed) is run by verify"
for suites in '["test_when: another-suite"]' '[]'; do
  # A new repo each time: verify remembers a pass for the commit.
  new_repo
  commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
  FROM=$(git rev-parse HEAD)
  base_moves docs/notes.md
  record=$(jq -cn --arg h "${HEAD_SHA}" --argjson s "${suites}" '{run: "run-1", step: "merged-base-suites", head: $h, suites: $s}')
  verify_in_run "${record}"
  assert_exit 0
  assert_eq "main" "$(calls)" "suite runs (suites ${suites})"
  assert_suite_check pass "ok"
done

case_begin "a suite that passed on another commit is run by verify"
new_repo
commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
FROM=$(git rev-parse HEAD)
base_moves docs/notes.md
in_run
record=$(passed_record)
[ -n "${record}" ] || fail "no record of the pass"
commit_file "$repo" ui/CardView.swift "let h = 3" "fix: a commit after the suites"
verify_in_run "${record}"
assert_exit 0
assert_eq "main,main" "$(calls)" "suite runs"
assert_suite_check pass "ok"
assert_stderr_contains "WARNING: --passed-suites not used"

case_begin "a suite that passed in another run, or a hand run of verify, is run by verify"
for own in run-2 ""; do
  new_repo
  commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
  FROM=$(git rev-parse HEAD)
  base_moves docs/notes.md
  in_run
  record=$(passed_record)
  verify_in_run "${record}" CONDUCTOR_WORKFLOW_RUN_ID="${own}"
  assert_exit 0
  assert_eq "main,main" "$(calls)" "suite runs (verify's run '${own}')"
  assert_suite_check pass "ok"
done

case_begin "an empty suites_passed_record skips nothing"
new_repo
commit_file "$repo" ui/CardView.swift "let h = 2" "feat: taller card"
FROM=$(git rev-parse HEAD)
base_moves docs/notes.md
verify_in_run ""
assert_exit 0
assert_eq "main" "$(calls)" "suite runs"
assert_suite_check pass "ok"

case_begin "a suite only the incoming base touches still runs, in merged-base-suites"
new_repo
base_moves ui/NewTests.swift
in_run
assert_exit 0
assert_eq "main" "$(calls)" "suite runs in merged-base-suites"
record=$(passed_record)
verify_in_run "${record}"
assert_exit 0
assert_jq '.passed'
assert_eq "main" "$(calls)" "suite runs in the whole merge"
assert_suite_check skipped "skipped: no change under ui/**"

# A jq that fails when an argument contains $JQ_FAIL_ON, and is the real one otherwise.
REAL_JQ=$(command -v jq) || die "no jq"
export REAL_JQ
cat > "$STUB_DIR/bin/jq" <<'STUB'
#!/usr/bin/env bash
for a in "$@"; do
  case "$a" in *"${JQ_FAIL_ON:-no-such-text}"*) echo "jq stub: failed" >&2; exit 5 ;; esac
done
exec "$REAL_JQ" "$@"
STUB
chmod +x "$STUB_DIR/bin/jq"

# jq_fails TEXT SUITE_FAILS(run number or "") MESSAGE
jq_fails() {
  new_repo
  base_moves ui/NewTests.swift
  [ -z "$2" ] || echo "$2" > "$STUB_DIR/fail_on"
  run_suites report "JQ_FAIL_ON=$1"
  assert_exit 1
  assert_stderr_contains "verify-and-merge: $3"
  case "$STDOUT" in *FLOW_OUTPUT*) fail "a result was emitted: $STDOUT" ;; esac
}

case_begin "a jq failure on the result fails the step"
jq_fails 'suites_head: $head' 1 "could not write the suites result"

case_begin "a jq failure on a passing suite's check fails the step"
jq_fails 'result: "pass"' "" "could not build the suite report for test_when: tw-suite"

case_begin "a jq failure on a failing suite's check fails the step"
jq_fails 'result: "fail"' 1 "could not build the suite report for test_when: tw-suite"

case_begin "a jq failure on the report fails the step"
jq_fails 'suite_failure: true' 1 "could not build the suite report"
rm "$STUB_DIR/bin/jq"

case_begin "failing test names are read from every runner format, sorted and unique"
log="$STUB_DIR/runners.log"
cat > "$log" <<'LOG'
Test Case '-[App.LoginTests testSignIn]' failed (1.2 seconds).
✘ Test signIn() failed after 0.1 seconds with 1 issue.
test tests::cargo_case ... FAILED
test tests::cargo_ok ... ok
        FAIL [   0.1s] (1/3) crate tests::nextest_case
     TIMEOUT [ 300.0s] (2/3) crate tests::nextest_hangs
     SIGKILL [   0.1s] (3/3) crate tests::nextest_killed
FAILED tests/t.py::test_y - AssertionError: msg
  ✕ renders the card (12 ms)
  × renders the list
  ● Suite › renders the title
FAILED tests/t.py::test_y - AssertionError: msg
LOG
expected=$(printf '%s\n' 'App.LoginTests testSignIn' 'signIn()' 'tests::cargo_case' 'crate tests::nextest_case' \
  'crate tests::nextest_hangs (timed out)' 'crate tests::nextest_killed (SIGKILL)' \
  'tests/t.py::test_y' 'renders the card' 'renders the list' 'Suite › renders the title' | LC_ALL=C sort)
for locale in C en_US.UTF-8; do
  names=$(LC_ALL=$locale bash -c 'source "$1"; tw_failing_tests "$2"' _ "$SCRIPTS/lib-test-when.sh" "$log" | LC_ALL=C sort)
  assert_eq "$expected" "$names" "failing tests ($locale)"
done

finish

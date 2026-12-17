#!/usr/bin/env bash
# merged-suites.sh (#3980): the [[test_when]] suites verify-and-merge runs on the merged head
# after a base merge, matched against the PR's own diff and the changes since the head before
# the merge. Each case has a scratch repo with an `origin` remote and a verify.toml in command
# mode (no cargo); the suite is a stub, tw-suite, that logs each run and fails on request.
# Which entries match is `conductor pipeline verify-plan`'s decision (VERIFY_CONFIG_CONDUCTOR,
# set by run.sh), tested in Rust; these cases check what is passed to it and what comes out.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

STUB_DIR=$(scratch_dir)
export STUB_DIR
mkdir -p "$STUB_DIR/bin"
# tw-suite: appends $FEATURE_BASE_BRANCH to $STUB_DIR/calls; fails, with xcodebuild-style
# output, on the call numbered in $STUB_DIR/fail_on.
cat > "$STUB_DIR/bin/tw-suite" <<'STUB'
#!/usr/bin/env bash
echo "${FEATURE_BASE_BRANCH:-unset}" >> "$STUB_DIR/calls"
n=$(grep -c . "$STUB_DIR/calls")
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
  rm -f "$STUB_DIR/calls" "$STUB_DIR/fail_on"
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
  assert_jq '.suite_report == "" and .suites_passed == "" and .suites_head == ""'
  assert_eq "" "$(calls)" "suite runs"
}

case_begin "no base merge this run (empty MERGED_FROM): nothing runs, empty outputs"
new_repo
base_moves ui/NewTests.swift
run_suites report MERGED_FROM=
assert_noop
assert_context_contains "No base merge this run"

case_begin "an unfilled {{merged_from}} counts as no base merge"
new_repo
base_moves ui/NewTests.swift
run_suites report 'MERGED_FROM={{merged_from}}'
assert_noop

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

finish

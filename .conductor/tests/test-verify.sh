#!/usr/bin/env bash
# verify.sh: running the checks the plan names, with a stub cargo and a fake
# .conductor/tests/run.sh in each scratch repo (never the real suite). Which checks run for
# which changed files is `conductor pipeline verify-plan`'s decision, tested in Rust
# (conductor-verify/src/pipeline/verify_plan/tests.rs, #3706); the cases here run the plan
# end to end, one or more per plan field.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB_DIR=$(scratch_dir)
export CARGO_STUB_DIR="$STUB_DIR"
mkdir -p "$STUB_DIR/bin"
write_schema_versions_stub "$STUB_DIR/versions"
cat > "$STUB_DIR/bin/cargo" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$CARGO_STUB_DIR/calls"
case "$1" in
  metadata)
    # The workspace members: lines "name dir" in $CARGO_STUB_DIR/crates (dir relative to
    # the repo root, "." for a root package), else conductor-ai's. metadata_fail makes it fail.
    if [ -f "$CARGO_STUB_DIR/metadata_fail" ]; then
      echo "error: failed to parse manifest" >&2
      exit 101
    fi
    list="conductor-core conductor-core
conductor-cli conductor-cli
conductor-tui conductor-tui
conductor-server conductor-server"
    [ -f "$CARGO_STUB_DIR/crates" ] && list=$(cat "$CARGO_STUB_DIR/crates")
    printf '%s\n' "$list" | jq -R -s --arg root "$PWD" '{workspace_root: $root, packages: (split("\n") | map(select(. != "") | split(" ") | {name: .[0], manifest_path: (if .[1] == "." then $root + "/Cargo.toml" else $root + "/" + .[1] + "/Cargo.toml" end)}))}'
    exit 0
    ;;
  build)
    # bump_schema: the build "migrates" the real database, like a caller that
    # ran the branch build without isolation (#3469).
    if [ -f "$CARGO_STUB_DIR/bump_schema" ]; then
      sqlite3 "$CONDUCTOR_HOME/conductor.db" "UPDATE _conductor_meta SET value = '90' WHERE key = 'schema_version'"
    fi
    # bump_runkon_schema: the same, raising only runkon-queue's schema (#4110).
    if [ -f "$CARGO_STUB_DIR/bump_runkon_schema" ]; then
      sqlite3 "$CONDUCTOR_HOME/conductor.db" "INSERT INTO runkon_queue_schema_versions VALUES (8)"
    fi
    # slow_build: the build takes a second, so its time is at least 1 (#4166).
    [ -f "$CARGO_STUB_DIR/slow_build" ] && sleep 1
    if [ -f "$CARGO_STUB_DIR/fail_build" ]; then
      # build_errors: the file's content is the compiler output (several errors)
      if [ -f "$CARGO_STUB_DIR/build_errors" ]; then
        cat "$CARGO_STUB_DIR/build_errors"
      else
        echo "error: stub build failure"
      fi
      exit 1
    fi
    # The build of the conductor the script tests run (#4696), --message-format=json…: the
    # artifact line names $CARGO_STUB_DIR/conductor-bin, which new_repo writes.
    case " $* " in
      *" --bin conductor "*"--message-format=json"*)
        printf '{"reason":"compiler-artifact","target":{"name":"conductor","kind":["bin"]},"executable":"%s"}\n' "$CARGO_STUB_DIR/conductor-bin"
        ;;
    esac
    ;;
  test)
    # test --workspace --no-run, the compile gate (#4205): fail_no_run (or fail_build, the
    # code doesn't compile) makes it fail with build_errors; slow_build makes it take a second.
    # snap_new: `cargo test … --test <bin>`, the build stage's pending-snapshot check,
    # writes the .snap.new file the content names, relative to the repo (#4115).
    case "$*" in
      *" --test "*)
        [ -f "$CARGO_STUB_DIR/snap_new" ] && printf 'new rendering\n' > "$PWD/$(cat "$CARGO_STUB_DIR/snap_new")"
        ;;
      *--no-run*)
        [ -f "$CARGO_STUB_DIR/slow_build" ] && sleep 1
        if [ -f "$CARGO_STUB_DIR/fail_no_run" ] || [ -f "$CARGO_STUB_DIR/fail_build" ]; then
          if [ -f "$CARGO_STUB_DIR/build_errors" ]; then
            cat "$CARGO_STUB_DIR/build_errors"
          else
            echo "error: stub build failure"
          fi
          exit 101
        fi
        ;;
    esac
    ;;
  nextest)
    # Every call has -E 'package(<crate>)' (#4205). One with a filter AND-ed to it
    # (' & (') is a rerun of changed tests (#3485) or a [path_tests] run (#4204): count it,
    # and fail on the call numbered in flaky_on, naming the test in flaky_name with the
    # status in flaky_status (default FAIL).
    case "$*" in
      *" & ("*)
        n=$(( $(cat "$CARGO_STUB_DIR/rerun_count" 2>/dev/null || echo 0) + 1 ))
        echo "$n" > "$CARGO_STUB_DIR/rerun_count"
        if [ -f "$CARGO_STUB_DIR/flaky_on" ] && [ "$(cat "$CARGO_STUB_DIR/flaky_on")" = "$n" ]; then
          echo "        $(cat "$CARGO_STUB_DIR/flaky_status" 2>/dev/null || echo FAIL) [   0.1s] conductor-core m::tests::$(cat "$CARGO_STUB_DIR/flaky_name" 2>/dev/null || echo new_test)"
          echo "assertion \`left == right\` failed"
          exit 100
        fi
        if [ -f "$CARGO_STUB_DIR/empty_filter" ]; then
          case "$*" in *--no-tests=pass*) exit 0 ;; esac
          echo "error: no tests to run"
          exit 4
        fi
        exit 0
        ;;
    esac
    # pass_nextest: the file's content is the nextest output; exit zero (#3535)
    if [ -f "$CARGO_STUB_DIR/pass_nextest" ]; then
      cat "$CARGO_STUB_DIR/pass_nextest"
      exit 0
    fi
    # fail_nextest: the file's content is the nextest output; exit non-zero
    if [ -f "$CARGO_STUB_DIR/fail_nextest" ]; then
      cat "$CARGO_STUB_DIR/fail_nextest"
      exit 100
    fi
    ;;
  run)
    case "$*" in
      *"pipeline schema-versions") exec "$CARGO_STUB_DIR/versions" ;;
      *--dry-run*)
        # workflow validate <name> --dry-run: the smoke call from smoke-workflows.sh
        name=$(printf '%s\n' "$*" | sed -n -E 's/.* validate ([^ ]+) --dry-run.*/\1/p')
        if [ -f "$CARGO_STUB_DIR/fail_smoke" ]; then
          echo "{\"workflow\":\"${name}\",\"status\":\"fail\",\"run_id\":\"01TESTFAIL\",\"stopped_at\":{\"workflow\":\"${name}\",\"step\":\"s\",\"kind\":\"failed\"},\"warnings\":[],\"error\":\"stub smoke failure\",\"missing_inputs\":[]}"
          exit 1
        fi
        echo "{\"workflow\":\"${name}\",\"status\":\"pass\",\"run_id\":\"01TESTPASS\",\"stopped_at\":{\"workflow\":\"${name}\",\"step\":\"a\",\"kind\":\"agent\"},\"warnings\":[],\"error\":null,\"missing_inputs\":[]}"
        ;;
      *)
        # validate_fail: the file's content is the validate output; exit non-zero
        if [ -f "$CARGO_STUB_DIR/validate_fail" ]; then
          cat "$CARGO_STUB_DIR/validate_fail"
          exit 1
        fi
        echo "${CONDUCTOR_HOME:-}|${CONDUCTOR_DB_PATH-unset}" > "$CARGO_STUB_DIR/validate_env"
        echo "1/1 workflow(s) passed" ;;
    esac
    ;;
esac
exit 0
STUB
chmod +x "$STUB_DIR/bin/cargo"
# The installed `conductor`, used when a repo's config doesn't name another command.
cat > "$STUB_DIR/bin/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $*" >> "$CARGO_STUB_DIR/calls"
case "$*" in
  *--dry-run*)
    name=$(printf '%s\n' "$*" | sed -n -E 's/.* validate ([^ ]+) --dry-run.*/\1/p')
    echo "{\"workflow\":\"${name}\",\"status\":\"pass\",\"run_id\":\"01TESTPASS\",\"stopped_at\":null,\"warnings\":[],\"error\":null,\"missing_inputs\":[]}"
    ;;
  *) echo "1/1 workflow(s) passed" ;;
esac
STUB
chmod +x "$STUB_DIR/bin/conductor"
export PATH="$STUB_DIR/bin:$PATH"

# new_repo FAKE_RUN_BODY — scratch repo on main with a committed fake run.sh;
# switches to a feature branch and cd's into the repo.
# The verify config every scratch repo gets unless a case sets REPO_CONFIG: a copy of
# conductor-ai's .conductor/verify.toml (written here, so the packaged base, which
# leaves the real file out, still passes this test). REPO_CONFIG="" means no file.
CONDUCTOR_AI_CONFIG='conductor = "cargo run -q --bin conductor --"
crates = ["conductor-core", "conductor-cli", "conductor-tui", "conductor-server"]
templates = "conductor-core/templates"

[features]
conductor-core = ["test-helpers"]'
new_repo() {
  repo=$(scratch_repo)
  rm -f "$STUB_DIR/fail_build" "$STUB_DIR/fail_smoke" "$STUB_DIR/calls" "$STUB_DIR/bump_schema" "$STUB_DIR/bump_runkon_schema" "$STUB_DIR/validate_env" "$STUB_DIR/validate_fail" "$STUB_DIR/build_errors" "$STUB_DIR/fail_nextest" "$STUB_DIR/pass_nextest" "$STUB_DIR/rerun_count" "$STUB_DIR/flaky_on" "$STUB_DIR/flaky_name" "$STUB_DIR/flaky_status" "$STUB_DIR/empty_filter" "$STUB_DIR/crates" "$STUB_DIR/metadata_fail" "$STUB_DIR/slow_build" "$STUB_DIR/fail_no_run" "$STUB_DIR/snap_new"
  printf 'stub conductor binary\n' > "$STUB_DIR/conductor-bin"
  commit_file "$repo" .conductor/tests/run.sh "#!/usr/bin/env bash
touch \"\$PWD/ran-sentinel\"
$1" init
  [ -z "${REPO_CONFIG-${CONDUCTOR_AI_CONFIG}}" ] || commit_file "$repo" .conductor/verify.toml "${REPO_CONFIG-${CONDUCTOR_AI_CONFIG}}" config
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
}

PASSING='echo "PASS  a"; echo; echo "passed: 3, failed: 0"; exit 0'
FAILING='echo "PASS  a"; echo "FAIL  some case name"; echo "      expected 1, got 2"; echo; echo "passed: 1, failed: 1"; exit 1'

check_status() { # prints status of the pipeline script tests check, or "none"
  flow_output | jq -r '[.checks[] | select(.name == "pipeline script tests") | .status][0] // "none"'
}
build_status() {
  flow_output | jq -r '[.checks[] | select(.name == "cargo build") | .status][0] // "none"'
}

case_begin "script change runs the check and passes with the summary line"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "pass" "$(check_status)" "check status"
assert_jq '[.checks[] | select(.name == "pipeline script tests") | .summary][0] | contains("passed: 3")'

case_begin "failing fixture: has_failures with the case name"
new_repo "$FAILING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(check_status)" "check status"
assert_context_contains "some case name"

case_begin "runs even when cargo build fails"
new_repo "$PASSING"
touch "$STUB_DIR/fail_build"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "fail" "$(build_status)" "build status"
# Wanted difference (#4114, "the run stops at the first failed stage"): the script tests are in
# the test stage, which a run of every stage no longer reaches after a failed build. They still
# run after a failed build when the test stage runs on its own.
assert_eq "none" "$(check_status)" "check status"
assert_jq '[.stages[] | .status] == ["fail", "not_run", "not_run", "not_run"]'
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_eq "pass" "$(check_status)" "check status (--stage test)"

# Only the affected fixture files (#4275): run.sh gets the test files a change can affect and a
# RUN_JOBS share. The fake run.sh records its arguments and RUN_JOBS.
RECORDING='printf "%s\n" "$@" > "$CARGO_STUB_DIR/run_args"; echo "${RUN_JOBS:-unset}" > "$CARGO_STUB_DIR/run_jobs"; echo "PASS  a"; echo; echo "passed: 1, failed: 0"; exit 0'
script_summary() {
  flow_output | jq -r '[.checks[] | select(.name == "pipeline script tests") | .summary][0] // ""'
}
# new_selection_repo: new_repo with two test files on main, one of which runs foo.sh.
new_selection_repo() {
  new_repo "$RECORDING"
  rm -f "$STUB_DIR/run_args" "$STUB_DIR/run_jobs"
  git -C "$repo" checkout -q main
  commit_file "$repo" .conductor/scripts/foo.sh "echo foo" base
  commit_file "$repo" .conductor/tests/test-foo.sh "run_script foo.sh" base
  commit_file "$repo" .conductor/tests/test-bar.sh "true" base
  git -C "$repo" checkout -q -B feature
}

case_begin "a script change runs only the test files that reference it, with a RUN_JOBS share"
new_selection_repo
commit_file "$repo" .conductor/scripts/foo.sh "echo changed" change
run_script verify.sh FEATURE_BASE_BRANCH=main RUN_JOBS=
assert_exit 0
assert_eq "pass" "$(check_status)" "check status"
assert_eq "test-foo.sh" "$(cat "$STUB_DIR/run_args")" "run.sh arguments"
got_jobs=$(cat "$STUB_DIR/run_jobs")
[[ "$got_jobs" =~ ^[0-9]+$ ]] && [ "$got_jobs" -ge 2 ] || fail "RUN_JOBS should be a share of at least 2, got '$got_jobs'"
summary=$(script_summary)
[[ "$summary" == "passed: 1, failed: 0; "* ]] || fail "summary should start with run.sh's line: $summary"
[[ "$summary" == *"; 1 of 2 files: .conductor/scripts/foo.sh → test-foo.sh; RUN_JOBS=$got_jobs" ]] \
  || fail "summary should name the selection and RUN_JOBS=$got_jobs: $summary"

case_begin "a RUN_JOBS already set is kept"
new_selection_repo
commit_file "$repo" .conductor/scripts/foo.sh "echo changed" change
run_script verify.sh FEATURE_BASE_BRANCH=main RUN_JOBS=5
assert_eq "5" "$(cat "$STUB_DIR/run_jobs")" "RUN_JOBS"
[[ "$(script_summary)" == *"RUN_JOBS=5"* ]] || fail "summary should name RUN_JOBS=5: $(script_summary)"

case_begin "a script no test names runs every test file"
new_selection_repo
commit_file "$repo" .conductor/scripts/other.sh "echo other" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "pass" "$(check_status)" "check status"
assert_eq "" "$(cat "$STUB_DIR/run_args")" "run.sh arguments"
[[ "$(script_summary)" == *"all: .conductor/scripts/other.sh maps to no test file"* ]] \
  || fail "summary should say all: $(script_summary)"

# The near script tests before the PR (#4773): with script_tests_before_pr = "near", ticket-to-pr's
# first verify (VERIFY_BEFORE_PR) runs only the test files near the change. foo.sh has its own test
# test-foo.sh; test-bar.sh runs it too, so it is affected but not near; test-script-lint.sh is a
# rule check, near to any pipeline change. CI's workflow says what it ran, as "quick" needs.
NEAR_CONFIG="script_tests_before_pr = \"near\"
checks_after_review = \"quick\"
${CONDUCTOR_AI_CONFIG}"
near_status() { # status of the near script tests check, or "none"
  flow_output | jq -r '[.checks[] | select(.name == "pipeline script tests (near)") | .status][0] // "none"'
}
near_summary() {
  flow_output | jq -r '[.checks[] | select(.name == "pipeline script tests (near)") | .summary][0] // ""'
}
new_near_repo() { # CONFIG
  REPO_CONFIG="$1" new_repo "$RECORDING"
  rm -f "$STUB_DIR/run_args" "$STUB_DIR/run_jobs"
  git -C "$repo" checkout -q main
  commit_file "$repo" .github/workflows/ci.yml 'jobs:
  scripts:
    steps:
      - run: .conductor/tests/run.sh
      - name: "ran: pipeline script tests"
        run: echo ran' base
  commit_file "$repo" .conductor/scripts/foo.sh "echo foo" base
  commit_file "$repo" .conductor/tests/test-foo.sh "run_script foo.sh" base
  commit_file "$repo" .conductor/tests/test-bar.sh "run_script foo.sh" base
  commit_file "$repo" .conductor/tests/test-script-lint.sh "true" base
  git -C "$repo" checkout -q -B feature
  commit_file "$repo" .conductor/scripts/foo.sh "echo changed" change
}

case_begin "near: the first verify runs the near files and says how many were left to CI (#4773)"
new_near_repo "$NEAR_CONFIG"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test VERIFY_BEFORE_PR=true
assert_exit 0
assert_no_markers
assert_eq "test-foo.sh
test-script-lint.sh" "$(cat "$STUB_DIR/run_args")" "run.sh arguments"
assert_eq "pass" "$(near_status)" "near check status"
assert_eq "none" "$(check_status)" "no pass of pipeline script tests"
[[ "$(near_summary)" == "2 near files passed; 1 left to CI; passed: 1, failed: 0; RUN_JOBS="* ]] \
  || fail "the summary should say what was left to CI: $(near_summary)"

case_begin "near: a later verify on the same commit runs every affected file, as pipeline script tests (#4773)"
new_near_repo "$NEAR_CONFIG"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test VERIFY_BEFORE_PR=true
assert_eq "pass" "$(near_status)" "the first verify's near check"
rm -f "$STUB_DIR/run_args"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_exit 0
assert_eq "test-bar.sh
test-foo.sh" "$(cat "$STUB_DIR/run_args")" "run.sh arguments"
assert_eq "pass" "$(check_status)" "check status"
assert_eq "none" "$(near_status)" "no near check"

case_begin "near: without the setting VERIFY_BEFORE_PR changes nothing (#4773)"
new_near_repo "$CONDUCTOR_AI_CONFIG"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test VERIFY_BEFORE_PR=true
assert_exit 0
assert_eq "test-bar.sh
test-foo.sh" "$(cat "$STUB_DIR/run_args")" "run.sh arguments"
assert_eq "pass" "$(check_status)" "check status"
assert_eq "none" "$(near_status)" "no near check"
[[ "$(script_summary)" == "passed: 1, failed: 0; 2 of 3 files: "* ]] || fail "the summary as before: $(script_summary)"

# precheck-tests is gone from the callers (#4115): the build stage finds a pending insta
# snapshot, and verify.wf sends it to fix-verify.
case_begin "build stage: a pending insta snapshot fails it, naming the snapshot"
new_repo "$PASSING"
commit_file "$repo" conductor-core/tests/snapshots/golden__case.snap "old rendering" base
git -C "$repo" branch -f main HEAD
commit_file "$repo" conductor-core/src/lib.rs "fn x() {}" change
echo "conductor-core/tests/snapshots/golden__case.snap.new" > "$STUB_DIR/snap_new"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=build
assert_exit 0
assert_marker has_failures
assert_jq '.stage == "build"'
assert_jq '[.checks[] | select(.name == "pending snapshots") | .status][0] == "fail"'
assert_jq '.failures | index("pending snapshots: conductor-core/tests/snapshots/golden__case.snap") != null'
assert_context_contains "1 insta snapshot(s) changed"
assert_context_contains "new rendering"
rm -f "$STUB_DIR/snap_new"

smoke_status() { # status of the workflow smokes check, or "none"
  flow_output | jq -r '[.checks[] | select(.name == "workflow smokes") | .status][0] // "none"'
}

case_begin "a .wf change runs the smokes and records the run ID"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "pass" "$(smoke_status)" "smokes status"
assert_jq '.smokes | length == 1 and .[0].workflow == "x" and .[0].status == "pass" and .[0].run_id == "01TESTPASS"'

case_begin "a failing smoke is a failed check and names the workflow and run"
new_repo "$PASSING"
touch "$STUB_DIR/fail_smoke"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(smoke_status)" "smokes status"
assert_context_contains "x (changed) run 01TESTFAIL"
assert_jq '.smokes[0].status == "fail"'

# #3692: a pipe into `grep -q` under pipefail read a match as no match when grep exited
# before the writer was done (SIGPIPE, 141), and verify-and-merge skipped the smokes of a .wf
# change. The decision is verify-plan's now (#3706); this keeps the regression end to end:
# the .wf change comes first in the change list and ~270 KiB of untracked paths follow, far
# more than a pipe holds.
case_begin "a .wf change before a change list larger than a pipe buffer still validates and smokes"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
mkdir -p "$repo/docs/pad"
(cd "$repo/docs/pad" && awk 'BEGIN { for (i = 1; i <= 4000; i++) printf "padding-for-a-change-list-larger-than-a-pipe-buffer-%05d.md\n", i }' | xargs touch) \
  || die "padding files not created"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "pass" "$(smoke_status)" "smokes status"
assert_jq '.smokes[0].workflow == "x"'
assert_jq '[.checks[] | select(.name == "conductor workflow validate") | .status][0] == "pass"'

case_begin "smokes are skipped when cargo build fails"
new_repo "$PASSING"
touch "$STUB_DIR/fail_build"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
# Wanted difference (#4114, "the run stops at the first failed stage"): a run of every stage
# stops at the failed build, so the smokes aren't recorded; the test stage on its own, after
# the failed build stage for the same commit, records them as skipped, as before.
assert_eq "none" "$(smoke_status)" "smokes status"
assert_jq '.smokes == []'
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_eq "skipped" "$(smoke_status)" "smokes status (--stage test)"
assert_jq '.smokes == []'

case_begin "a .wf change smokes the workflows that call it, with the plan's reasons"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" base
commit_file "$repo" .conductor/workflows/caller.wf "workflow caller {
  do {
    call workflow x
  }
}" base
git -C "$repo" branch -f main HEAD
commit_file "$repo" .conductor/workflows/x.wf "workflow x {
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "pass" "$(smoke_status)" "smokes status"
assert_jq '[.smokes[] | "\(.workflow) \(.reason) \(.status)"] == ["x changed pass", "caller calls x pass"]'

case_begin "an unknown diff checks every crate, validates, runs the script tests and names the skipped smokes"
new_repo "$PASSING"
commit_file "$repo" README.md "hi" change
run_script verify.sh FEATURE_BASE_BRANCH=no-such-branch
assert_exit 0
assert_no_markers
assert_stderr_contains "could not find the merge base with no-such-branch"
assert_stderr_contains "; checking every crate"
assert_jq '[.checks[] | select(.name | startswith("cargo nextest")) | .name] == ["cargo nextest -p conductor-core", "cargo nextest -p conductor-cli", "cargo nextest -p conductor-tui", "cargo nextest -p conductor-server"]'
assert_jq '[.checks[] | select(.name == "conductor workflow validate") | .status][0] == "pass"'
assert_eq "pass" "$(check_status)" "script tests status"
assert_jq '[.checks[] | select(.name == "workflow smokes")][0] | .status == "skipped" and .summary == "not run: could not list the changed files"'
assert_jq '[.checks[] | select(.name == "flaky tests")][0].summary | contains("no merge base")'

case_begin "a conductor without pipeline verify fails, naming 0.38.0"
new_repo "$PASSING"
commit_file "$repo" README.md "hi" change
OLD_CONDUCTOR=$(scratch_dir)
cat > "$OLD_CONDUCTOR/conductor" <<SHIM
#!/usr/bin/env bash
case "\$2" in verify) echo "error: unrecognized subcommand '\$2'" >&2; exit 2 ;; esac
exec "${VERIFY_CONFIG_CONDUCTOR:?run.sh sets it}" "\$@"
SHIM
chmod +x "$OLD_CONDUCTOR/conductor"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CONFIG_CONDUCTOR="$OLD_CONDUCTOR/conductor"
assert_exit_nonzero
assert_stderr_contains "older than 0.38.0"
assert_stderr_contains "install conductor 0.38.0 or later"
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"

# A conductor that SIGTERM stops (a shutdown, #4767): on `pipeline verify`, or with SIG_PROBE on
# its `--help` probe too. It kills itself, as a process the signal reached does.
SIG_CONDUCTOR=$(scratch_dir)
cat > "$SIG_CONDUCTOR/conductor" <<'SHIM'
#!/usr/bin/env bash
if [ "$3" = "--help" ]; then
  [ -z "${SIG_PROBE:-}" ] || kill -TERM $$
  echo "Usage: conductor pipeline verify [--stage <STAGE>]"
  exit 0
fi
echo "verify: stopped by signal 15" >&2
kill -TERM $$
SHIM
chmod +x "$SIG_CONDUCTOR/conductor"

case_begin "a pipeline verify stopped by SIGTERM exits 143 with no has_failures (#4767)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$SIG_CONDUCTOR/conductor" VERIFY_STAGE=test
assert_exit 143
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"
assert_stdout_not_contains "has_failures"

case_begin "a pipeline verify probe stopped by SIGTERM exits 143 with no has_failures (#4767)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$SIG_CONDUCTOR/conductor" SIG_PROBE=1 VERIFY_STAGE=test
assert_exit 143
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"
assert_stdout_not_contains "has_failures"
assert_stderr_contains "stopped by a signal"

# A shim that logs the arguments verify.sh passes and answers with a passing device result;
# NO_DEFER_HELP drops `--defer` from its help, as a conductor older than 0.39.0 (#4117), and
# NO_PASSED_HELP drops `--passed-suites`, as a conductor older than 0.45.0 (#4410), and
# NO_EARLY_HELP drops `--early`, as a conductor older than 0.47.0 (#4470), and NO_ON_BASE_HELP
# drops `--device-on-base`, as a conductor older than 0.47.0 (#4492), and NO_BEFORE_PR_HELP drops
# `--before-pr`, as a conductor older than 0.53.2 (#4773).
ARGS_CONDUCTOR=$(scratch_dir)
cat > "$ARGS_CONDUCTOR/conductor" <<'SHIM'
#!/usr/bin/env bash
if [ "$3" = "--help" ]; then
  if [ -n "${NO_DEFER_HELP:-}" ]; then echo "Usage: conductor pipeline verify [--stage <STAGE>]"; else echo "Usage: conductor pipeline verify [--stage <STAGE>] [--defer]"; fi
  [ -n "${NO_PASSED_HELP:-}" ] || echo "      --passed-suites <JSON>"
  [ -n "${NO_EARLY_HELP:-}" ] || echo "      --early"
  [ -n "${NO_ON_BASE_HELP:-}" ] || echo "      --device-on-base"
  [ -n "${NO_BEFORE_PR_HELP:-}" ] || echo "      --before-pr"
  exit 0
fi
echo "$*" > "$ARGS_LOG"
echo '<<<FLOW_OUTPUT>>>'
echo '{"markers": [], "context": "PASS", "passed": true, "checks": [], "failures": [], "failure_count": 0, "stage": "device"}'
echo '<<<END_FLOW_OUTPUT>>>'
SHIM
chmod +x "$ARGS_CONDUCTOR/conductor"

case_begin "VERIFY_DEFER passes --defer to the command (#4117)"
new_repo "$PASSING"
for v in true 1; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_DEFER=$v
  assert_exit 0
  assert_eq "pipeline verify --stage device --defer" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_DEFER=$v)"
done
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_DEFER=false
assert_eq "pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_DEFER=false)"

case_begin "VERIFY_DEFER with a conductor older than 0.39.0 runs the stage, with a warning (#4117)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" NO_DEFER_HELP=1 VERIFY_STAGE=device VERIFY_DEFER=true
assert_exit 0
assert_eq "pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the arguments"
assert_stderr_contains "older than 0.39.0"
assert_jq '.passed'

case_begin "VERIFY_EARLY passes --early to the command for the device stage only (#4470)"
new_repo "$PASSING"
for v in true 1; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_EARLY=$v
  assert_exit 0
  assert_eq "pipeline verify --stage device --early" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_EARLY=$v)"
done
for v in false ""; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device "VERIFY_EARLY=$v"
  assert_exit 0
  assert_eq "pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_EARLY=$v)"
done
# Another stage ignores it: the command refuses --early without --stage device.
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=test VERIFY_EARLY=true
assert_exit 0
assert_eq "pipeline verify --stage test" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_STAGE=test)"

case_begin "VERIFY_EARLY with a conductor older than 0.47.0 runs the full device stage, with a warning (#4470)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" NO_EARLY_HELP=1 VERIFY_STAGE=device VERIFY_EARLY=true
assert_exit 0
assert_eq "pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the arguments"
assert_stderr_contains "older than 0.47.0"
assert_stderr_contains "running the full device stage"
assert_jq '.passed'

case_begin "VERIFY_DEVICE_ON_BASE passes --device-on-base for every stage or the device stage only (#4492)"
new_repo "$PASSING"
for v in true 1; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_DEVICE_ON_BASE=$v
  assert_exit 0
  assert_eq "pipeline verify --device-on-base" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_DEVICE_ON_BASE=$v)"
done
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_DEVICE_ON_BASE=true
assert_eq "pipeline verify --stage device --device-on-base" "$(cat "$TEST_TMP/args")" "the arguments (device stage)"
for v in false ""; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" "VERIFY_DEVICE_ON_BASE=$v"
  assert_exit 0
  assert_eq "pipeline verify" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_DEVICE_ON_BASE=$v)"
  case "$STDERR" in *device-on-base*) fail "a warning for VERIFY_DEVICE_ON_BASE=$v: $STDERR" ;; esac
done
# Another stage, the summary, a deferral or an early check ignore it: the command refuses those.
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=test VERIFY_DEVICE_ON_BASE=true
assert_eq "pipeline verify --stage test" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_STAGE=test)"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_DEFER=true VERIFY_DEVICE_ON_BASE=true
assert_eq "pipeline verify --stage device --defer" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_DEFER)"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_EARLY=true VERIFY_DEVICE_ON_BASE=true
assert_eq "pipeline verify --stage device --early" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_EARLY)"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_SUMMARY=1 VERIFY_DEVICE_ON_BASE=true
assert_eq "pipeline verify --summary" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_SUMMARY)"

case_begin "VERIFY_DEVICE_ON_BASE with a conductor older than 0.47.0 runs the device stage, with a warning (#4492)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" NO_ON_BASE_HELP=1 VERIFY_DEVICE_ON_BASE=true
assert_exit 0
assert_eq "pipeline verify" "$(cat "$TEST_TMP/args")" "the arguments"
assert_stderr_contains "older than 0.47.0"
assert_stderr_contains "running the device stage instead of leaving it to the base branch"
assert_jq '.passed'

case_begin "VERIFY_BEFORE_PR passes --before-pr for every stage or the test stage only (#4773)"
new_repo "$PASSING"
for v in true 1; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=test VERIFY_BEFORE_PR=$v
  assert_exit 0
  assert_eq "pipeline verify --stage test --before-pr" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_BEFORE_PR=$v)"
done
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_BEFORE_PR=true
assert_eq "pipeline verify --before-pr" "$(cat "$TEST_TMP/args")" "the arguments (every stage)"
for v in false ""; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=test "VERIFY_BEFORE_PR=$v"
  assert_exit 0
  assert_eq "pipeline verify --stage test" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_BEFORE_PR=$v)"
  case "$STDERR" in *before-pr*) fail "a warning for VERIFY_BEFORE_PR=$v: $STDERR" ;; esac
done
# Another stage and the summary ignore it: the command refuses those.
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device VERIFY_BEFORE_PR=true
assert_eq "pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_STAGE=device)"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" VERIFY_SUMMARY=1 VERIFY_BEFORE_PR=true
assert_eq "pipeline verify --summary" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_SUMMARY)"

case_begin "VERIFY_BEFORE_PR with a conductor older than 0.53.2 runs every affected file, with a warning (#4773)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" NO_BEFORE_PR_HELP=1 VERIFY_STAGE=test VERIFY_BEFORE_PR=true
assert_exit 0
assert_eq "pipeline verify --stage test" "$(cat "$TEST_TMP/args")" "the arguments"
assert_stderr_contains "older than 0.53.2"
assert_stderr_contains "running every affected pipeline script test"
assert_jq '.passed'

case_begin "VERIFY_PASSED_SUITES passes --passed-suites to the command (#4410)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" 'VERIFY_PASSED_SUITES={"run":"r1"}'
assert_exit 0
assert_eq 'pipeline verify --passed-suites {"run":"r1"}' "$(cat "$TEST_TMP/args")" "the arguments"
for v in ""; do
  run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" "VERIFY_PASSED_SUITES=$v"
  assert_exit 0
  assert_eq "pipeline verify" "$(cat "$TEST_TMP/args")" "the arguments (VERIFY_PASSED_SUITES=$v)"
  case "$STDERR" in *passed-suites*) fail "a warning for VERIFY_PASSED_SUITES=$v: $STDERR" ;; esac
done

case_begin "VERIFY_PASSED_SUITES with a conductor older than 0.45.0 runs the suites again, with a warning (#4410)"
new_repo "$PASSING"
run_script verify.sh VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" ARGS_LOG="$TEST_TMP/args" NO_PASSED_HELP=1 'VERIFY_PASSED_SUITES={"run":"r1"}'
assert_exit 0
assert_eq "pipeline verify" "$(cat "$TEST_TMP/args")" "the arguments"
assert_stderr_contains "older than 0.45.0"
assert_jq '.passed'

# who_conductor DIR NAME — a conductor shim in DIR that answers `pipeline verify` with a passing
# result and writes "NAME ARGS" to $ARGS_LOG.
who_conductor() {
  mkdir -p "$1"
  cat > "$1/conductor" <<SHIM
#!/usr/bin/env bash
if [ "\$3" = "--help" ]; then echo "Usage: conductor pipeline verify [--stage <STAGE>]"; exit 0; fi
echo "$2 \$*" > "\$ARGS_LOG"
echo '<<<FLOW_OUTPUT>>>'
echo '{"markers": [], "context": "PASS $2", "passed": true, "checks": [], "failures": [], "failure_count": 0, "stage": "device"}'
echo '<<<END_FLOW_OUTPUT>>>'
SHIM
  chmod +x "$1/conductor"
}
WHO_DIR=$(scratch_dir)
who_conductor "$WHO_DIR/installed" installed
who_conductor "$WHO_DIR/build" build
WHO_PATH="$WHO_DIR/installed:$PATH"

case_begin "CONDUCTOR_BRANCH_BUILD answers pipeline verify before the installed conductor, and the log names it (#4752)"
new_repo "$PASSING"
run_script verify.sh -u VERIFY_CONFIG_CONDUCTOR PATH="$WHO_PATH" ARGS_LOG="$TEST_TMP/args" \
  CONDUCTOR_BRANCH_BUILD="$WHO_DIR/build/conductor" VERIFY_STAGE=device
assert_exit 0
assert_eq "build pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the binary that ran"
assert_stderr_contains "verify: pipeline verify answered by $WHO_DIR/build/conductor"
assert_jq '.context == "PASS build"'

case_begin "the installed conductor answers pipeline verify when CONDUCTOR_BRANCH_BUILD is unset or can't be started (#4752)"
new_repo "$PASSING"
run_script verify.sh -u VERIFY_CONFIG_CONDUCTOR -u CONDUCTOR_BRANCH_BUILD PATH="$WHO_PATH" ARGS_LOG="$TEST_TMP/args" VERIFY_STAGE=device
assert_exit 0
assert_eq "installed pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "unset: the binary that ran"
case "$STDERR" in *"answered by"*) fail "unset: no binary was chosen, so nothing is logged; stderr: $STDERR" ;; esac
printf '#!/usr/bin/env bash\nexit 0\n' > "$WHO_DIR/not-executable"
for b in "$WHO_DIR/missing/conductor" "$WHO_DIR/not-executable" "$WHO_DIR"; do
  rm -f "$TEST_TMP/args"
  run_script verify.sh -u VERIFY_CONFIG_CONDUCTOR PATH="$WHO_PATH" ARGS_LOG="$TEST_TMP/args" \
    CONDUCTOR_BRANCH_BUILD="$b" VERIFY_STAGE=device
  assert_exit 0
  assert_eq "installed pipeline verify --stage device" "$(cat "$TEST_TMP/args" 2>/dev/null)" "$b: the binary that ran"
  assert_stderr_contains "verify: pipeline verify answered by conductor"
done
rm -f "$TEST_TMP/args"
run_script verify.sh -u VERIFY_CONFIG_CONDUCTOR PATH="$WHO_PATH" ARGS_LOG="$TEST_TMP/args" \
  CONDUCTOR_BRANCH_BUILD="$OLD_CONDUCTOR/conductor" VERIFY_STAGE=device
assert_exit 0
assert_eq "installed pipeline verify --stage device" "$(cat "$TEST_TMP/args" 2>/dev/null)" "a build without pipeline verify: the binary that ran"
assert_stderr_contains "verify: pipeline verify answered by conductor"

case_begin "VERIFY_CONFIG_CONDUCTOR still wins over CONDUCTOR_BRANCH_BUILD in verify.sh (#4752)"
new_repo "$PASSING"
run_script verify.sh PATH="$WHO_PATH" ARGS_LOG="$TEST_TMP/args" VERIFY_CONFIG_CONDUCTOR="$ARGS_CONDUCTOR/conductor" \
  CONDUCTOR_BRANCH_BUILD="$WHO_DIR/build/conductor" VERIFY_STAGE=device
assert_exit 0
assert_eq "pipeline verify --stage device" "$(cat "$TEST_TMP/args")" "the binary that ran"
case "$STDERR" in *"answered by"*) fail "nothing is chosen, so nothing is logged; stderr: $STDERR" ;; esac

case_begin "a conductor that fails the probe for another reason reports that error, not 'too old'"
new_repo "$PASSING"
BROKEN_CONDUCTOR=$(scratch_dir)
cat > "$BROKEN_CONDUCTOR/conductor" <<'SHIM'
#!/usr/bin/env bash
echo "error: database schema is newer than this binary" >&2
exit 1
SHIM
chmod +x "$BROKEN_CONDUCTOR/conductor"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CONFIG_CONDUCTOR="$BROKEN_CONDUCTOR/conductor"
assert_exit 0
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "verify runner")][0].summary | contains("database schema is newer")'
assert_jq '[.checks[] | select(.name == "verify runner")][0].summary | contains("older than 0.38.0") | not'

case_begin "a missing conductor binary is named in the verify runner check"
new_repo "$PASSING"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CONFIG_CONDUCTOR="/nonexistent/no-such-conductor"
assert_exit 0
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "verify runner")][0].summary | contains("/nonexistent/no-such-conductor") and contains("was not found")'

# --- the real database (#3469) -------------------------------------------------

case_begin "static validate runs in the caller's home and leaves an older-schema database unchanged"
new_repo "$PASSING"
commit_file "$repo" conductor-base/src/db_base/migrations.rs "pub const LATEST_SCHEMA_VERSION: u32 = 90;" migration
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
home=$(scratch_conductor_home 89)
before=$(cksum < "$home/conductor.db")
run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_HOME="$home" CONDUCTOR_DB_PATH="$home/conductor.db"
assert_jq '[.checks[] | select(.name == "conductor workflow validate") | .status][0] == "pass"'
assert_eq "$home" "$(cut -d'|' -f1 < "$STUB_DIR/validate_env")" "CONDUCTOR_HOME for validate"
# Every conductor binary drops a CONDUCTOR_DB_PATH that is just CONDUCTOR_HOME's own database
# (drop_redundant_db_path_env), so validate gets either the path or nothing: the same database.
db_seen=$(cut -d'|' -f2 < "$STUB_DIR/validate_env")
[ "$db_seen" = "$home/conductor.db" ] || [ "$db_seen" = unset ] \
  || fail "CONDUCTOR_DB_PATH for validate: expected [$home/conductor.db] or unset, got [$db_seen]"
assert_eq "89" "$(sqlite3 -readonly "$home/conductor.db" "SELECT value FROM _conductor_meta WHERE key = 'schema_version'")" "schema_version"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "database file checksum"
assert_jq '[.checks[] | select(.name == "conductor database schema")] | length == 0'

case_begin "validate failure with no FAIL line shows the log tail (schema newer than the build)"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
printf 'Error: database schema version 91 is newer than this binary supports (90)\n' > "$STUB_DIR/validate_fail"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "conductor workflow validate")][0].status == "fail"'
assert_context_contains "schema version 91 is newer than this binary"

case_begin "validate failure with FAIL lines shows them, not the log tail"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
printf 'FAIL  x: bad step\nnoise-tail-line\n' > "$STUB_DIR/validate_fail"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_context_contains "FAIL  x: bad step"
assert_jq '(.context | contains("noise-tail-line")) | not'

case_begin "validate-workflows runs validate in the caller's home"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
home=$(scratch_conductor_home 89)
run_script validate-workflows.sh BASE_BRANCH=main CONDUCTOR_HOME="$home"
assert_exit 0
assert_jq '.approved == true'
assert_eq "$home" "$(cut -d'|' -f1 < "$STUB_DIR/validate_env")" "CONDUCTOR_HOME for validate"

case_begin "tripwire: verify fails when the real schema changes during the run"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
home=$(scratch_conductor_home 89)
touch "$STUB_DIR/bump_schema"
run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_HOME="$home"
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "conductor database schema")][0] | .status == "fail" and (.summary | contains("89 to 90"))'
assert_context_contains "refuses to open"

case_begin "tripwire: verify fails when only a runkon schema changes, and names it"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
home=$(scratch_conductor_home 89 7 3)
touch "$STUB_DIR/bump_runkon_schema"
run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_HOME="$home"
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "conductor database schema")][0] | .status == "fail" and (.summary | contains("runkon-queue schema 7 to 8") and (contains("conductor schema") or contains("runkon-pool") | not))'

case_begin "tripwire: quiet and unrecorded when the schema is unchanged"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_HOME="$(scratch_conductor_home 89 7 3)"
assert_no_markers
assert_jq '[.checks[] | select(.name == "conductor database schema")] | length == 0'

case_begin "signature: several compile errors count one each, and nothing else runs"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
touch "$STUB_DIR/fail_build"
cat > "$STUB_DIR/build_errors" <<'ERR'
error[E0382]: borrow of moved value: `a`
  --> conductor-core/src/x.rs:10:5
error[E0382]: borrow of moved value: `b`
  --> conductor-core/src/x.rs:20:5
error[E0382]: borrow of moved value: `a`
  --> conductor-core/src/y.rs:30:9
error: aborting due to 3 previous errors
error: could not compile `conductor-core` (lib) due to 3 previous errors
ERR
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_jq '.failure_count == 3 and (.failures | length) == 3'
# Since #4205 the test-target build is the compile gate of a Rust change: no cargo build.
assert_jq '.failures | all(startswith("test targets compile: error[E0382]"))'
assert_jq '.failures | any(contains("conductor-core/src/y.rs:30:9"))'

case_begin "signature: failing tests count one each"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
printf '        FAIL [   0.1s] conductor-core mod::test_a\n        FAIL [   0.1s] conductor-core mod::test_b\n     Summary [   1s] 5 tests run: 3 passed, 2 failed\n' > "$STUB_DIR/fail_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_jq '.failure_count == 2'
assert_jq '.failures == ["cargo nextest -p conductor-core: conductor-core mod::test_a", "cargo nextest -p conductor-core: conductor-core mod::test_b"]'

case_begin "time limit: a test that timed out is named once, with the reason (#4131)"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
cat > "$STUB_DIR/fail_nextest" <<'LOG'
        PASS [   0.100s] (1/3) conductor-core mod::ok
        FAIL [   0.100s] (2/3) conductor-core mod::plain
        SLOW [> 60.000s] (---) conductor-core mod::hangs
        SLOW [>240.000s] (---) conductor-core mod::hangs
 TERMINATING [>300.000s] (---) conductor-core mod::hangs
     TIMEOUT [ 300.010s] (3/3) conductor-core mod::hangs
     Summary [ 300.020s] 3 tests run: 1 passed, 1 failed, 1 timed out, 0 skipped
        FAIL [   0.100s] (2/3) conductor-core mod::plain
     TIMEOUT [ 300.010s] (3/3) conductor-core mod::hangs
LOG
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_context_contains "conductor-core mod::hangs (timed out)"
assert_context_contains "conductor-core mod::plain"
assert_jq '.failure_count == 2'
assert_jq '.failures == ["cargo nextest -p conductor-core: conductor-core mod::hangs (timed out)", "cargo nextest -p conductor-core: conductor-core mod::plain"]'

case_begin "time limit: as many tests are named as nextest counts failed, each with its signal (#4131)"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
cat > "$STUB_DIR/fail_nextest" <<'LOG'
        PASS [   0.100s] ( 1/10) conductor-core mod::ok
     SIGTERM [   9.100s] ( 2/10) conductor-core mod::termed
     SIGKILL [   9.100s] ( 3/10) conductor-core mod::killed
     SIGABRT [   0.100s] ( 4/10) conductor-core mod::aborted
        FAIL [   0.100s] ( 5/10) conductor-core mod::plain
 FAIL + LEAK [   0.100s] ( 6/10) conductor-core mod::plain_leak
ABORT SIG 40 [   0.100s] ( 7/10) conductor-core mod::odd_signal
       XFAIL [   0.100s] ( 8/10) conductor-core mod::no_exec
TIMEOUT-PASS [   9.100s] ( 9/10) conductor-core mod::allowed_timeout
        LEAK [   0.100s] (10/10) conductor-core mod::leaks
     Summary [   9.200s] 10 tests run: 3 passed (1 leaky), 7 failed, 0 skipped
     SIGKILL [   9.100s] ( 3/10) conductor-core mod::killed
LOG
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
counted=$(sed -n -E 's/.* ([0-9]+) failed.*/\1/p' "$STUB_DIR/fail_nextest")
assert_eq "$counted" "$(flow_output | jq -r '.failure_count')" "tests named"
assert_jq '[.failures[] | sub("^cargo nextest -p conductor-core: conductor-core mod::"; "")] | sort == ["aborted (SIGABRT)", "killed (SIGKILL)", "no_exec (could not execute)", "odd_signal (signal 40)", "plain", "plain_leak", "termed (SIGTERM)"]'
assert_context_contains "conductor-core mod::termed (SIGTERM)"
assert_context_contains "conductor-core mod::killed (SIGKILL)"
assert_context_contains "conductor-core mod::aborted (SIGABRT)"

case_begin "time limit: a timed-out test is named even after more than 20 failures (#4131)"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
{
  for n in $(seq 10 34); do echo "        FAIL [   0.100s] conductor-core mod::t$n"; done
  echo "     TIMEOUT [ 300.010s] conductor-core mod::zz_hangs"
  echo "     Summary [ 300.020s] 26 tests run: 0 passed, 25 failed, 1 timed out, 0 skipped"
} > "$STUB_DIR/fail_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_context_contains "conductor-core mod::zz_hangs (timed out)"
assert_jq '.context | contains("mod::t28") and (contains("mod::t29") | not)'
assert_jq '.failure_count == 26'

case_begin "leaky: a passing run names the leaky test"
new_repo "$PASSING"
commit_file "$repo" conductor-cli/src/lib.rs "pub fn f() {}" change
printf '        PASS [   0.1s] (1/3) conductor-cli tests::a\n        LEAK [   0.105s] (2/3) conductor-cli tests::leaks_child\n     Summary [   1s] 3 tests run: 3 passed (1 leaky), 0 skipped\n' > "$STUB_DIR/pass_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-cli
assert_no_markers
assert_jq '.checks | any(.name == "cargo nextest -p conductor-cli" and .status == "pass" and (.summary | contains("(1 leaky: conductor-cli tests::leaks_child)")))'
assert_jq '.leaky == ["cargo nextest -p conductor-cli: conductor-cli tests::leaks_child"]'
assert_jq '.failures == []'

case_begin "leaky: a test listed twice is named once, names sorted"
new_repo "$PASSING"
commit_file "$repo" conductor-cli/src/lib.rs "pub fn f() {}" change
printf '        LEAK [   0.1s] (1/3) conductor-cli tests::b\n        LEAK [   0.1s] (2/3) conductor-cli tests::a\n     Summary [   1s] 3 tests run: 3 passed (2 leaky), 0 skipped\n        LEAK [   0.1s] conductor-cli tests::b\n' > "$STUB_DIR/pass_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-cli
assert_no_markers
assert_jq '.checks | any(.summary | contains("(2 leaky: conductor-cli tests::a, conductor-cli tests::b)"))'
assert_jq '(.leaky | length) == 2'

case_begin "leaky: more than 5 leaks show 5 names and +K more"
new_repo "$PASSING"
commit_file "$repo" conductor-cli/src/lib.rs "pub fn f() {}" change
printf '        LEAK [   0.1s] cli t1\n        LEAK [   0.1s] cli t2\n        LEAK [   0.1s] cli t3\n        LEAK [   0.1s] cli t4\n        LEAK [   0.1s] cli t5\n        LEAK [   0.1s] cli t6\n        LEAK [   0.1s] cli t7\n     Summary [   1s] 7 tests run: 7 passed (7 leaky), 0 skipped\n' > "$STUB_DIR/pass_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-cli
assert_no_markers
assert_jq '.checks | any(.summary | contains("cli t5, +2 more") and (contains("cli t6") | not))'
assert_jq '(.leaky | length) == 7'

case_begin "leaky: no leak line leaves the summary and leaky list empty"
new_repo "$PASSING"
commit_file "$repo" conductor-cli/src/lib.rs "pub fn f() {}" change
printf '        PASS [   0.1s] (1/3) conductor-cli tests::a\n     Summary [   1s] 3 tests run: 3 passed, 0 skipped\n' > "$STUB_DIR/pass_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-cli
assert_no_markers
assert_jq '.checks | any(.name == "cargo nextest -p conductor-cli" and .summary == "3 tests run: 3 passed, 0 skipped")'
assert_jq '.leaky == []'

case_begin "leaky: a failing run names its leaks, the signature lists only failures"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
printf '        FAIL [   0.1s] conductor-core mod::test_a\n        LEAK [   0.1s] conductor-core mod::leaks\n     Summary [   1s] 3 tests run: 2 passed (1 leaky), 1 failed\n' > "$STUB_DIR/fail_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_jq '.checks | any(.status == "fail" and (.summary | contains("1 leaky: conductor-core mod::leaks")))'
assert_jq '.failures == ["cargo nextest -p conductor-core: conductor-core mod::test_a"]'
assert_jq '.leaky == ["cargo nextest -p conductor-core: conductor-core mod::leaks"]'

case_begin "leaky: a LEAK-FAIL-only run names the test as failing"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/lib.rs "pub fn f() {}" change
printf '   LEAK-FAIL [   0.1s] (1/2) conductor-core mod::leaks\n     Summary [   1s] 2 tests run: 1 passed, 1 failed\n' > "$STUB_DIR/fail_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_jq '.context | contains("conductor-core mod::leaks") and (contains("without a test result") | not)'
assert_jq '.failures | any(contains("conductor-core mod::leaks"))'

case_begin "signature: a pass is empty"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_no_markers
assert_jq '.failures == [] and .failure_count == 0'

case_begin "signature: a skipped run is empty"
new_repo "$PASSING"
commit_file "$repo" README.md "hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_jq '.failures == [] and .failure_count == 0'

# --- The tested commit (#4022) ----------------------------------------------------------

case_begin "tested_sha: a clean tree records HEAD on a pass"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_no_markers
assert_eq "$(git rev-parse HEAD)" "$(flow_output | jq -r .tested_sha)" "tested_sha"

case_begin "tested_sha: a failing run records HEAD too"
new_repo "$FAILING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "$(git rev-parse HEAD)" "$(flow_output | jq -r .tested_sha)" "tested_sha"

case_begin "tested_sha: a run the plan skips records HEAD"
new_repo "$PASSING"
commit_file "$repo" README.md "hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "$(git rev-parse HEAD)" "$(flow_output | jq -r .tested_sha)" "tested_sha"

case_begin "tested_sha: uncommitted changes to tracked files record none"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
printf '%s\n' "echo changed" > "$repo/.conductor/scripts/foo.sh"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_jq 'has("tested_sha") and .tested_sha == ""'

case_begin "tested_sha: an untracked file doesn't count as a dirty tree"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
printf '%s\n' "scratch" > "$repo/untracked.txt"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "$(git rev-parse HEAD)" "$(flow_output | jq -r .tested_sha)" "tested_sha"

case_begin "tested_sha: a HEAD that moves during the run records none"
new_repo 'git commit -q --allow-empty -m moved; echo "passed: 1, failed: 0"; exit 0'
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
before=$(git rev-parse HEAD)
run_script verify.sh FEATURE_BASE_BRANCH=main
[ "$(git rev-parse HEAD)" != "$before" ] || fail "the fake suite did not move HEAD"
assert_jq 'has("tested_sha") and .tested_sha == ""'

case_begin "signature: a failing script test case is one entry"
new_repo "$FAILING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_jq '.failures == ["pipeline script tests: some case name"] and .failure_count == 1'

case_begin "signature: a failure with nothing to parse is the check name"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
printf 'Error: something odd\n' > "$STUB_DIR/validate_fail"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_jq '.failures == ["conductor workflow validate"]'

# --- flaky-test rerun (#3485) --------------------------------------------------

flaky_status() { # status of the flaky tests check, or "none"
  flow_output | jq -r '[.checks[] | select(.name == "flaky tests") | .status][0] // "none"'
}
base_on_main() { git -C "$repo" branch -f main HEAD; } # the "base" commit belongs to main, not the diff
# Every nextest call has -E since #4205; only a rerun has --retries 0.
rerun_calls() { grep -c -- '--retries 0' "$STUB_DIR/calls" 2>/dev/null || true; }
rerun_call_list() { grep -- '--retries 0' "$STUB_DIR/calls" 2>/dev/null || true; }

case_begin "flaky: a new test reruns 5 times and passes"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "pass" "$(flaky_status)" "flaky status"
assert_eq "5" "$(rerun_calls)" "rerun calls"
rerun_call_list | grep 'new_test' >/dev/null || fail "rerun expression does not name new_test"
[ "$(rerun_call_list | grep -c -- '--retries 0')" = "5" ] || fail "reruns must pass --retries 0"
assert_jq '[.checks[] | select(.name == "flaky tests") | .summary][0] | contains("passed 5 reruns")'

case_begin "flaky: a test that fails on rerun 3 of 5 fails verify with the test named"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
echo 3 > "$STUB_DIR/flaky_on"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(flaky_status)" "flaky status"
assert_context_contains "new_test"
assert_jq '[.checks[] | select(.name == "flaky tests") | .summary][0] | contains("rerun 3 of 5")'
assert_jq '.failures | index("flaky tests: conductor-core m::tests::new_test") != null'
assert_eq "3" "$(rerun_calls)" "the loop stops at the failing rerun"

case_begin "flaky: a rerun that times out names the test with the reason (#4131)"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
echo 2 > "$STUB_DIR/flaky_on"
echo TIMEOUT > "$STUB_DIR/flaky_status"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(flaky_status)" "flaky status"
assert_jq '.failures | index("flaky tests: conductor-core m::tests::new_test (timed out)") != null'
assert_context_contains "m::tests::new_test (timed out)"

case_begin "flaky: an edited line inside an existing test selects only that test"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "#[test]
fn first_test() {
    assert_eq!(1, 1);
}

#[test]
fn second_test() {
    assert_eq!(2, 2);
}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "#[test]
fn first_test() {
    assert_eq!(1, 1);
}

#[test]
fn second_test() {
    assert_eq!(2, 3 - 1);
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "pass" "$(flaky_status)" "flaky status"
rerun_call_list | grep 'second_test' >/dev/null || fail "second_test not selected"
rerun_call_list | grep 'first_test' >/dev/null && fail "first_test must not be selected"

case_begin "flaky: #[tokio::test] with a following attribute is found"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[tokio::test(flavor = \"multi_thread\")]
#[ignore]
async fn async_test() {
    assert!(true);
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_eq "pass" "$(flaky_status)" "flaky status"
first=$(rerun_call_list | head -n 1)
grep -q 'async_test' <<< "$first" || fail "async_test not selected"

case_begin "flaky: a Rust change with no test changes records no check"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "#[test]
fn some_test() {
    assert!(true);
}

fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "#[test]
fn some_test() {
    assert!(true);
}

fn helper() { let _ = 1; }" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_eq "none" "$(flaky_status)" "flaky status"
assert_eq "0" "$(rerun_calls)" "rerun calls"

case_begin "flaky: more changed tests than the limit is skipped"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn test_a() {
    assert!(true);
}

#[test]
fn test_b() {
    assert!(true);
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_RERUN_MAX_TESTS=1
assert_exit 0
assert_no_markers
assert_eq "skipped" "$(flaky_status)" "flaky status"
assert_eq "0" "$(rerun_calls)" "rerun calls"

case_begin "flaky: the time cap stops new reruns and still passes"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_RERUN_BUDGET=0
assert_exit 0
assert_eq "pass" "$(flaky_status)" "flaky status"
assert_eq "1" "$(rerun_calls)" "rerun calls"
assert_jq '[.checks[] | select(.name == "flaky tests") | .summary][0] | contains("time cap")'

# [flaky] budget (#4606), and its old name budget_secs, set the same time cap in the file.
for budget in 'budget = "0s"' 'budget_secs = 0'; do
  case_begin "flaky: [flaky] $budget in verify.toml stops new reruns as VERIFY_RERUN_BUDGET=0 does"
  REPO_CONFIG="$CONDUCTOR_AI_CONFIG

[flaky]
$budget"
  new_repo "$PASSING"
  commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
  base_on_main
  commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
  run_script verify.sh FEATURE_BASE_BRANCH=main
  assert_exit 0
  assert_eq "pass" "$(flaky_status)" "flaky status"
  assert_eq "1" "$(rerun_calls)" "rerun calls"
  assert_jq '[.checks[] | select(.name == "flaky tests") | .summary][0] | contains("time cap")'
  unset REPO_CONFIG
done

case_begin "flaky: a failing main nextest run skips the reruns"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
printf '        FAIL [   0.1s] conductor-core mod::test_a\n     Summary [   1s] 1 tests run: 0 passed, 1 failed\n' > "$STUB_DIR/fail_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "none" "$(flaky_status)" "flaky status"

case_begin "flaky: a rerun filter that matches no tests fails instead of passing"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
touch "$STUB_DIR/empty_filter"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(flaky_status)" "flaky status"
assert_context_contains "matched no tests"

case_begin "flaky: a failing git diff skips the check with a reason, not silently"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
GIT_SHIM=$(scratch_dir)
REAL_GIT=$(command -v git)
cat > "$GIT_SHIM/git" <<SHIM
#!/usr/bin/env bash
case "\$*" in *"diff -U0"*) echo "fatal: simulated diff failure" >&2; exit 128 ;; esac
exec "$REAL_GIT" "\$@"
SHIM
chmod +x "$GIT_SHIM/git"
run_script verify.sh FEATURE_BASE_BRANCH=main "PATH=$GIT_SHIM:$PATH"
assert_eq "skipped" "$(flaky_status)" "flaky status"
assert_jq '[.checks[] | select(.name == "flaky tests") | .summary][0] | contains("git diff failed")'
assert_eq "0" "$(rerun_calls)" "no reruns after a diff failure"

case_begin "flaky: an empty merge base skips the check with a reason, not silently"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {
    assert!(true);
}" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_eq "skipped" "$(flaky_status)" "flaky status"
assert_jq '[.checks[] | select(.name == "flaky tests") | .summary][0] | contains("no merge base")'
assert_eq "0" "$(rerun_calls)" "no reruns without a merge base"

# --- per-repo config (#3569) ------------------------------------------------------

has_call() { grep -qxF -- "$1" "$STUB_DIR/calls" 2>/dev/null; }

case_begin "config: conductor-ai's features reach nextest and the reruns"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}" base
base_on_main
commit_file "$repo" conductor-core/src/x.rs "fn helper() {}

#[test]
fn new_test() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
# Since #4205 the test calls run --workspace with every [features] entry as <crate>/<feature>.
has_call "nextest run --workspace --no-fail-fast --no-tests=pass --features conductor-core/test-helpers -E package(conductor-core)" || fail "no features on the main run: $(cat "$STUB_DIR/calls")"
[ "$(rerun_call_list | grep -c -- '--features conductor-core/test-helpers')" = "5" ] || fail "reruns must carry the features"
has_call "clippy -p conductor-core --all-targets -- -D warnings" || fail "clippy must not get features"
# The features are workspace-wide since #4205 (one build for every test call), so the check is
# that no other crate's tests ran with them.
if grep -F -- "package(conductor-cli)" "$STUB_DIR/calls" >/dev/null 2>&1; then fail "features leaked to another crate: $(cat "$STUB_DIR/calls")"; fi

case_begin "config: conductor-ai's command and --templates run validate through cargo run"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
has_call "run -q --bin conductor -- workflow validate --all --templates --path ." || fail "validate call: $(cat "$STUB_DIR/calls")"

# --- compiling fewer times (#4205) ----------------------------------------------------

call_line() { grep -nxF -- "$1" "$STUB_DIR/calls" 2>/dev/null | head -n 1 | cut -d: -f1; }
no_call_matching() { # fail when a call matches the ERE $1
  if grep -E -- "$1" "$STUB_DIR/calls" >/dev/null 2>&1; then fail "$2: $(cat "$STUB_DIR/calls")"; fi
}

case_begin "compile gate: a core compile error records the first errors and runs no build or tests (#4205)"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/queue/x.rs "pub fn f() {}" change
touch "$STUB_DIR/fail_no_run"
cat > "$STUB_DIR/build_errors" <<'ERR'
error[E0308]: mismatched types
  --> conductor-core/src/queue/x.rs:3:5
error[E0425]: cannot find value `y` in this scope
  --> conductor-core/src/queue/x.rs:9:13
error: could not compile `conductor-core` (lib test) due to 2 previous errors
ERR
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "test targets compile") | .status][0] == "fail"'
assert_context_contains "conductor-core/src/queue/x.rs:3:5"
assert_context_contains "cannot find value"
assert_jq '[.checks[] | select(.name == "cargo build")] == []'
no_call_matching '^build( |$)' "cargo build ran"
no_call_matching '^nextest ' "nextest ran"
assert_jq '[.stages[] | .status] == ["fail", "not_run", "not_run", "not_run"]'
# The test stage on its own reads the failed build record and skips the tests with the reason.
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_jq '[.checks[] | select(.name | startswith("cargo nextest -p"))] | length > 0 and all(.status == "skipped" and .summary == "not run: test targets don'"'"'t compile")'
no_call_matching '^nextest ' "nextest ran (--stage test)"

case_begin "compile gate: a Rust change without validate builds through the test targets, no cargo build (#4205)"
new_repo "$PASSING"
commit_file "$repo" conductor-core/src/queue/x.rs "pub fn f() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_jq '[.checks[] | select(.name == "test targets compile") | .status][0] == "pass"'
assert_jq '[.checks[] | select(.name == "cargo build")] == []'
no_call_matching '^build( |$)' "cargo build ran"
has_call "test --workspace --no-run --features conductor-core/test-helpers" || fail "test-target build call: $(cat "$STUB_DIR/calls")"
has_call "nextest run --workspace --no-fail-fast --no-tests=pass --features conductor-core/test-helpers -E package(conductor-core)" || fail "nextest call: $(cat "$STUB_DIR/calls")"
no_call_matching '^nextest run -p ' "a nextest call with -p ran"

case_begin "compile gate: a .wf change builds the conductor bin before validate runs it (#4205)"
new_repo "$PASSING"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_jq '[.checks[] | select(.name == "cargo build") | .summary][0] == "ok (--bin conductor)"'
bin_at=$(call_line "build --bin conductor")
validate_at=$(call_line "run -q --bin conductor -- workflow validate --all --templates --path .")
{ [ -n "$bin_at" ] && [ -n "$validate_at" ] && [ "$bin_at" -lt "$validate_at" ]; } || fail "build --bin conductor must come before validate: $(cat "$STUB_DIR/calls")"
no_call_matching '^build$' "the whole workspace was built too"

case_begin "compile gate: a failing bin build skips validate and the smokes (#4205)"
new_repo "$PASSING"
touch "$STUB_DIR/fail_build"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(build_status)" "build status"
assert_jq '[.checks[] | select(.name == "conductor workflow validate")][0] | .status == "skipped" and .summary == "not run: cargo build failed"'
no_call_matching 'workflow validate' "validate ran"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_jq '[.checks[] | select(.name == "workflow smokes")][0] | .status == "skipped" and .summary == "not run: cargo build failed"'
no_call_matching '--dry-run' "a smoke ran"

# --- [path_crates] (#3607) --------------------------------------------------------
case_begin "path_crates: a mapped crate that is not checked fails as a config error"
REPO_CONFIG='crates = ["conductor-core"]

[path_crates]
"pipeline/" = ["conductor-cli"]'
new_repo "$PASSING"
commit_file "$repo" pipeline/README.md "docs" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_context_contains "not a checked crate"
unset REPO_CONFIG

# --- [path_tests] (#4204) --------------------------------------------------------
# alpha and beta, each with a filter for .conductor/: a crate selected only through
# [path_tests] runs its filter and no clippy; one whose own files changed runs whole.
PT_CONFIG='crates = ["alpha", "beta"]

[path_tests]
".conductor/" = { alpha = "test(reads_pipeline)", beta = "binary(cli_tests) | binary(queue_contract)" }'
no_clippy_for() {
  if grep -E -- "^clippy -p $1( |$)" "$STUB_DIR/calls" >/dev/null 2>&1; then fail "clippy ran on $1: $(cat "$STUB_DIR/calls")"; fi
}

case_begin "path_tests: a pipeline-only change runs each crate's filter, no clippy, and records the filter"
REPO_CONFIG="$PT_CONFIG"
new_repo "$PASSING"
printf 'alpha crates/alpha\nbeta crates/beta\n' > "$STUB_DIR/crates"
commit_file "$repo" .conductor/x.sh "echo x" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
has_call "nextest run --workspace --no-fail-fast --no-tests=fail -E package(alpha) & (test(reads_pipeline))" || fail "alpha filtered call: $(cat "$STUB_DIR/calls")"
has_call "nextest run --workspace --no-fail-fast --no-tests=fail -E package(beta) & (binary(cli_tests) | binary(queue_contract))" || fail "beta filtered call: $(cat "$STUB_DIR/calls")"
if grep -E -- '^clippy ' "$STUB_DIR/calls" >/dev/null 2>&1; then fail "clippy ran: $(cat "$STUB_DIR/calls")"; fi
assert_jq '[.checks[] | select(.name == "cargo nextest -p alpha") | .summary][0] | endswith("(filtered: -E '"'"'test(reads_pipeline)'"'"')")'
assert_jq '[.checks[] | select(.name == "cargo nextest -p beta") | .summary][0] | endswith("(filtered: -E '"'"'binary(cli_tests) | binary(queue_contract)'"'"')")'
assert_jq '[.checks[] | select(.name | startswith("cargo clippy"))] | length == 0'
unset REPO_CONFIG

case_begin "path_tests: a pipeline file and a Rust file in one crate run that crate whole with clippy"
REPO_CONFIG="$PT_CONFIG"
new_repo "$PASSING"
printf 'alpha crates/alpha\nbeta crates/beta\n' > "$STUB_DIR/crates"
commit_file "$repo" .conductor/x.sh "echo x" change
commit_file "$repo" crates/alpha/src/lib.rs "pub fn a() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
has_call "nextest run --workspace --no-fail-fast --no-tests=pass -E package(alpha)" || fail "alpha whole-suite call: $(cat "$STUB_DIR/calls")"
has_call "clippy -p alpha --all-targets -- -D warnings" || fail "alpha clippy: $(cat "$STUB_DIR/calls")"
if grep -F -- "package(alpha)" "$STUB_DIR/calls" | grep -F -- " & (" >/dev/null; then fail "alpha ran filtered: $(cat "$STUB_DIR/calls")"; fi
has_call "nextest run --workspace --no-fail-fast --no-tests=fail -E package(beta) & (binary(cli_tests) | binary(queue_contract))" || fail "beta filtered call: $(cat "$STUB_DIR/calls")"
no_clippy_for beta
assert_jq '[.checks[] | select(.name == "cargo nextest -p alpha") | .summary][0] | contains("filtered") | not'
unset REPO_CONFIG

case_begin "path_tests: a filter that matches no tests fails the crate's check"
REPO_CONFIG="$PT_CONFIG"
new_repo "$PASSING"
printf 'alpha crates/alpha\nbeta crates/beta\n' > "$STUB_DIR/crates"
touch "$STUB_DIR/empty_filter"
commit_file "$repo" .conductor/x.sh "echo x" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "cargo nextest -p alpha") | .status][0] == "fail"'
assert_context_contains "matched no tests"
unset REPO_CONFIG

case_begin "path_tests: a key in both [path_crates] and [path_tests] fails as a config error"
REPO_CONFIG='crates = ["alpha"]

[path_crates]
".conductor/" = ["alpha"]

[path_tests]
".conductor" = { alpha = "test(a)" }'
new_repo "$PASSING"
printf 'alpha crates/alpha\n' > "$STUB_DIR/crates"
commit_file "$repo" .conductor/x.sh "echo x" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '.checks[0].name == "verify config" and (.checks | length) == 1'
assert_context_contains "is a key of both [path_crates] and [path_tests]"
unset REPO_CONFIG

case_begin "config: clippy_args reach clippy before the -- and not nextest"
REPO_CONFIG='crates = ["beta"]
clippy_args = ["--all-features"]'
new_repo "$PASSING"
printf 'alpha crates/alpha\nbeta crates/beta\n' > "$STUB_DIR/crates"
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
has_call "clippy -p beta --all-targets --all-features -- -D warnings" || fail "clippy_args missing: $(cat "$STUB_DIR/calls")"
if has_call "clippy -p beta --all-targets -- -D warnings"; then fail "plain clippy also ran"; fi
if grep -F -- nextest "$STUB_DIR/calls" | grep -F -- --all-features >/dev/null; then fail "clippy_args leaked to nextest"; fi
unset REPO_CONFIG

case_begin "no config: the crates come from cargo metadata and a root package takes the rest"
REPO_CONFIG=""
new_repo "$PASSING"
printf 'alpha crates/alpha\nroot .\n' > "$STUB_DIR/crates"
commit_file "$repo" crates/alpha/src/lib.rs "pub fn a() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_jq '[.checks[] | .name] | index("cargo nextest -p alpha") != null and index("cargo nextest -p root") == null'
commit_file "$repo" src/lib.rs "pub fn r() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_jq '[.checks[] | .name] | index("cargo nextest -p root") != null'
unset REPO_CONFIG

case_begin "no config: validate runs the installed conductor without --templates, and no features are added"
REPO_CONFIG=""
new_repo "$PASSING"
printf 'alpha crates/alpha\n' > "$STUB_DIR/crates"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
has_call "conductor workflow validate --all --path ." || fail "validate call: $(cat "$STUB_DIR/calls")"
commit_file "$repo" crates/alpha/src/lib.rs "pub fn a() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
has_call "nextest run --workspace --no-fail-fast --no-tests=pass -E package(alpha)" || fail "nextest call: $(cat "$STUB_DIR/calls")"
unset REPO_CONFIG

case_begin "a bad config fails one verify config check and runs nothing else"
REPO_CONFIG='templates = unquoted'
new_repo "$PASSING"
commit_file "$repo" src/lib.rs "pub fn r() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '(.checks | length) == 1 and .checks[0].name == "verify config" and .checks[0].status == "fail"'
assert_context_contains ".conductor/verify.toml:1"
assert_jq '(.load_at_start | type) == "string" and .checks[0].seconds == 0'
[ ! -e "$STUB_DIR/calls" ] || fail "something ran: $(cat "$STUB_DIR/calls")"
unset REPO_CONFIG

case_begin "a configured crate that is not a workspace member fails the config"
REPO_CONFIG='crates = ["nope"]'
new_repo "$PASSING"
commit_file "$repo" src/lib.rs "pub fn r() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_context_contains "nope"
unset REPO_CONFIG

case_begin "cargo metadata failing without a crates list fails closed"
REPO_CONFIG=""
new_repo "$PASSING"
touch "$STUB_DIR/metadata_fail"
commit_file "$repo" src/lib.rs "pub fn r() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '.checks[0].name == "verify config" and (.checks | length) == 1'
assert_context_contains "cargo metadata failed"
unset REPO_CONFIG

case_begin "cargo metadata failing with a crates list falls back to dir = name"
REPO_CONFIG='crates = ["alpha"]'
new_repo "$PASSING"
touch "$STUB_DIR/metadata_fail"
commit_file "$repo" alpha/src/lib.rs "pub fn a() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_jq '[.checks[] | .name] | index("cargo nextest -p alpha") != null'
unset REPO_CONFIG

# --- command mode: [commands] replaces cargo (#3625) ----------------------------------
# cmd-ok NAME / cmd-fail NAME append NAME to $CARGO_STUB_DIR/cmds; cmd-fail prints an
# error line among noise and exits 1. The scratch repos have no Cargo.toml.
cat > "$STUB_DIR/bin/cmd-ok" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$CARGO_STUB_DIR/cmds"
echo "ok $*"
STUB
cat > "$STUB_DIR/bin/cmd-fail" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$CARGO_STUB_DIR/cmds"
echo "compiling noise-line"
echo "error: $* broke"
exit 1
STUB
chmod +x "$STUB_DIR/bin/cmd-ok" "$STUB_DIR/bin/cmd-fail"

# cmd_repo CONFIG — new_repo with CONFIG as verify.toml and an empty cmds log.
cmd_repo() {
  REPO_CONFIG="$1"
  new_repo "$PASSING"
  unset REPO_CONFIG
  rm -f "$STUB_DIR/cmds"
}
cmds_run() { paste -sd, - < "$STUB_DIR/cmds" 2>/dev/null; }
no_cargo_calls() {
  if grep -v '^conductor ' "$STUB_DIR/calls" 2>/dev/null | grep . >/dev/null; then
    fail "cargo ran in command mode: $(cat "$STUB_DIR/calls")"
  fi
}
check_names() { flow_output | jq -c '[.checks[].name]'; }

CMD_CONFIG='[commands]
build = "cmd-ok build"
test = ["cmd-ok unit", "cmd-ok ui"]
lint = ["cmd-ok lint"]'

case_begin "commands: a code change runs build, each test and lint, and no cargo"
cmd_repo "$CMD_CONFIG"
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_jq '.passed == true and .failures == [] and .failure_count == 0 and .leaky == []'
# Wanted difference (#4114, "the order of the checks"): grouped by stage, build, lint, test.
assert_eq '["build","lint: cmd-ok lint","test: cmd-ok unit","test: cmd-ok ui"]' "$(check_names)" "checks"
assert_eq "build,lint,unit,ui" "$(cmds_run)" "commands run"
no_cargo_calls

case_begin "commands: a failing test command fails with its command, error lines and check name"
cmd_repo '[commands]
test = ["cmd-ok unit", "cmd-fail ui"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_marker has_failures
assert_jq '.passed == false'
assert_jq '[.checks[] | select(.name == "test: cmd-fail ui")][0].status == "fail"'
assert_jq '[.checks[] | select(.name == "test: cmd-ok unit")][0].status == "pass"'
assert_context_contains "Command: cmd-fail ui"
assert_context_contains "error: ui broke"
assert_jq '(.context | contains("noise-line")) | not'
assert_jq '.failures == ["test: cmd-fail ui"] and .failure_count == 1'
no_cargo_calls

case_begin "commands: a failing build skips the tests but still runs lint"
cmd_repo '[commands]
build = "cmd-fail build"
test = ["cmd-ok unit"]
lint = ["cmd-ok lint"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "build")][0].status == "fail"'
assert_jq '.failures == ["build"]'
# Wanted difference (#4114, "the run stops at the first failed stage"): a run of every stage
# stops at the failed build stage. The test and lint stages, run on their own after it, skip
# the tests and still run lint, as before.
assert_jq '[.checks[].name] == ["build"]'
assert_eq "build" "$(cmds_run)" "commands run"
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_jq '[.checks[] | select(.name == "test: cmd-ok unit")][0] | .status == "skipped" and .summary == "not run: build failed"'
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=lint
assert_jq '[.checks[] | select(.name == "lint: cmd-ok lint")][0].status == "pass"'
assert_eq "build,lint" "$(cmds_run)" "commands run"

case_begin "fix checks: a failing verify carries the commands fix-verify may run (#3990)"
cmd_repo '[commands]
build = "cmd-fail build"
lint = ["cmd-ok lint"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '.fix_checks == "- Compile error: `cmd-fail build`\n- Lint error: `cmd-ok lint` (limit it to the changed files where the tool allows it)"'

case_begin "fix checks: [fix] run_checks = false gives an empty fix_checks"
cmd_repo '[commands]
build = "cmd-fail build"
[fix]
run_checks = false'
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '.fix_checks == ""'

case_begin "fix checks: a passing verify carries them too"
cmd_repo "$CMD_CONFIG"
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_no_markers
assert_jq '.fix_checks | startswith("- Compile error: `cmd-ok build`\n")'

case_begin "commands: a Markdown-only change skips every check"
cmd_repo "$CMD_CONFIG"
commit_file "$repo" docs/notes.md "notes" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_context_contains "checks skipped"
assert_eq "" "$(cmds_run)" "commands run"
no_cargo_calls

case_begin "commands: a .conductor/-only change runs validate and smokes without the build"
cmd_repo '[commands]
build = "cmd-fail build"
test = ["cmd-ok unit"]'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq '["conductor workflow validate","workflow smokes"]' "$(check_names)" "checks"
assert_eq "" "$(cmds_run)" "commands run"
no_cargo_calls

case_begin "commands: a long command's check name is cut to 60 characters"
long="cmd-ok xcodebuild test -scheme App -destination platform=iOS-Simulator,name=iPhone-16"
cmd_repo "[commands]
test = [\"$long\"]"
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_no_markers
assert_eq "[\"test: $(printf '%s' "$long" | cut -c1-59)…\"]" "$(check_names)" "checks"

case_begin "commands: no commands configured still passes a code change"
cmd_repo '[commands]'
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_context_contains "no checks ran"
no_cargo_calls

case_begin "commands: [commands] with crates fails the verify config check and runs nothing"
cmd_repo 'crates = ["alpha"]
[commands]
test = ["cmd-ok unit"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '.checks[0].name == "verify config" and (.checks | length) == 1'
assert_context_contains "[commands] replaces cargo; remove \`crates\`"
assert_eq "" "$(cmds_run)" "commands run"


# --- [[test_when]]: a suite that runs only when the PR changes it (#3785) -----------------
# tw-cmd appends $FEATURE_BASE_BRANCH to $CARGO_STUB_DIR/tw_calls and fails on the call
# numbered in $CARGO_STUB_DIR/tw_fail_on.
cat > "$STUB_DIR/bin/tw-cmd" <<'STUB'
#!/usr/bin/env bash
echo "${FEATURE_BASE_BRANCH:-unset}" >> "$CARGO_STUB_DIR/tw_calls"
n=$(grep -c . "$CARGO_STUB_DIR/tw_calls")
if [ -f "$CARGO_STUB_DIR/tw_fail_on" ] && [ "$(cat "$CARGO_STUB_DIR/tw_fail_on")" = "$n" ]; then
  echo "setup noise-line"
  echo "error: ui test failed on run $n"
  exit 1
fi
echo "ui tests passed"
STUB
chmod +x "$STUB_DIR/bin/tw-cmd"
tw_reset() { rm -f "$STUB_DIR/tw_calls" "$STUB_DIR/tw_fail_on"; }
tw_calls() { paste -sd, - < "$STUB_DIR/tw_calls" 2>/dev/null; }

TW_CMD_CONFIG='[commands]
test = ["cmd-ok unit"]

[[test_when]]
paths = ["ui/**", "scripts/ui.sh"]
run = "tw-cmd"
repeat = 3'

case_begin "test_when: a matching change runs the command repeat times with FEATURE_BASE_BRANCH"
cmd_repo "$TW_CMD_CONFIG"
tw_reset
commit_file "$repo" ui/LoginTests.swift "let t = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq '["test: cmd-ok unit","test_when: tw-cmd"]' "$(check_names)" "checks"
assert_jq '[.checks[] | select(.name == "test_when: tw-cmd")][0] | .status == "pass" and .summary == "passed 3 of 3 runs"'
assert_eq "main,main,main" "$(tw_calls)" "test_when runs"
no_cargo_calls

case_begin "test_when: a failure on run 2 of 3 stops there and fails verify with the check name"
cmd_repo "$TW_CMD_CONFIG"
tw_reset
echo 2 > "$STUB_DIR/tw_fail_on"
commit_file "$repo" ui/LoginTests.swift "let t = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_marker has_failures
assert_jq '.passed == false'
assert_jq '[.checks[] | select(.name == "test_when: tw-cmd")][0] | .status == "fail" and (.summary | startswith("failed run 2 of 3"))'
assert_jq '.context | test("\\[test_when: tw-cmd \\([0-9]+ s\\)\\] failed run 2 of 3")'
assert_context_contains "Command: tw-cmd"
assert_context_contains "Failing tests: not recognised in the output"
assert_context_contains "error: ui test failed on run 2"
assert_jq '.failures == ["test_when: tw-cmd"] and .failure_count == 1'
assert_eq "main,main" "$(tw_calls)" "test_when runs"

case_begin "test_when: a change that matches no path records it as skipped with the paths"
cmd_repo "$TW_CMD_CONFIG"
tw_reset
commit_file "$repo" Sources/App.swift "let x = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_jq '[.checks[] | select(.name == "test_when: tw-cmd")][0] | .status == "skipped" and .summary == "skipped: no change under ui/**, scripts/ui.sh"'
assert_eq "" "$(tw_calls)" "test_when runs"

case_begin "test_when: a docs-only change (the plan skips) still records the skip"
cmd_repo "$TW_CMD_CONFIG"
tw_reset
commit_file "$repo" docs/notes.md "notes" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_context_contains "checks skipped"
assert_eq '["test_when: tw-cmd"]' "$(check_names)" "checks"
assert_jq '.checks[0].status == "skipped" and .checks[0].summary == "skipped: no change under ui/**, scripts/ui.sh"'
assert_eq "" "$(tw_calls)" "test_when runs"

case_begin "test_when: a Markdown file the globs name runs the suite without the build"
cmd_repo '[commands]
build = "cmd-fail build"

[[test_when]]
paths = ["docs/**"]
run = "tw-cmd"'
tw_reset
commit_file "$repo" docs/notes.md "notes" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq '["test_when: tw-cmd"]' "$(check_names)" "checks"
assert_jq '.checks[0].status == "pass" and .checks[0].summary == "ok"'
assert_eq "main" "$(tw_calls)" "test_when runs"

case_begin "test_when: without the setting no test_when check is recorded"
cmd_repo "$CMD_CONFIG"
tw_reset
commit_file "$repo" ui/LoginTests.swift "let t = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_no_markers
assert_jq '[.checks[].name | select(startswith("test_when"))] == []'
assert_eq "" "$(tw_calls)" "test_when runs"

case_begin "test_when: a failure names the failing tests from xcodebuild output (#3980)"
cat > "$STUB_DIR/bin/tw-xc" <<'STUB'
#!/usr/bin/env bash
echo "Test Case '-[AppUITests.LoginTests testSignIn]' started."
echo "/src/LoginTests.swift:12: error: -[AppUITests.LoginTests testSignIn] : XCTAssertTrue failed"
echo "Test Case '-[AppUITests.LoginTests testSignIn]' failed (1.234 seconds)."
echo "Test Case '-[AppUITests.CardTests testCardHeight]' failed (0.5 seconds)."
echo "Test Case '-[AppUITests.CardTests testCardWidth]' passed (0.1 seconds)."
echo "** TEST FAILED **"
exit 65
STUB
chmod +x "$STUB_DIR/bin/tw-xc"
cmd_repo '[commands]

[[test_when]]
paths = ["ui/**"]
run = "tw-xc"'
commit_file "$repo" ui/LoginTests.swift "let t = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_jq '[.checks[] | select(.name == "test_when: tw-xc")][0] | .status == "fail" and .summary == "exited 65"'
assert_context_contains "Command: tw-xc
Failing tests: AppUITests.CardTests testCardHeight, AppUITests.LoginTests testSignIn"
assert_jq '.failures == ["test_when: tw-xc"]'

TW_CARGO_CONFIG='crates = ["alpha"]

[[test_when]]
paths = ["ui/**"]
run = "tw-cmd"'

case_begin "test_when: cargo mode runs a matching entry after cargo build"
REPO_CONFIG="$TW_CARGO_CONFIG"
new_repo "$PASSING"
unset REPO_CONFIG
echo "alpha alpha" > "$STUB_DIR/crates"
tw_reset
commit_file "$repo" ui/LoginTests.swift "let t = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "pass" "$(build_status)" "build status"
assert_jq '[.checks[] | select(.name == "test_when: tw-cmd")][0] | .status == "pass" and .summary == "ok"'
assert_eq "main" "$(tw_calls)" "test_when runs"

case_begin "test_when: cargo mode skips a matching entry when cargo build fails"
REPO_CONFIG="$TW_CARGO_CONFIG"
new_repo "$PASSING"
unset REPO_CONFIG
echo "alpha alpha" > "$STUB_DIR/crates"
touch "$STUB_DIR/fail_build"
tw_reset
commit_file "$repo" ui/LoginTests.swift "let t = 1" change
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_eq "fail" "$(build_status)" "build status"
# Wanted difference (#4114, "the run stops at the first failed stage"): the entry is in the
# test stage, which a run of every stage doesn't reach; the test stage on its own skips it.
assert_jq '[.checks[] | select(.name == "test_when: tw-cmd")] == []'
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_jq '[.checks[] | select(.name == "test_when: tw-cmd")][0] | .status == "skipped" and .summary == "not run: cargo build failed"'
assert_eq "" "$(tw_calls)" "test_when runs"

# verify.sh runs from the base here ($SCRIPTS' own .conductor), with the override in a repo layer.
case_begin "a repo layer's smoke-workflows override runs from a base verify.sh, with the layer variables (#4127)"
new_repo "$PASSING"
layer=$(scratch_dir)
mkdir -p "$layer/scripts"
cat > "$layer/scripts/smoke-workflows.py" <<'STUB'
#!/usr/bin/env bash
jq -n --arg d "${CONDUCTOR_PIPELINE_BASE:-unset}|${CONDUCTOR_PIPELINE_REPO:-unset}" \
  '{smokes: [{workflow: "from-override", reason: "changed", status: "pass", run_id: "", detail: $d}]}'
STUB
chmod +x "$layer/scripts/smoke-workflows.py"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
base_layer=$(dirname "$SCRIPTS")
run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_PIPELINE_BASE="$base_layer" CONDUCTOR_PIPELINE_REPO="$layer"
assert_exit 0
assert_eq "pass" "$(smoke_status)" "smokes status"
assert_jq ".smokes[0].workflow == \"from-override\" and .smokes[0].detail == \"$base_layer|$layer\""

case_begin "two repo files for smoke-workflows fail the smokes check, naming both (#4127)"
new_repo "$PASSING"
cp "$layer/scripts/smoke-workflows.py" "$layer/scripts/smoke-workflows.sh"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main CONDUCTOR_PIPELINE_BASE="$base_layer" CONDUCTOR_PIPELINE_REPO="$layer"
assert_marker has_failures
assert_eq "fail" "$(smoke_status)" "smokes status"
assert_context_contains "smoke-workflows.py"
assert_context_contains "smoke-workflows.sh"

# --- check times and load_at_start (#4166) -----------------------------------------
case_begin "times: every check has seconds, and the PASS: line shows them after the names"
new_repo "$PASSING"
touch "$STUB_DIR/slow_build"
commit_file "$repo" conductor-core/src/lib.rs "pub fn t() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_exit 0
assert_no_markers
assert_jq 'all(.checks[]; (.seconds | type) == "number" and .seconds >= 0)'
# A Rust change's build stage compiles through test targets compile, not cargo build (#4205).
assert_jq '[.checks[] | select(.name == "test targets compile")][0].seconds >= 1'
# Wanted difference (#4114, "the order of the checks"): build, then lint (fmt, clippy), then
# the tests.
assert_jq '.context | test("^PASS: test targets compile \\([0-9]+ s\\), cargo fmt \\([0-9]+ s\\), ")'
assert_jq '.context | test("cargo nextest -p conductor-core \\([0-9]+ s\\)\\.$")'

case_begin "times: a failed build's header shows its time; skips have 0 and the signature keeps bare names"
new_repo "$PASSING"
touch "$STUB_DIR/fail_build"
commit_file "$repo" conductor-core/src/lib.rs "pub fn t() {}" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core
assert_marker has_failures
assert_jq '.context | test("\\[test targets compile \\([0-9]+ s\\)\\] test targets don.t compile")'
assert_jq '.failures | length > 0 and all(startswith("test targets compile: ") or . == "test targets compile")'
assert_jq '.failures | all(test("\\([0-9]+ s\\)") | not)'
# Wanted difference (#4114, "the run stops at the first failed stage"): the checks the failed
# build skips are in the test stage, so the skips are recorded by the test stage on its own.
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_CRATES=conductor-core VERIFY_STAGE=test
assert_jq '[.checks[] | select(.status == "skipped") | .seconds] | length > 0 and all(. == 0)'

case_begin "load_at_start: read from the load file"
new_repo "$PASSING"
loadf=$(scratch_dir)/loadavg
echo "2.50 1.00 0.50 1/100 123" > "$loadf"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_LOADAVG_FILE="$loadf"
assert_exit 0
assert_jq '.load_at_start == "2.50"'

# Stubs for sysctl and uptime, first on PATH only in the cases that pass LOAD_BIN.
LOAD_BIN=$(scratch_dir)
case_begin "load_at_start: empty, not a failure, when nothing can be read"
new_repo "$PASSING"
printf '#!/usr/bin/env bash\nexit 1\n' > "$LOAD_BIN/sysctl"
printf '#!/usr/bin/env bash\nexit 1\n' > "$LOAD_BIN/uptime"
chmod +x "$LOAD_BIN/sysctl" "$LOAD_BIN/uptime"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_LOADAVG_FILE=/nonexistent PATH="$LOAD_BIN:$PATH"
assert_exit 0
assert_no_markers
assert_jq '.load_at_start == ""'

case_begin "load_at_start: from sysctl when the load file is missing"
new_repo "$PASSING"
printf '#!/usr/bin/env bash\necho "{ 3.10 2.00 1.00 }"\n' > "$LOAD_BIN/sysctl"
chmod +x "$LOAD_BIN/sysctl"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_LOADAVG_FILE=/nonexistent PATH="$LOAD_BIN:$PATH"
assert_exit 0
assert_jq '.load_at_start == "3.10"'

case_begin "load_at_start: from uptime, with a decimal comma"
new_repo "$PASSING"
printf '#!/usr/bin/env bash\nexit 1\n' > "$LOAD_BIN/sysctl"
printf '#!/usr/bin/env bash\necho " 10:00  up 1 day, 2 users, load average: 4,20, 3,00, 2,00"\n' > "$LOAD_BIN/uptime"
chmod +x "$LOAD_BIN/sysctl" "$LOAD_BIN/uptime"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_LOADAVG_FILE=/nonexistent PATH="$LOAD_BIN:$PATH"
assert_exit 0
assert_jq '.load_at_start == "4.20"'

# --- a remembered pass of the script tests (#4696) ------------------------------------------
# A pass of `pipeline script tests` is kept in the test stage's record, also when the stage
# failed, and the next round reports it again when nothing the tests read changed: the files
# under .conductor/ and pipeline/ and the conductor binary (the stub cargo's conductor-bin).

NEXTEST_FAIL='        FAIL [   0.1s] conductor-core queue::x::tests::t
     Summary [   1s] 1 test run: 0 passed, 1 failed'
# memo_round_one — new_repo with a script and a Rust change, nextest failing and the script tests
# passing: a round whose test record keeps the pass. Sets $first, the commit it ran on.
memo_round_one() {
  new_repo "$PASSING"
  commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
  commit_file "$repo" conductor-core/src/queue/x.rs "pub fn f() {}" "rust change"
  printf '%s\n' "$NEXTEST_FAIL" > "$STUB_DIR/fail_nextest"
  run_script verify.sh FEATURE_BASE_BRANCH=main
  assert_marker has_failures
  assert_eq "pass" "$(check_status)" "the script tests in the first round"
  [ -f "$repo/ran-sentinel" ] || fail "run.sh didn't run in the first round"
  rm -f "$repo/ran-sentinel"
  first=$(git -C "$repo" rev-parse HEAD)
}
# test_record SHA — the test stage's record for SHA.
test_record() { echo "$(git -C "$repo" rev-parse --absolute-git-dir)/conductor-verify/$1/test.json"; }
# rust_only_commit — a commit that changes a Rust test only: the stub binary stays the same.
rust_only_commit() {
  commit_file "$repo" conductor-core/src/queue/x.rs "pub fn f() {}
#[cfg(test)]
mod tests {
    #[test]
    fn t() {}
}" "fix the test"
}
# assert_ran WHAT — run.sh ran this round, and the summary is its own.
assert_ran() {
  [ -f "$repo/ran-sentinel" ] || fail "run.sh didn't run ($1): $(script_summary)"
  assert_eq "pass" "$(check_status)" "the script tests ($1)"
  case "$(script_summary)" in "passed at "*) fail "the pass was reused ($1): $(script_summary)" ;; esac
  rm -f "$repo/ran-sentinel"
}

case_begin "script tests passed, nextest failed, and only a Rust test changed: the next round reports the pass with its commit and doesn't run them"
memo_round_one
assert_eq "$first" "$(jq -r '.script_tests.passed_on' "$(test_record "$first")")" "the kept pass's commit"
rust_only_commit
rm -f "$STUB_DIR/fail_nextest"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
[ ! -f "$repo/ran-sentinel" ] || fail "run.sh ran: $(script_summary)"
assert_eq "pass" "$(check_status)" "check status"
case "$(script_summary)" in
  "passed at ${first:0:12}, what the tests read unchanged; passed: 3, failed: 0; "*) ;;
  *) fail "the summary doesn't name the first round's pass: $(script_summary)" ;;
esac
assert_jq '[.checks[] | select(.name == "pipeline script tests") | .seconds][0] == 0'
# The reuse keeps the pass it stood on, with the commit the tests ran on.
assert_eq "$first" "$(jq -r '.script_tests.passed_on' "$(test_record "$(git rev-parse HEAD)")")" "the carried pass's commit"

case_begin "the same with a change to a script, to a test file, or to the binary: they run"
for change in script "test file" binary; do
  memo_round_one
  case "$change" in
    script) commit_file "$repo" .conductor/scripts/foo.sh "echo changed" "a script" ;;
    "test file") commit_file "$repo" .conductor/tests/test-x.sh "echo x" "a test file" ;;
    binary)
      printf 'another build\n' > "$STUB_DIR/conductor-bin"
      commit_file "$repo" conductor-core/src/queue/x.rs "pub fn g() {}" "code the binary has"
      ;;
  esac
  run_script verify.sh FEATURE_BASE_BRANCH=main
  assert_ran "$change"
done

case_begin "a remembered pass that can't be read runs them"
memo_round_one
rec=$(test_record "$first")
jq -c '.script_tests = "garbled"' "$rec" > "$rec.new" && mv "$rec.new" "$rec"
rust_only_commit
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_ran "a garbled pass"
assert_stderr_contains "a remembered pass of the pipeline script tests can't be read"
# A record cut short can't be read at all.
memo_round_one
rec=$(test_record "$first")
head -c 40 "$rec" > "$rec.new" && mv "$rec.new" "$rec"
rust_only_commit
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_ran "a truncated record"

case_begin "a pass of the script tests on a dirty tree is not kept (#4696)"
new_repo "$PASSING"
commit_file "$repo" .conductor/scripts/foo.sh "echo hi" change
commit_file "$repo" conductor-core/src/queue/x.rs "pub fn f() {}" "rust change"
printf '%s\n' "$NEXTEST_FAIL" > "$STUB_DIR/fail_nextest"
printf '%s\n' "pub fn f() { let _ = 1; }" > "$repo/conductor-core/src/queue/x.rs"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_marker has_failures
assert_ran "the dirty round"
assert_eq "null" "$(jq -c '.script_tests' "$(test_record "$(git rev-parse HEAD)")")" "the dirty round's kept pass"
commit_file "$repo" conductor-core/src/queue/x.rs "pub fn f() { let _ = 1; }" "the dirty change"
run_script verify.sh FEATURE_BASE_BRANCH=main
assert_ran "after the dirty round"

finish

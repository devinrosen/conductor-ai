#!/usr/bin/env bash
# verify.sh in stages (#4114): `conductor pipeline verify --stage <s>` per stage, then
# `--summary`, gives the result a run of every stage gives; an empty stage passes; the
# `device` stage; the new verify.toml keys; and the cases the shell verify.sh never handled
# (a command killed by a signal, ANSI colour, invalid UTF-8, endless output, a time limit, a
# cancelled run). Command mode throughout, so no cargo stub is needed; the cargo-mode checks
# are in test-verify.sh and test-verify-recorded.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# cmd_repo CONFIG — a scratch repo with CONFIG as .conductor/verify.toml and src/app.swift on
# main; cd into it on branch `feature`, where src/app.swift changes (so the commands run).
# Scripts the commands run are committed with add_script before `change`.
cmd_repo() {
  repo=$(scratch_repo)
  commit_file "$repo" src/app.swift "let x = 1" init
  commit_file "$repo" .conductor/verify.toml "$1" config
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
}
# add_script NAME BODY — commit an sh script the config's commands run.
add_script() {
  commit_file "$repo" "$1" "$2" "script $1"
}
change() {
  commit_file "$repo" src/app.swift "let x = 2" change
}
# verify [ENV=VAL...] — run verify.sh against main.
verify() {
  run_script verify.sh FEATURE_BASE_BRANCH=main "$@"
}
# The result without what differs between a run and a summary of the same checks: the stage
# name, every time, and the load.
NORM='del(.load_at_start, .stage) | walk(if type == "object" and has("seconds") then .seconds = 0 else . end) | .context |= gsub(" \\([0-9]+ s\\)"; "")'

ALL_STAGES='[commands]
build = "sh build.sh"
lint = ["sh lint.sh"]
test = ["sh t1.sh", "sh t2.sh"]
device = ["sh dev.sh"]'
all_stages_repo() {
  cmd_repo "$ALL_STAGES"
  add_script build.sh "echo built"
  add_script lint.sh "echo linted"
  add_script t1.sh "echo 'Executed 3 tests, with 0 failures'"
  add_script t2.sh "${T2:-echo ok}"
  add_script dev.sh "echo 'device ok'"
  change
}

# --- stages and the summary -------------------------------------------------------------

for variant in pass fail; do
  case_begin "stages: each --stage, then --summary, equals a run of every stage ($variant)"
  if [ "$variant" = fail ]; then
    T2="echo \"Test Case '-[AppTests testSignIn]' failed (0.1 seconds).\"
echo 'error: 1 test failed'
exit 1"
  else
    T2="echo ok"
  fi
  all_stages_repo
  verify
  require_flow_output || continue
  full=$(flow_output | jq -S "$NORM")
  assert_jq '.stage == "all"'
  # Forget the passes (#4116) so each stage runs again rather than skipping on them.
  rm -rf "$(git rev-parse --absolute-git-dir)/conductor-verify"
  for st in build lint test device; do
    verify VERIFY_STAGE="$st"
    assert_jq ".stage == \"$st\" and (.stages | length) == 1 and .stages[0].stage == \"$st\""
  done
  verify VERIFY_SUMMARY=1
  assert_jq '.stage == "all"'
  summary=$(flow_output | jq -S "$NORM")
  if [ "$full" != "$summary" ]; then
    fail "the summary differs from the full run:"
    diff <(printf '%s\n' "$full") <(printf '%s\n' "$summary") | sed 's/^/        /'
  fi
  if [ "$variant" = fail ]; then
    # The run stops at the failed test stage: device didn't run.
    assert_jq '[.stages[] | .status] == ["pass", "pass", "fail", "not_run"]'
    assert_jq '[.checks[].name] | index("device: sh dev.sh") == null'
    assert_jq '.failures == ["test: sh t2.sh"]'
  else
    assert_jq '[.stages[] | .status] == ["pass", "pass", "pass", "pass"]'
    assert_jq '.passed and .tested_sha != ""'
  fi
  cd / || exit 1
done
unset T2

case_begin "stages: the checks come in the default stage order, build first"
all_stages_repo
verify
assert_jq '[.checks[].name] == ["build", "lint: sh lint.sh", "test: sh t1.sh", "test: sh t2.sh", "device: sh dev.sh"]'
assert_jq '[.stages[].stage] == ["build", "lint", "test", "device"]'
cd / || exit 1

case_begin "stages: [stages] order changes the order"
cmd_repo "$ALL_STAGES

[stages]
order = [\"lint\", \"build\", \"device\", \"test\"]"
add_script build.sh "echo built"
add_script lint.sh "echo linted"
add_script t1.sh "echo ok"
add_script t2.sh "echo ok"
add_script dev.sh "echo ok"
change
verify
assert_jq '[.stages[].stage] == ["lint", "build", "device", "test"]'
assert_jq '[.checks[].name] == ["lint: sh lint.sh", "build", "device: sh dev.sh", "test: sh t1.sh", "test: sh t2.sh"]'
cd / || exit 1

case_begin "stages: a summary without a stage's result fails, naming the stage and commit"
all_stages_repo
verify VERIFY_STAGE=build
verify VERIFY_SUMMARY=1
sha=$(git rev-parse HEAD)
assert_jq ".passed == false and (.failures == [\"verify: stage lint has no result for $sha\"])"
assert_jq '[.stages[] | .status] == ["pass", "fail", "not_run", "not_run"]'
cd / || exit 1

case_begin "stages: --stage test after a failed build stage skips the tests"
cmd_repo '[commands]
build = "sh build.sh"
test = ["sh t1.sh"]'
add_script build.sh "echo 'error: no such module'; exit 1"
add_script t1.sh "echo ok"
change
verify VERIFY_STAGE=build
assert_jq '.passed == false'
verify VERIFY_STAGE=test
assert_jq '.checks == [{"name": "test: sh t1.sh", "status": "skipped", "summary": "not run: build failed", "seconds": 0}]'
cd / || exit 1

case_begin "stages: a stage with nothing to run passes"
cmd_repo '[commands]
test = ["sh t1.sh"]'
add_script t1.sh "echo ok"
change
for st in lint build device; do
  verify VERIFY_STAGE="$st"
  assert_jq ".passed and .checks == [] and ([.stages[] | del(.seconds)] == [{\"stage\": \"$st\", \"status\": \"pass\", \"note\": \"nothing to run\"}])"
done
cd / || exit 1

# --- device -----------------------------------------------------------------------------

case_begin "device: device commands and [[test_when]] with stage = \"device\" run only there"
cmd_repo '[commands]
test = ["sh t1.sh"]
device = ["sh dev.sh"]

[[test_when]]
paths = ["src/**"]
run = "sh sim.sh"
stage = "device"

[[test_when]]
paths = ["src/**"]
run = "sh unit.sh"'
add_script t1.sh "echo ok"
add_script dev.sh "echo ok"
add_script sim.sh "echo ok"
add_script unit.sh "echo ok"
change
verify VERIFY_STAGE=device
assert_jq '[.checks[].name] == ["device: sh dev.sh", "test_when: sh sim.sh"]'
verify VERIFY_STAGE=test
assert_jq '[.checks[].name] == ["test: sh t1.sh", "test_when: sh unit.sh"]'
cd / || exit 1

case_begin "device: VERIFY_DEFER leaves a changed device stage for the end of the review (#4117)"
runs=$(scratch_dir)/runs
cmd_repo "[commands]
device = [\"sh dev.sh\"]"
add_script dev.sh "echo ran >> $runs"
change
verify VERIFY_STAGE=device VERIFY_DEFER=true
assert_jq '.passed and .markers == ["device_pending"] and .stages[0].status == "deferred" and (.stages[0] | has("passed_on") | not)'
assert_jq '[.checks[].status] == ["skipped"]'
[ ! -f "$runs" ] || fail "the device check ran while deferred"
verify VERIFY_STAGE=device VERIFY_DEFER=false
assert_jq '.passed and .markers == [] and .stages[0].status == "pass"'
[ -f "$runs" ] || fail "the device check didn't run without VERIFY_DEFER"
# Its files haven't changed since: skipped as before, not deferred.
verify VERIFY_STAGE=device VERIFY_DEFER=1
assert_jq '.markers == [] and .stages[0].status == "pass" and (.stages[0].passed_on | length) == 40'
cd / || exit 1

case_begin "device: --defer is refused without --stage device"
cmd_repo '[commands]
test = ["true"]'
change
verify VERIFY_STAGE=test VERIFY_DEFER=true
assert_exit_nonzero
assert_stderr_contains "needs --stage device"
cd / || exit 1

# --- the new keys -----------------------------------------------------------------------

case_begin "config: an unknown stage is a config error naming the line"
cmd_repo '[commands]
test = ["true"]

[stages]
order = ["lint", "bild", "test", "device"]'
change
verify
assert_jq '.passed == false and .checks[0].name == "verify config"'
assert_context_contains 'unknown stage `bild` in [stages] order'
assert_context_contains '.conductor/verify.toml:5'
cd / || exit 1

case_begin "config: [[test_when]] stage must be test or device"
cmd_repo '[[test_when]]
paths = ["src/**"]
run = "true"
stage = "lint"'
change
verify
assert_context_contains '[[test_when]] `stage` must be "test" or "device", got `lint`'
cd / || exit 1

case_begin "config: a command's own timeout and [stages] timeout end it"
cmd_repo '[commands]
test = [{ run = "sleep 30", timeout = 1 }, "sleep 30"]

[stages]
timeout = 2'
change
verify VERIFY_STAGE=test
assert_jq '[.checks[] | .summary] == ["timed out after 1 s", "timed out after 2 s"]'
assert_jq '[.checks[] | .seconds] | all(. < 10)'
cd / || exit 1

case_begin "config: a timeout written as a duration ends it as the bare number does (#4606)"
cmd_repo '[commands]
test = [{ run = "sleep 30", timeout = "1s" }, "sleep 30"]

[stages]
timeout = "2s"'
change
verify VERIFY_STAGE=test
assert_jq '[.checks[] | .summary] == ["timed out after 1 s", "timed out after 2 s"]'
assert_jq '[.checks[] | .seconds] | all(. < 10)'
cd / || exit 1

case_begin "config: a timeout out of range is a config error showing a valid duration (#4606)"
cmd_repo '[commands]
test = ["true"]

[stages]
timeout = "0s"'
change
verify
assert_jq '.passed == false and .checks[0].name == "verify config"'
assert_context_contains '`timeout` must be a duration from "1s" to "24h"'
assert_context_contains 'such as "30m"'
assert_context_contains '.conductor/verify.toml:5'
cd / || exit 1

case_begin "config: a reader that can't read the output falls back to the exit code, with a note"
cmd_repo '[commands]
test = [{ run = "echo nothing useful; exit 1", reader = "cargo" }]'
change
verify VERIFY_STAGE=test
assert_context_contains 'reader cargo could not read the output; read by exit code'
assert_jq '.failures == ["test: echo nothing useful; exit 1"]'
cd / || exit 1

case_begin "config: [output] max_failures caps failures, failure_count keeps them all"
cmd_repo '[commands]
test = ["sh a.sh", "sh b.sh", "sh c.sh"]

[output]
max_failures = 2'
add_script a.sh "exit 1"
add_script b.sh "exit 1"
add_script c.sh "exit 1"
change
verify VERIFY_STAGE=test
assert_jq '(.failures | length) == 2 and .failure_count == 3'
cd / || exit 1

# --- output the shell never handled -----------------------------------------------------

case_begin "output: a command killed by a signal fails with its exit status"
cmd_repo '[commands]
test = ["sh t.sh"]'
add_script t.sh 'echo before; kill -9 $$'
change
verify VERIFY_STAGE=test
assert_jq '.checks[0].status == "fail" and .checks[0].summary == "exited 137"'
cd / || exit 1

case_begin "output: ANSI colour is stripped from the context"
cmd_repo '[commands]
test = ["sh t.sh"]'
add_script t.sh 'printf "\033[31merror\033[0m: bad thing\n"; exit 1'
change
verify VERIFY_STAGE=test
assert_context_contains 'error: bad thing'
assert_jq '(.context | contains("\u001b")) | not'
cd / || exit 1

case_begin "output: invalid UTF-8 still gives a JSON result"
cmd_repo '[commands]
test = ["sh t.sh"]'
add_script t.sh "printf 'error: bad \\377 byte\\n'; exit 1"
change
verify VERIFY_STAGE=test
assert_context_contains 'error: bad � byte'
cd / || exit 1

case_begin "output: endless output is cut at 64 MiB and the run ends"
cmd_repo '[commands]
test = ["sh t.sh"]'
add_script t.sh 'yes | head -c 70000000; exit 1'
change
verify VERIFY_STAGE=test
assert_context_contains '[output truncated after 64 MiB]'
assert_jq '(.context | length) < 20000'
cd / || exit 1

# --- cancel -----------------------------------------------------------------------------

case_begin "cancel: SIGTERM ends the running command's process group and exits 143"
cmd_repo '[commands]
test = ["sh t.sh"]'
add_script t.sh "echo \$\$ > \"$TEST_TMP/cancel-pid\"; sleep 60 & echo \$! > \"$TEST_TMP/cancel-child\"; wait"
change
rm -f "$TEST_TMP/cancel-pid" "$TEST_TMP/cancel-child"
FEATURE_BASE_BRANCH=main VERIFY_STAGE=test bash "$SCRIPTS/verify.sh" > "$TEST_TMP/cancel-out" 2> "$TEST_TMP/cancel-err" &
vpid=$!
n=0
while [ ! -s "$TEST_TMP/cancel-child" ] && [ "$n" -lt 300 ]; do
  sleep 0.1
  n=$((n + 1))
done
if [ ! -s "$TEST_TMP/cancel-child" ]; then
  fail "the test command never started"
  kill -9 "$vpid" 2> /dev/null
  wait "$vpid" 2> /dev/null
else
  kill -TERM "$vpid"
  wait "$vpid"
  rc=$?
  assert_eq 143 "$rc" "exit code"
  child=$(cat "$TEST_TMP/cancel-child")
  n=0
  while kill -0 "$child" 2> /dev/null && [ "$n" -lt 100 ]; do
    sleep 0.1
    n=$((n + 1))
  done
  if kill -0 "$child" 2> /dev/null; then
    fail "the command's child $child still runs"
    kill -9 "$child" 2> /dev/null
  fi
  grep -q 'cancelled' "$TEST_TMP/cancel-err" || fail "stderr does not say it was cancelled: $(cat "$TEST_TMP/cancel-err")"
  [ ! -s "$TEST_TMP/cancel-out" ] || fail "a cancelled run printed a result: $(cat "$TEST_TMP/cancel-out")"
fi
rm -f "$TEST_TMP/cancel-pid" "$TEST_TMP/cancel-child" "$TEST_TMP/cancel-out" "$TEST_TMP/cancel-err"
cd / || exit 1

finish

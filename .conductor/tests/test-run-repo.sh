#!/usr/bin/env bash
# run.sh --repo DIR (#3595): a downstream repo's own fixture tests run on the base's harness,
# loading lib.sh and base libraries from the base through CONDUCTOR_PIPELINE_BASE.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

RUN_SH="$TESTS_DIR/run.sh"

# make_repo [fail] — a scratch repo with one script and one test; print its path.
make_repo() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$d/.conductor/scripts" "$d/.conductor/tests"
  cat > "$d/.conductor/scripts/x.sh" <<'EOF2'
#!/usr/bin/env bash
set -u
# shellcheck source=/dev/null
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")" || exit 1
# shellcheck source=/dev/null
source "$(lib_path lib-diff-range.sh)" || exit 1
type resolve_diff_range >/dev/null && echo "loaded base lib"
EOF2
  cat > "$d/.conductor/tests/test-x.sh" <<EOF2
#!/usr/bin/env bash
set -uo pipefail
# shellcheck source=/dev/null
source "\$(d=\$(dirname "\$0"); [ -f "\$d/lib.sh" ] && echo "\$d/lib.sh" \\
  || echo "\${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/tests/lib.sh")" || exit 1
case_begin "repo script loads a base library"
run_script x.sh
assert_exit 0
assert_stdout_contains "loaded base lib"
case_begin "forced result"
$([ "${1:-}" = fail ] && echo 'fail "forced"' || echo ':')
finish
EOF2
  echo "$d"
}

# run_repo ARGS... — run run.sh capturing everything, so nested PASS/FAIL lines never reach our own output.
run_repo() {
  STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" "$@" 2>&1)
  EXIT=$?
}

case_begin "a repo test runs with the base's lib.sh and libraries"
repo=$(make_repo)
run_repo --repo "$repo"
assert_exit 0
assert_stdout_contains "passed: 2, failed: 0"

case_begin "a named file resolves under the repo's tests"
repo=$(make_repo)
run_repo --repo "$repo" test-x.sh
assert_exit 0
assert_stdout_contains "== test-x.sh"

case_begin "a failing repo test makes run.sh fail"
repo=$(make_repo fail)
run_repo --repo "$repo"
assert_exit_nonzero
assert_stdout_contains "failed: 1"

case_begin "--repo on a dir without .conductor/tests fails"
run_repo --repo "$(scratch_dir)"
assert_exit_nonzero
assert_stdout_contains "no .conductor/tests"

case_begin "without --repo the pipeline variables stay unset"
t=$(scratch_dir)
cat > "$t/test-env.sh" <<'EOF2'
#!/usr/bin/env bash
[ -z "${CONDUCTOR_PIPELINE_BASE:-}" ] && [ -z "${CONDUCTOR_PIPELINE_REPO:-}" ] && echo "PASS  unset" || echo "FAIL  set"
EOF2
run_repo "$t/test-env.sh"
EXIT=$?
assert_exit 0
assert_stdout_contains "passed: 1, failed: 0"

case_begin "a calling step's WORKFLOW_RUN_ID doesn't reach the tests"
t=$(scratch_dir)
cat > "$t/test-run-id.sh" <<'EOF2'
#!/usr/bin/env bash
[ -z "${WORKFLOW_RUN_ID+set}" ] && echo "PASS  unset" || echo "FAIL  set"
EOF2
STDOUT=$(WORKFLOW_RUN_ID=01CALLER bash "$RUN_SH" "$t/test-run-id.sh" 2>&1)
EXIT=$?
assert_exit 0
assert_stdout_contains "passed: 1, failed: 0"

# Parallel runs (#3689).

# make_files NAME BODY [NAME BODY ...] — a scratch repo whose .conductor/tests holds a test file
# NAME per pair, running BODY; print its path.
make_files() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$d/.conductor/tests"
  while [ "$#" -ge 2 ]; do
    printf '#!/usr/bin/env bash\n%s\n' "$2" > "$d/.conductor/tests/$1"
    shift 2
  done
  echo "$d"
}

# run_jobs_env VALUE ARGS... — run_repo with RUN_JOBS set to VALUE (unset when empty).
run_jobs_env() {
  local v=$1
  shift
  if [ -n "$v" ]; then
    STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO RUN_JOBS="$v" bash "$RUN_SH" "$@" 2>&1)
  else
    STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO -u RUN_JOBS bash "$RUN_SH" "$@" 2>&1)
  fi
  EXIT=$?
}

# assert_stdout_is TEXT — the whole of STDOUT is TEXT.
assert_stdout_is() {
  [ "$STDOUT" = "$1" ] || fail "stdout differs; expected:
$1
got:
$STDOUT"
}

ordered=$(make_files \
  test-a.sh 'sleep 1; echo "PASS  a1"; echo "PASS  a2"' \
  test-b.sh 'sleep 0.5; echo "PASS  b"' \
  test-c.sh 'echo "PASS  c"')
ordered_out="== test-a.sh
PASS  a1
PASS  a2
== test-b.sh
PASS  b
== test-c.sh
PASS  c

passed: 4, failed: 0"

case_begin "-j 3 prints each file's block in file order when they finish in reverse"
run_repo --repo "$ordered" -j 3
assert_exit 0
assert_stdout_is "$ordered_out"

case_begin "-j 1 prints the same output as -j 3"
run_repo --repo "$ordered" -j 1
assert_exit 0
assert_stdout_is "$ordered_out"

case_begin "a failing file under -j fails the run, its lines under its own header"
repo=$(make_files \
  test-a.sh 'sleep 0.5; echo "PASS  a"' \
  test-b.sh 'echo "FAIL  b"; echo "  detail b"; exit 1' \
  test-c.sh 'echo "PASS  c"; exit 3')
run_repo --repo "$repo" -j 3
assert_exit_nonzero
assert_stdout_is "== test-a.sh
PASS  a
== test-b.sh
FAIL  b
  detail b
== test-c.sh
PASS  c
FAIL  test-c.sh: exited 3 without reporting a failed case

passed: 2, failed: 2"

case_begin "a temp leak from a file run in parallel fails the run and names the file"
repo=$(make_files \
  test-a.sh 'sleep 0.3; echo "PASS  a"' \
  test-leak.sh 'mktemp -d "$TMPDIR/leak.XXXXXX" >/dev/null; echo "PASS  leak"')
run_repo --repo "$repo" -j 2
assert_exit_nonzero
assert_stdout_contains "FAIL  temp leak: "
assert_stdout_contains "(test-leak.sh)"
assert_stdout_contains "passed: 2, failed: 1"

case_begin "each file gets its own empty CONDUCTOR_HOME and TMPDIR under the run dir"
body='echo "HOME $CONDUCTOR_HOME"; echo "TMP $TMPDIR"; [ -z "$(ls -A "$CONDUCTOR_HOME")" ] && echo "PASS  empty"; touch "$CONDUCTOR_HOME/mine"'
repo=$(make_files test-a.sh "$body" test-b.sh "$body")
run_repo --repo "$repo" -j 2
assert_exit 0
assert_stdout_contains "passed: 2, failed: 0"
homes=$(printf '%s\n' "$STDOUT" | sed -n 's/^HOME //p')
tmps=$(printf '%s\n' "$STDOUT" | sed -n 's/^TMP //p')
[ "$(printf '%s\n' "$homes" | sort -u | wc -l | tr -d ' ')" = 2 ] || fail "the homes are not distinct: $homes"
[ "$(printf '%s\n' "$tmps" | sort -u | wc -l | tr -d ' ')" = 2 ] || fail "the temp dirs are not distinct: $tmps"
printf '%s\n' "$homes" "$tmps" | grep -v '/pipeline-test-run\.[^/]*/slots/' >/dev/null && fail "a dir is outside the run dir's slots: $homes $tmps"

case_begin "a bad -j exits 2 with the usage line"
for bad in "-j 0" "-j x" "-j -1" "-j" "-j0" "--jobs 07"; do
  # shellcheck disable=SC2086
  run_repo --repo "$ordered" $bad
  [ "$EXIT" -eq 2 ] || fail "run.sh $bad exited $EXIT, want 2"
  case "$STDOUT" in *"usage: run.sh"*) ;; *) fail "run.sh $bad printed no usage: $STDOUT" ;; esac
done
run_jobs_env 0 --repo "$ordered"
assert_exit 2

case_begin "RUN_JOBS sets the job count, -j wins over it, and test files see it"
repo=$(make_files test-a.sh 'echo "JOBS $RUN_JOBS"; echo "PASS  a"')
run_jobs_env 2 --repo "$repo"
assert_exit 0
assert_stdout_contains "JOBS 2"
run_jobs_env 2 --repo "$repo" -j 3
assert_exit 0
assert_stdout_contains "JOBS 3"
run_jobs_env "" --repo "$repo"
assert_exit 0
grep -qE '^JOBS [1-9][0-9]*$' <<< "$STDOUT" || fail "no CPU-count default: $STDOUT"

case_begin "-j works before and after --repo, as -j N, -jN and --jobs N"
for args in "-j 2 --repo $ordered" "--repo $ordered -j2" "--jobs 2 --repo $ordered"; do
  # shellcheck disable=SC2086
  run_repo $args
  [ "$EXIT" -eq 0 ] || fail "run.sh $args exited $EXIT"
  assert_stdout_is "$ordered_out"
done

for jobs_arg in "" "-j 1"; do
case_begin "run.sh ${jobs_arg:-(default -j)} stopped with TERM stops the test, removes its run dir and exits 143 (#3692)"
repo=$(make_repo)
tmp=$(cd "$(scratch_dir)" && pwd)
marker="$tmp/started"
# Ends on its own after about 5s, so a run.sh that ignores TERM can't hang the suite.
cat > "$repo/.conductor/tests/test-slow.sh" <<EOF2
#!/usr/bin/env bash
touch "$marker"
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do sleep 0.25; done
echo "PASS  slow"
EOF2
# shellcheck disable=SC2086
env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO TMPDIR="$tmp" \
  bash "$RUN_SH" $jobs_arg --repo "$repo" test-slow.sh >"$tmp/out" 2>&1 &
pid=$!
n=0
while [ ! -e "$marker" ] && [ "$n" -lt 100 ]; do sleep 0.1; n=$((n + 1)); done
[ -e "$marker" ] || fail "the repo test never started"
[ -n "$(find "$tmp" -mindepth 1 -maxdepth 1 -name 'pipeline-test-run.*')" ] \
  || fail "run.sh's run dir is not under the test's TMPDIR ($tmp)"
kill -TERM "$pid" 2>/dev/null
wait "$pid"
EXIT=$?
assert_exit 143
left=$(find "$tmp" -mindepth 1 -maxdepth 1 -name 'pipeline-test-run.*')
[ -z "$left" ] || fail "run dir left behind: $left"
grep 'PASS  slow' "$tmp/out" >/dev/null && fail "the test file ran to the end: $(cat "$tmp/out")"
done


for jobs_arg in "" "-j 1"; do
case_begin "run.sh ${jobs_arg:-(default -j)} stopped with TERM also stops a test file's nested command (EXIT trap)"
repo=$(make_repo)
tmp=$(cd "$(scratch_dir)" && pwd)
marker="$tmp/started"
token="nested-sleep-$$-${jobs_arg// /}"
# Like test-pipeline-base.sh: an EXIT trap (as lib.sh sets) and a long command substitution, so
# the file's bash finishes that command before it acts on TERM. The nested command ends on
# its own after about 8s, so a run.sh that leaves it running can't hang the suite.
cat > "$repo/.conductor/tests/test-nested.sh" <<EOF2
#!/usr/bin/env bash
trap ':' EXIT
touch "$marker"
out=\$(bash -c 'exec -a $token sleep 8')
echo "PASS  nested"
EOF2
# shellcheck disable=SC2086
env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO TMPDIR="$tmp" \
  bash "$RUN_SH" $jobs_arg --repo "$repo" test-nested.sh >"$tmp/out" 2>&1 &
pid=$!
n=0
while [ ! -e "$marker" ] && [ "$n" -lt 100 ]; do sleep 0.1; n=$((n + 1)); done
[ -e "$marker" ] || fail "the repo test never started"
[ -n "$(find "$tmp" -mindepth 1 -maxdepth 1 -name 'pipeline-test-run.*')" ] \
  || fail "run.sh's run dir is not under the test's TMPDIR ($tmp)"
sleep 0.3
kill -TERM "$pid" 2>/dev/null
wait "$pid"
EXIT=$?
assert_exit 143
sleep 0.5
pgrep -f "$token" >/dev/null && { pkill -f "$token"; fail "the nested command outlived run.sh"; }
left=$(find "$tmp" -mindepth 1 -maxdepth 1 -name 'pipeline-test-run.*')
[ -z "$left" ] || fail "run dir left behind: $left"
done

# The real-temp-dir check (#4223). Each case gives its nested runs a TMPDIR of their own, so the
# outer suite's runs never share it.

case_begin "a test that writes pipeline-test* to the real temp dir fails the run"
tmp=$(cd "$(scratch_dir)" && pwd)
# The run's real temp dir, reached by a hard-coded derivation instead of $TMPDIR.  (% not %%: this suite may itself run inside a run dir.)
repo=$(make_files test-hard.sh 'touch "${TMPDIR%/pipeline-test-run.*}/pipeline-test-hardcoded"; echo "PASS  hard"')
STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO TMPDIR="$tmp" \
  bash "$RUN_SH" --repo "$repo" 2>&1)
EXIT=$?
assert_exit_nonzero
assert_stdout_contains "FAIL  temp leak: $tmp/pipeline-test-hardcoded"
assert_stdout_contains "passed: 1, failed: 1"

case_begin "a concurrent run's pipeline-test* entry in the shared temp dir doesn't fail this run"
tmp=$(cd "$(scratch_dir)" && pwd)
# Run A starts, then waits (up to about 20s) for run B to finish before it ends.
repo_a=$(make_files test-a.sh "touch \"$tmp/a-started\"
n=0
while [ ! -e \"$tmp/go\" ] && [ \"\$n\" -lt 200 ]; do sleep 0.1; n=\$((n + 1)); done
echo \"PASS  a\"")
# Run B creates an entry in the shared real temp dir.
repo_b=$(make_files test-b.sh "touch \"$tmp/pipeline-test-from-b\"; echo \"PASS  b\"")
env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO TMPDIR="$tmp" \
  bash "$RUN_SH" --repo "$repo_a" >"$tmp/out-a" 2>&1 &
pid=$!
n=0
while [ ! -e "$tmp/a-started" ] && [ "$n" -lt 200 ]; do sleep 0.1; n=$((n + 1)); done
[ -e "$tmp/a-started" ] || fail "run A's test never started: $(cat "$tmp/out-a")"
out_b=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO TMPDIR="$tmp" \
  bash "$RUN_SH" --repo "$repo_b" 2>&1)
touch "$tmp/go"
wait "$pid"
EXIT=$?
STDOUT=$(cat "$tmp/out-a")
assert_exit 0
assert_stdout_not_contains "FAIL  temp leak"
assert_stdout_contains "WARN  temp entry"
assert_stdout_contains "$tmp/pipeline-test-from-b"
assert_stdout_contains "passed: 1, failed: 0"
case "$out_b" in *"FAIL  temp leak"*) fail "run B blamed itself, though run A was running: $out_b" ;; esac
log=$(cat "$tmp/pipeline-test-runs.log" 2>/dev/null)
[ "$(grep -c ' .*/pipeline-test-run\.' <<<"$log")" = 2 ] || fail "the run registry doesn't list both runs: $log"

finish

#!/usr/bin/env bash
# ci-check-result.sh against a stub gh: a CI check's result for one commit, and a path-filtered
# job that reported success without running its step (#3684).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The stub gh, driven by files in $GH_STUB_DIR:
#   runs.json   what `gh api repos/o/r/commits/<sha>/check-runs?...` prints
#   job.json    what `gh api repos/o/r/actions/jobs/<id>` prints
#   fail.all    every call fails with an HTTP 401 error
#   calls       written: one line per call
# Any other call fails loudly, so a test can't reach the network.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
if [ -f "$d/fail.all" ]; then echo "gh stub: HTTP 401 bad credentials" >&2; exit 1; fi
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api repos/o/r/commits/"*) cat "$d/runs.json"; exit 0 ;;
  "api repos/o/r/actions/jobs/"*) cat "$d/job.json"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

SHA=0123456789abcdef0123456789abcdef01234567
URL=https://github.com/o/r/actions/runs/1/job/42

new_case() {
  stub=$(scratch_dir)
  write_stub "$stub"
  : > "$stub/calls"
}

# runs CHECK_RUNS_JSON_ARRAY / steps STEPS_JSON_ARRAY — write the stub's answers.
runs() { printf '{"total_count":1,"check_runs":%s}\n' "$1" > "$stub/runs.json"; }
steps() { printf '{"id":42,"steps":%s}\n' "$1" > "$stub/job.json"; }

run_ccr() { # ARGS...
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(env PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    bash "$SCRIPTS/ci-check-result.sh" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

DONE_OK="[{\"id\":42,\"name\":\"Pipeline Scripts\",\"status\":\"completed\",\"conclusion\":\"success\",\"html_url\":\"$URL\"}]"
STEP_NAME="Run pipeline script tests"

case_begin "the step ran and passed: pass with the job URL"
new_case
runs "$DONE_OK"
steps '[{"name":"Install rustfmt","conclusion":"success"},{"name":"Run pipeline script tests (parallel, -j = nproc)","conclusion":"success"}]'
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 0
assert_stdout_contains "result=pass"
assert_stdout_contains "url=$URL"
assert_stdout_contains "sha=0123456"
assert_eq "yes" "$(grep "commits/$SHA/check-runs?check_name=Pipeline%20Scripts" "$stub/calls" >/dev/null && echo yes || echo no)" "asks for this sha and check"
assert_eq "yes" "$(grep "actions/jobs/42" "$stub/calls" >/dev/null && echo yes || echo no)" "reads the job of the check run"

case_begin "the job succeeded but the step was skipped by the path filter: skipped, exit 3"
new_case
runs "$DONE_OK"
steps '[{"name":"Install rustfmt","conclusion":"skipped"},{"name":"Run pipeline script tests (parallel, -j = nproc)","conclusion":"skipped"}]'
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 3
assert_stdout_contains "result=skipped"
assert_stdout_not_contains "result=pass"

case_begin "no check run on the sha: missing, exit 3, empty url"
new_case
runs '[]'
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 3
assert_stdout_contains "result=missing"
assert_stdout_contains "url="
assert_eq "no" "$(grep "actions/jobs" "$stub/calls" >/dev/null && echo yes || echo no)" "no job read"

case_begin "a check run still in progress: pending, exit 3"
new_case
runs "[{\"id\":42,\"name\":\"Pipeline Scripts\",\"status\":\"in_progress\",\"conclusion\":null,\"html_url\":\"$URL\"}]"
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 3
assert_stdout_contains "result=pending"

case_begin "a failed check run: fail, exit 1, with the url"
new_case
runs "[{\"id\":42,\"name\":\"Pipeline Scripts\",\"status\":\"completed\",\"conclusion\":\"failure\",\"html_url\":\"$URL\"}]"
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 1
assert_stdout_contains "result=fail"
assert_stdout_contains "url=$URL"

case_begin "a failed step in a succeeded job: fail, exit 1"
new_case
runs "$DONE_OK"
steps '[{"name":"Run pipeline script tests (parallel, -j = nproc)","conclusion":"failure"}]'
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 1
assert_stdout_contains "result=fail"

case_begin "a re-run: the newest check run wins"
new_case
runs "[{\"id\":50,\"name\":\"Pipeline Scripts\",\"status\":\"completed\",\"conclusion\":\"success\",\"html_url\":\"https://github.com/o/r/actions/runs/2/job/50\"},{\"id\":42,\"name\":\"Pipeline Scripts\",\"status\":\"completed\",\"conclusion\":\"failure\",\"html_url\":\"$URL\"}]"
steps '[{"name":"Run pipeline script tests (parallel, -j = nproc)","conclusion":"success"}]'
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 0
assert_stdout_contains "result=pass"
assert_stdout_contains "job/50"
assert_eq "yes" "$(grep "actions/jobs/50" "$stub/calls" >/dev/null && echo yes || echo no)" "reads the newest run's job"

case_begin "a check run of another name is ignored"
new_case
runs "[{\"id\":42,\"name\":\"Pipeline Scripts (other)\",\"status\":\"completed\",\"conclusion\":\"success\",\"html_url\":\"$URL\"}]"
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 3
assert_stdout_contains "result=missing"

case_begin "the named step is not in the job: missing, exit 3"
new_case
runs "$DONE_OK"
steps '[{"name":"Install rustfmt","conclusion":"success"},{"name":"Run the renamed tests","conclusion":"success"}]'
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 3
assert_stdout_contains "result=missing"
assert_stderr_contains "no step named"

case_begin "no step name and a successful check: pass without reading the job"
new_case
runs "$DONE_OK"
run_ccr "$SHA" "Pipeline Scripts"
assert_exit 0
assert_stdout_contains "result=pass"
assert_eq "no" "$(grep "actions/jobs" "$stub/calls" >/dev/null && echo yes || echo no)" "no job read"

case_begin "a skipped check conclusion: skipped, exit 3"
new_case
runs "[{\"id\":42,\"name\":\"Pipeline Scripts\",\"status\":\"completed\",\"conclusion\":\"skipped\",\"html_url\":\"$URL\"}]"
run_ccr "$SHA" "Pipeline Scripts"
assert_exit 3
assert_stdout_contains "result=skipped"

case_begin "gh failing: exit 2"
new_case
: > "$stub/fail.all"
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 2
assert_stdout_not_contains "result="

case_begin "unreadable check runs: exit 2"
new_case
echo 'not json' > "$stub/runs.json"
run_ccr "$SHA" "Pipeline Scripts" "$STEP_NAME"
assert_exit 2

case_begin "bad usage: exit 2"
new_case
run_ccr "not-a-sha" "Pipeline Scripts"
assert_exit 2
run_ccr "$SHA"
assert_exit 2

finish

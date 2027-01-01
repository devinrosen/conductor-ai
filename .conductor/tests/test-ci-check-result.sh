#!/usr/bin/env bash
# ci-check-result.sh against a stub gh: a CI check's result for one commit, and a path-filtered
# job that reported success without running its step (#3684). Of two runs of a check or workflow on
# the commit, the newest counts, so a cancelled older one doesn't (#4775).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh, driven by files in $GH_STUB_DIR:
#   runs.json   what `gh api repos/o/r/commits/<sha>/check-runs?...` prints
#   job.json    what `gh api repos/o/r/actions/jobs/<id>` prints
#   actions.json, jobs-<run>.json, arts-<run>.json
#               for --report: the commit's workflow runs, a run's jobs and its artifacts
#   dl/<name>/  the files of the artifact <name>, copied by `gh run download`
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
  "api repos/o/r/actions/runs?head_sha="*) cat "$d/actions.json"; exit 0 ;;
  "api repos/o/r/actions/runs/"*/artifacts\?*) id="${2#repos/o/r/actions/runs/}"; cat "$d/arts-${id%%/*}.json"; exit 0 ;;
  "api --paginate") id="${3#repos/o/r/actions/runs/}"; cat "$d/jobs-${id%%/*}.json"; exit 0 ;;
  "run download")
    [ "$4 $5 $6 $8" = "-R o/r -n -D" ] && [ -d "$d/dl/$7" ] || { echo "gh stub: no artifact" >&2; exit 1; }
    cp "$d/dl/$7/"* "$9/"; exit 0 ;;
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

# run_of ID STATUS CONCLUSION — a check run of Pipeline Scripts on the sha.
run_of() {
  jq -nc --argjson id "$1" --arg s "$2" --arg c "$3" '{id: $id, name: "Pipeline Scripts", status: $s,
    conclusion: (if $c == "" then null else $c end), html_url: "https://github.com/o/r/actions/runs/\($id)/job/\($id)"}'
}

case_begin "a check cancelled on the sha's older run and passed on its newer one is passed (#4775)"
new_case
runs "[$(run_of 40 completed cancelled),$(run_of 41 completed success)]"
run_ccr "$SHA" "Pipeline Scripts"
assert_exit 0
assert_stdout_contains "result=pass"
assert_stdout_contains "job/41"

case_begin "a check cancelled on the sha's older run and pending on its newer one is pending (#4775)"
new_case
runs "[$(run_of 40 completed cancelled),$(run_of 41 queued "")]"
run_ccr "$SHA" "Pipeline Scripts"
assert_exit 3
assert_stdout_contains "result=pending"
assert_stdout_contains "job/41"

case_begin "a check whose newest run on the sha was cancelled is failed, as today (#4775)"
new_case
runs "[$(run_of 41 completed cancelled),$(run_of 40 completed success)]"
run_ccr "$SHA" "Pipeline Scripts"
assert_exit 1
assert_stdout_contains "result=fail"
assert_stdout_contains "job/41"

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

# --- The report (#4364) ----------------------------------------------------------------------

# actions STATUS... — one run per status, of workflow 1, 2, …, with ids 101, 102, …, started at 10:00.
actions() {
  local n=0 st all='[]'
  for st in "$@"; do
    n=$((n + 1))
    all=$(jq -c --argjson n "$n" --arg s "$st" '. + [{id: (100 + $n), workflow_id: $n, name: "CI \($n)", status: $s,
      html_url: "https://ci/\($n)", run_started_at: "2026-01-01T10:00:00Z"}]' <<< "$all")
    echo '{"jobs":[]}' > "$stub/jobs-$((100 + n)).json"
    echo '{"artifacts":[]}' > "$stub/arts-$((100 + n)).json"
  done
  jq -c '{workflow_runs: .}' <<< "$all" > "$stub/actions.json"
}
# job RUN NAME STATUS STEPS_JSON — add a job to run RUN. Each step is [name, conclusion].
job() {
  jq -c --arg n "$2" --arg s "$3" --argjson st "$4" '.jobs += [{name: $n, status: $s, html_url: "https://ci/job/\($n)",
    steps: ($st | map({name: .[0], conclusion: .[1]}))}]' "$stub/jobs-$1.json" > "$stub/tmp" && mv "$stub/tmp" "$stub/jobs-$1.json"
}
artifact() { # RUN NAME CREATED_AT
  jq -c --arg n "$2" --arg c "$3" '.artifacts += [{id: 1, name: $n, expired: false, created_at: $c}]' \
    "$stub/arts-$1.json" > "$stub/tmp" && mv "$stub/tmp" "$stub/arts-$1.json"
}
lists() { # PASSED FAILED
  mkdir -p "$stub/dl/passed-tests"
  printf '%s' "$1" > "$stub/dl/passed-tests/passed-tests.txt"
  printf '%s' "$2" > "$stub/dl/passed-tests/failed-tests.txt"
}
run_report() {
  REPORT_DIR=$(mktemp -d "$TEST_TMP/report.XXXXXX")
  run_ccr --report "$SHA" --dir "$REPORT_DIR"
}
report_jq() {
  jq -e "$1" "$REPORT_DIR/report.json" > /dev/null 2>&1 \
    || fail "report check failed: $1; report: $(cat "$REPORT_DIR/report.json" 2>/dev/null)"
}

case_begin "--report: a ran: step passes, is skipped with its check, fails with it, or is still to come"
new_case
actions in_progress
job 101 A completed '[["Run fmt","success"],["ran: passed","success"],["Run x","skipped"],["ran: skipped","skipped"]]'
job 101 B completed '[["Run y","failure"],["ran: failed","skipped"],["ran: failed too","skipped"],["Run z","skipped"],["ran: after a failure","skipped"]]'
job 101 C in_progress '[["Run w",null],["ran: to come",null]]'
job 101 D completed '[["Run v","timed_out"],["ran: timed out","skipped"],["Run u","cancelled"],["ran: cancelled","skipped"]]'
job 101 E queued '[]'
run_report
assert_exit 0
report_jq '.complete == false and .runs == 1'
report_jq '.checks | map_values(.result) == {"passed": "pass", "skipped": "not_run", "failed": "fail", "failed too": "fail",
  "after a failure": "not_run", "to come": "pending", "timed out": "fail", "cancelled": "not_run"}'
report_jq '.checks.passed | .job == "A" and .url == "https://ci/job/A"'
report_jq '.tests.result == "pending"'

case_begin "--report: a name in several jobs is fail, then pass, then pending, then not run"
new_case
actions completed completed
job 101 A completed '[["c","skipped"],["ran: one","skipped"],["d","success"],["ran: two","success"]]'
job 102 B completed '[["c","success"],["ran: one","success"],["d","failure"],["ran: two","skipped"]]'
run_report
assert_exit 0
report_jq '.complete and .checks.one.result == "pass" and .checks.two.result == "fail"'

case_begin "--report: only the newest run of a workflow counts"
new_case
actions completed completed
jq -c '.workflow_runs[].workflow_id = 1' "$stub/actions.json" > "$stub/tmp" && mv "$stub/tmp" "$stub/actions.json"
job 101 A completed '[["c","success"],["ran: one","success"]]'
job 102 A completed '[["c","failure"],["ran: one","skipped"]]'
run_report
report_jq '.runs == 1 and .checks.one.result == "fail"'

# two_runs STATUS — two runs of workflow 1 on the commit: 101, finished, and the newer 102 with STATUS.
two_runs() {
  actions completed "$1"
  jq -c '.workflow_runs[].workflow_id = 1' "$stub/actions.json" > "$stub/tmp" && mv "$stub/tmp" "$stub/actions.json"
}

case_begin "--report: a job cancelled in the older run and passed in the newer one is passed (#4775)"
new_case
two_runs completed
job 101 A completed '[["c","cancelled"],["ran: one","skipped"]]'
job 102 A completed '[["c","success"],["ran: one","success"]]'
run_report
assert_exit 0
report_jq '.runs == 1 and .complete and .checks.one.result == "pass" and .checks.one.url == "https://ci/job/A"'

case_begin "--report: a job cancelled in the older run and still running in the newer one is pending (#4775)"
new_case
two_runs in_progress
job 101 A completed '[["c","cancelled"],["ran: one","skipped"]]'
job 102 A in_progress '[["c",null],["ran: one",null]]'
run_report
assert_exit 0
report_jq '.runs == 1 and .complete == false and .checks.one.result == "pending"'

case_begin "--report: a job cancelled in the newest run doesn't count as run, as today (#4775)"
new_case
two_runs completed
job 101 A completed '[["c","success"],["ran: one","success"]]'
job 102 A completed '[["c","cancelled"],["ran: one","skipped"]]'
run_report
assert_exit 0
report_jq '.runs == 1 and .checks.one.result == "not_run"'

case_begin "--report: the test lists and the base commit are read from the artifacts"
new_case
actions completed
artifact 101 passed-tests 2026-01-01T10:05:00Z
artifact 101 ci-base 2026-01-01T10:01:00Z
lists $'core m::one\ncore::cli runs it\n' ""
mkdir -p "$stub/dl/ci-base"
echo "$SHA" > "$stub/dl/ci-base/ci-base"
run_report
assert_exit 0
report_jq ".base == \"$SHA\" and .tests.result == \"pass\" and .tests.url == \"https://ci/1\""
assert_eq "core m::one core::cli runs it" "$(paste -sd ' ' - < "$(jq -r .tests.passed_file "$REPORT_DIR/report.json")")" "passed tests"
assert_eq "" "$(cat "$(jq -r .tests.failed_file "$REPORT_DIR/report.json")")" "failed tests"

case_begin "--report: empty lists are valid; a bad line or a missing file is unreadable"
new_case
actions completed
artifact 101 passed-tests 2026-01-01T10:05:00Z
lists "" ""
run_report
report_jq '.tests.result == "pass"'
lists $'core m::one\n<html>\n' ""
run_report
assert_exit 0
report_jq '.tests.result == "unreadable" and .tests.passed_file == null'
rm "$stub/dl/passed-tests/failed-tests.txt"
run_report
report_jq '.tests.result == "unreadable"'
rm -r "$stub/dl"
run_report
assert_exit 0
report_jq '.tests.result == "unreadable"'

case_begin "--report: no artifact is missing once the run ended; an earlier attempt's is pending until then"
new_case
actions completed
run_report
report_jq '.tests.result == "missing"'
actions in_progress
artifact 101 passed-tests 2026-01-01T09:00:00Z
lists "" ""
run_report
report_jq '.tests.result == "pending"'

case_begin "--report: no run on the commit is not complete"
new_case
actions
run_report
assert_exit 0
report_jq '.runs == 0 and .complete == false and .checks == {}'

case_begin "--report: a gh failure, an unreadable answer and bad usage exit 2"
new_case
: > "$stub/fail.all"
run_report
assert_exit 2
rm "$stub/fail.all"
echo '<html>' > "$stub/actions.json"
run_report
assert_exit 2
run_ccr --report 0123456 --dir "$TEST_TMP"
assert_exit 2
run_ccr --report "$SHA"
assert_exit 2

finish

#!/usr/bin/env bash
# wait-for-pr-checks.sh end to end against the stub gh of lib-verify-and-merge.sh: its wait for
# the required checks, checks that aren't required (#4105), its progress lines (#4329), ON_FAIL=report
# (#4216), the base branch's required contexts from its rules (#4269), a PR that starts to
# conflict with its base (#4628) and a cancelled check that a newer run of the head replaced
# (#4775). The rerun of a check that failed on an infrastructure error is in test-ci-rerun.sh.
#
# Scripts: .conductor/scripts/wait-for-pr-checks.sh, .conductor/scripts/check-pr-ready.sh.
# Split from test-verify-and-merge.sh (#4696); the stub gh and the helpers these files share are in
# lib-verify-and-merge.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

# --- wait-for-pr-checks.sh ---

# no_checks_seq N [MESSAGE] — checks.seq/N is gh's "no required checks" answer, or MESSAGE (no JSON, exit 1).
no_checks_seq() { seq "$1" "" 1; echo "${2:-no required checks reported on the 'x' branch}" > "$stub/checks.seq/$1.err"; }
# What gh prints when the branch has no checks at all (#3782).
NO_CI="no checks reported on the 'x' branch"

case_begin "ready: no checks at first, then they appear and pass: waits and reads them (#3642)"
new_case
no_checks_seq 0
no_checks_seq 1
seq 2 "$ALL_PASS"
run_ready EMPTY_CHECKS_POLLS=8
assert_exit 0
assert_marker pr_ready
assert_jq '.required_checks == "Clippy,Test"'
assert_stderr_contains "waiting up to"
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
case "$STDERR" in *"continuing."*) fail "warned about no checks after they appeared: $STDERR" ;; esac

case_begin "ready: no checks at first, then pending: checks_pending, or refused with WAIT_FOR_CHECKS=false"
new_case
no_checks_seq 0
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
run_ready EMPTY_CHECKS_POLLS=8
assert_exit 0
assert_marker checks_pending
assert_jq '.required_checks == "Clippy,Test"'
rm -f "$stub/checks.n"
run_ready EMPTY_CHECKS_POLLS=8 WAIT_FOR_CHECKS=false
assert_exit 1
assert_stderr_contains "required checks still running: Test"
assert_stop_marker

case_begin "ready: no checks at first, then failing: refused"
new_case
no_checks_seq 0
seq 1 '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' 1
run_ready EMPTY_CHECKS_POLLS=8
assert_exit 1
assert_stderr_contains "required check failing: Clippy"
assert_stop_marker

case_begin "ready: \"no checks reported\" at first, then they appear and pass: reads them (#3782)"
new_case
no_checks_seq 0 "$NO_CI"
seq 1 "$ALL_PASS"
run_ready EMPTY_CHECKS_POLLS=8
assert_exit 0
assert_marker pr_ready
assert_jq '.required_checks == "Clippy,Test"'
assert_eq "2" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
case "$STDERR" in *"continuing."*) fail "warned about no checks after they appeared: $STDERR" ;; esac

case_begin "ready: \"no checks reported\" at first, then failing: refused (#3782)"
new_case
no_checks_seq 0 "$NO_CI"
seq 1 '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' 1
run_ready EMPTY_CHECKS_POLLS=8
assert_exit 1
assert_stderr_contains "required check failing: Clippy"
assert_stop_marker

for msg in "$NO_CI" "no required checks reported on the 'x' branch"; do
  case_begin "ready: the base says PRs run no CI, \"${msg% on the*}\": no wait, warning kept (#3812)"
  new_case
  base_pipeline_toml "$NO_CI_TOML"
  no_checks "$msg"
  run_ready EMPTY_CHECKS_POLLS=2
  assert_exit 0
  assert_marker pr_ready
  assert_jq '.required_checks == ""'
  assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
  assert_no_sleep
  assert_stderr_contains "sets [ci] pr_checks = false; not waiting"
  assert_stderr_contains "Warning: ${msg% on the*} for PR #7; continuing."
done

case_begin "ready: the base says PRs run no CI, but a check fails or is pending: handled as usual (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
echo '[{"name":"Clippy","bucket":"fail"},{"name":"Test","bucket":"pass"}]' > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 1
assert_stderr_contains "required check failing: Clippy"
assert_stop_marker
echo '[{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
echo 8 > "$stub/checks.rc"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_marker checks_pending
run_ready EMPTY_CHECKS_POLLS=2 WAIT_FOR_CHECKS=false
assert_exit 1
assert_stderr_contains "required checks still running: Test"

case_begin "ready: the no-CI setting only on the PR branch is ignored (#3812)"
new_case
pr_pipeline_toml "$NO_CI_TOML"
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2 SIGNED_OFF=true
assert_exit 0
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_slept

case_begin "ready: a PR that turns the base's no-CI setting off or removes it still doesn't wait (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
pr_pipeline_toml '[ci]
pr_checks = true'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2 SIGNED_OFF=true
assert_exit 0
assert_no_sleep
git rm -q .conductor/pipeline.toml && git commit -q -m "pr: no pipeline.toml"
review_head
run_ready EMPTY_CHECKS_POLLS=2 SIGNED_OFF=true
assert_exit 0
assert_no_sleep

case_begin "ready: formatting of the no-CI setting: spaces, comments and a later table (#3812)"
new_case
base_pipeline_toml '# pr_checks = true
base = "0.30.0"
  [ ci ]  # no CI here
  pr_checks=false # none

[review]
delivery = "review"'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_no_sleep

case_begin "ready: pr_checks = true, or the key in another table: waits, no note (#3812)"
for toml in '[ci]
pr_checks = true' '[ci]
[review]
pr_checks = false' '[ci]
# pr_checks = false'; do
  new_case
  base_pipeline_toml "$toml"
  no_checks "$NO_CI"
  run_ready EMPTY_CHECKS_POLLS=2
  assert_exit 0
  assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
  assert_slept
  case "$STDERR" in *"must be true or false"*) fail "unexpected note: $STDERR" ;; esac
done

case_begin "ready: an invalid pr_checks: a note, and waits (#3812)"
new_case
base_pipeline_toml '[ci]
pr_checks = "false"'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_stderr_contains '[ci] pr_checks in .conductor/pipeline.toml on origin/release/0.22.2 must be true or false, got "false"'
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_slept

case_begin "ready: the base says [ci] runs_on_prs = false: no wait, as with its old name pr_checks (#4605)"
new_case
base_pipeline_toml '[ci]
runs_on_prs = false'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_marker pr_ready
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_no_sleep
assert_stderr_contains "sets [ci] runs_on_prs = false; not waiting"

case_begin "ready: runs_on_prs = false only on the PR branch is ignored, as pr_checks is (#4605)"
new_case
pr_pipeline_toml '[ci]
runs_on_prs = false'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2 SIGNED_OFF=true
assert_exit 0
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_slept

case_begin "ready: runs_on_prs and pr_checks together on the base: a note naming both, and waits (#4605)"
new_case
base_pipeline_toml '[ci]
pr_checks = false
runs_on_prs = false'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_stderr_contains '`[ci] pr_checks` and `[ci] runs_on_prs` are the same setting'
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_slept

case_begin "ready: an invalid runs_on_prs: a note naming it, and waits (#4605)"
new_case
base_pipeline_toml '[ci]
runs_on_prs = no'
no_checks "$NO_CI"
run_ready EMPTY_CHECKS_POLLS=2
assert_exit 0
assert_stderr_contains '[ci] runs_on_prs in .conductor/pipeline.toml on origin/release/0.22.2 must be true or false, got no'
assert_eq "3" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_slept

# infra_case [LOG_LINE] — new_case with the required check Test failing on an Actions job whose log
# has this line (default: a broken download). FAIL_1 and FAIL_2 are that check in attempts 1 and 2.
infra_case() {
  new_case
  jq -nc --arg h "$head" '{id: 5, run_attempt: 1, status: "completed", head_sha: $h, path: ".github/workflows/ci.yml"}' > "$stub/run.json"
  echo '{"jobs":[{"id":51,"name":"Test","status":"completed","conclusion":"failure","steps":[]}]}' > "$stub/jobs.json"
  echo '{"jobs":[{"id":52,"name":"Test","status":"completed","conclusion":"failure","steps":[]}]}' > "$stub/jobs.2.json"
  echo "2026-01-02T10:00:15.0000000Z ${1:-curl: (56) Recv failure: Connection reset by peer}" > "$stub/job.log"
  FAIL_1='[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail","link":"https://github.com/o/r/actions/runs/5/job/51"}]'
  FAIL_2='[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail","link":"https://github.com/o/r/actions/runs/5/job/52"}]'
  seq 0 "$FAIL_1" 1
}
reruns() { if [ -f "$stub/reruns" ]; then wc -l < "$stub/reruns" | tr -d ' '; else echo 0; fi; }

case_begin "ready: a check that failed on an infrastructure error is rerun: checks_pending (#4304)"
infra_case
run_ready
assert_exit 0
assert_marker checks_pending
assert_eq "1" "$(reruns)" "reruns"
assert_jq '.required_checks == "Clippy,Test"'
assert_context_contains "waiting for required checks: Test"
assert_context_contains "reran the failed jobs of CI run 5 once after an infrastructure error: Test failed with"

case_begin "ready: a rerun with WAIT_FOR_CHECKS=false: waits for the checks itself, then goes on (#4304)"
infra_case
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
seq 2 "$ALL_PASS"
echo 0 > "$stub/clock"
run_ready WAIT_FOR_CHECKS=false FAKE_CLOCK="$stub/clock" POLL_INTERVAL=1
assert_exit 0
assert_marker pr_ready
assert_no_marker checks_green
assert_eq "1" "$(reruns)" "reruns"
assert_eq "3" "$(cat "$stub/checks.n")" "reads"
assert_context_contains "reran the failed jobs of CI run 5 once"

case_begin "ready: that rerun fails too: refused with the suffix (#4304)"
infra_case
seq 1 "$FAIL_2" 1
echo 0 > "$stub/clock"
run_ready WAIT_FOR_CHECKS=false FAKE_CLOCK="$stub/clock" POLL_INTERVAL=1
assert_exit 1
assert_stop_marker
assert_stderr_contains "required check failing on ${head:0:7}: Test (rerun once after an infrastructure error)"
assert_eq "1" "$(reruns)" "reruns"
assert_eq "" "$STDOUT" "stdout"

case_begin "ready: a run already rerun after an infrastructure error: refused with the suffix (#4304)"
infra_case
jq -c '.run_attempt = 2' "$stub/run.json" > "$stub/run.new" && mv "$stub/run.new" "$stub/run.json"
seq 0 "$FAIL_2" 1
run_ready
assert_exit 1
assert_stop_marker
assert_stderr_contains "required check failing: Test (rerun once after an infrastructure error)"
assert_eq "0" "$(reruns)" "reruns"

case_begin "ready: a real failure is refused as before, with no rerun (#4304)"
infra_case "error: could not compile x"
run_ready
assert_exit 1
assert_stop_marker
assert_stderr_contains "FLOW_STOP: not merged: required check failing: Test"
case "$STDERR" in *"rerun once"*) fail "a suffix without a rerun: $STDERR" ;; esac
assert_eq "0" "$(reruns)" "reruns"

case_begin "ready: a dry run reads no Actions job and reruns nothing (#4304)"
infra_case
run_ready DRY_RUN=true
assert_exit 1
assert_stderr_contains "required check failing: Test"
assert_eq "0" "$(reruns)" "reruns"
[ ! -f "$stub/actions.calls" ] || fail "calls: $(cat "$stub/actions.calls")"

case_begin "wait: pending, then pass: checks_green"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
seq 1 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 0
assert_marker checks_green
assert_eq "2" "$(cat "$stub/checks.n")" "polls"

case_begin "wait: pending, then fail: refused naming the check"
new_case
seq 0 '[{"name":"Clippy","bucket":"pending"},{"name":"Test","bucket":"pending"}]' 8
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' 1
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"

# event_stub — $stub/event, a RUNKON_EVENT that writes each call's arguments as a line to
# $stub/events (#4616).
event_stub() {
  printf '#!/bin/sh\nprintf "%%s\\n" "$*" >> "%s/events"\n' "$stub" > "$stub/event"
  chmod +x "$stub/event"
}

case_begin "wait: reports its quiet wait with its timeout first, and clears it at the end on a pass (#4616)"
new_case
event_stub
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
seq 1 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Clippy,Test" RUNKON_EVENT="$stub/event"
assert_exit 0
assert_marker checks_green
assert_eq "wait quiet CI checks --until 5s" "$(head -n 1 "$stub/events")" "first event"
assert_eq "wait clear" "$(tail -n 1 "$stub/events")" "last event"
assert_eq "2" "$(wc -l < "$stub/events" | tr -d ' ')" "events"

case_begin "wait: clears its quiet wait at the end on a fail too (#4616)"
new_case
event_stub
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' 1
run_wait REQUIRED_CHECKS="Clippy,Test" RUNKON_EVENT="$stub/event"
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_eq "wait quiet CI checks --until 5s" "$(head -n 1 "$stub/events")" "first event"
assert_eq "wait clear" "$(tail -n 1 "$stub/events")" "last event"

case_begin "wait: works as before without RUNKON_EVENT, and with one that fails (#4616)"
new_case
seq 0 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Clippy,Test" RUNKON_EVENT=
assert_exit 0
assert_marker checks_green
rm -f "$stub/checks.n"
run_wait REQUIRED_CHECKS="Clippy,Test" RUNKON_EVENT=false
assert_exit 0
assert_marker checks_green
rm -f "$stub/checks.n"
run_wait REQUIRED_CHECKS="Clippy,Test" RUNKON_EVENT="$stub/no-such-command"
assert_exit 0
assert_marker checks_green
case "$STDERR" in *no-such-command*) fail "the missing command was reported: $STDERR" ;; esac

# cancelled_then [STATUS CONCLUSION] — Test is listed as cancelled (check run 11, of the head), and
# the head has a newer run 12 of it with STATUS and CONCLUSION, or none without them (#4775).
TEST_11="https://github.com/o/r/actions/runs/5/job/11"
TEST_12="https://github.com/o/r/actions/runs/6/job/12"
cancelled_then() {
  seq 0 "[{\"name\":\"Clippy\",\"bucket\":\"pass\"},{\"name\":\"Test\",\"bucket\":\"cancel\",\"link\":\"$TEST_11\"}]" 1
  jq -n --arg l11 "$TEST_11" --arg l12 "$TEST_12" --arg s "${1:-}" --arg c "${2:-}" '{check_runs: (
    [{id: 11, name: "Test", status: "completed", conclusion: "cancelled", html_url: $l11}]
    + (if $s == "" then [] else [{id: 12, name: "Test", status: $s,
         conclusion: (if $c == "" then null else $c end), html_url: $l12}] end))}' \
    > "$stub/head_check_runs.json"
}

case_begin "wait: a check cancelled on the head's older run and passed on its newer one is passed (#4775)"
new_case
cancelled_then completed success
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 0
assert_marker checks_green
grep -q "/commits/$head/check-runs?check_name=Test&" "$stub/check_runs.calls" \
  || fail "the head's runs of Test weren't read: $(cat "$stub/check_runs.calls" 2>/dev/null)"

case_begin "wait: a check cancelled on the head's older run and pending on its newer one is pending (#4775)"
new_case
cancelled_then queued ""
run_wait REQUIRED_CHECKS="Clippy,Test" WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "required checks still running on ${head:0:7} after"
assert_stderr_contains "Test"
case "$STDERR" in *"failing"*) fail "a pending newer run read as failing: $STDERR" ;; esac

case_begin "wait: a check whose newest run on the head was cancelled is failed, as today (#4775)"
new_case
cancelled_then
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"

case_begin "wait: a cancelled check whose commit can't be read stays failed, with a note (#4775)"
new_case
cancelled_then completed success
touch "$stub/check_run_fail"
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_stderr_contains "Note: a cancelled check counts as failed"

case_begin "wait: a required name not yet reported keeps waiting, then passes"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"}]'
seq 1 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 0
assert_marker checks_green
assert_eq "2" "$(cat "$stub/checks.n")" "polls"

case_begin "wait: still pending at the timeout: refused"
new_case
seq 0 '[{"name":"Test","bucket":"pending"}]' 8
run_wait REQUIRED_CHECKS="Test" WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "required checks still running on ${head:0:7} after"
assert_stop_marker
assert_stderr_contains "Test"

case_begin "wait: a required name that never appears times out"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"}]'
run_wait REQUIRED_CHECKS="Clippy,Test" WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "still running"
assert_stderr_contains "Test"

case_begin "wait: PR head lagging the local head never matches: refused at the timeout"
new_case
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_wait WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "is not the local head ${head:0:7}"

case_begin "wait: no checks and none named: green after the grace"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no required checks reported on the 'x' branch" > "$stub/checks.err"
run_wait EMPTY_GRACE=0
assert_exit 0
assert_marker checks_green

case_begin "wait: no checks at all (a repo with no CI) and none named: green after the grace (#3782)"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no checks reported on the 'x' branch" > "$stub/checks.err"
run_wait EMPTY_GRACE=0
assert_exit 0
assert_marker checks_green
assert_stderr_contains "Warning: no checks reported for PR #7; continuing."

case_begin "wait: \"no checks reported\" at first, then failing: refused (#3782)"
new_case
no_checks_seq 0 "$NO_CI"
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' 1
run_wait EMPTY_GRACE=5
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_stop_marker

case_begin "wait: \"no checks reported\" while a check is named: still waits for it (#3782)"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no checks reported on the 'x' branch" > "$stub/checks.err"
run_wait REQUIRED_CHECKS="Test" EMPTY_GRACE=0 WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "required checks still running on ${head:0:7} after"
assert_stop_marker

case_begin "wait: the base says PRs run no CI and no checks: green at once, warning kept (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
no_checks "$NO_CI"
run_wait EMPTY_GRACE=300
assert_exit 0
assert_marker checks_green
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"
assert_no_sleep
assert_stderr_contains "Warning: no checks reported for PR #7; continuing."

case_begin "wait: the base says PRs run no CI, but a check fails: refused (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
seq 0 '[{"name":"Test","bucket":"fail"}]' 1
run_wait
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_stop_marker

case_begin "wait: the base says PRs run no CI, but a check is pending: waits for it (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
seq 0 '[{"name":"Test","bucket":"pending"}]' 8
seq 1 "$ALL_PASS"
run_wait
assert_exit 0
assert_marker checks_green
assert_eq "2" "$(cat "$stub/checks.n")" "polls"
assert_slept

case_begin "wait: the base says PRs run no CI, but a named check isn't reported: waits for it (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
no_checks_seq 0 "$NO_CI"
seq 1 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Test"
assert_exit 0
assert_marker checks_green
assert_eq "2" "$(cat "$stub/checks.n")" "polls"
assert_slept

case_begin "wait: the no-CI setting only on the PR branch: waits out the grace (#3812)"
new_case
pr_pipeline_toml "$NO_CI_TOML"
no_checks "$NO_CI"
run_wait
assert_exit 0
assert_marker checks_green
assert_slept
assert_eq "1" "$(wc -l < "$stub/slept" | tr -d ' ')" "sleeps"

case_begin "wait: the base can't be fetched: one note, waits out the grace (#3812)"
new_case
base_pipeline_toml "$NO_CI_TOML"
no_checks "$NO_CI"
git remote set-url origin "$stub/no-such-repo"
run_wait EMPTY_GRACE=2
assert_exit 0
assert_marker checks_green
assert_slept
assert_eq "2" "$(wc -l < "$stub/slept" | tr -d ' ')" "sleeps"
assert_eq "1" "$(printf '%s\n' "$STDERR" | grep -c "could not fetch origin/release/0.22.2")" "fetch notes"

case_begin "wait: a non-numeric WAIT_TIMEOUT is refused, not an endless poll"
new_case
run_wait WAIT_TIMEOUT=soon
assert_exit 1
assert_stderr_contains "WAIT_TIMEOUT must be a number of seconds, got 'soon'"
assert_no_stop_marker

case_begin "wait: a non-numeric POLL_INTERVAL or EMPTY_GRACE is refused"
new_case
run_wait POLL_INTERVAL=1.5
assert_exit 1
assert_stderr_contains "POLL_INTERVAL must be a number of seconds, got '1.5'"
run_wait EMPTY_GRACE=-1
assert_exit 1
assert_stderr_contains "EMPTY_GRACE must be a number of seconds, got '-1'"

case_begin "wait: an empty WAIT_TIMEOUT takes the default"
new_case
seq 0 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Clippy,Test" WAIT_TIMEOUT=
assert_exit 0
assert_marker checks_green

case_begin "wait: unreadable gh output is refused"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "HTTP 401: bad credentials" > "$stub/checks.err"
run_wait
assert_exit 1
assert_stderr_contains "could not read required checks"
case "$STDERR" in *"gh-retry: gave up on a transient error"*) fail "marker on a non-transient error: $STDERR" ;; esac

case_begin "wait: a GitHub 503 that outlasts the retries puts gh_retry's gave-up line on stderr (#4265)"
new_case
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo 'HTTP 503: No server is currently available to service your request' > "$stub/checks.err"
run_wait
assert_exit 1
assert_stderr_contains "could not read required checks"
assert_stderr_contains "gh-retry: gave up on a transient error after 2 tries (0s): HTTP 503: No server is currently available"

case_begin "wait: dry run exits 0 without calling gh"
new_case
run_wait DRY_RUN=true
assert_exit 0
assert_marker checks_green

# --- wait-for-pr-checks.sh: checks that aren't required (#4105) ---

# The required checks (new_case's checks.json) pass in all of these unless a case says otherwise.
REQ='{"name":"Clippy","bucket":"pass","link":"https://ci/clippy"},{"name":"Test","bucket":"pass","link":"https://ci/test"},{"name":"Docs","bucket":"skipping","link":"https://ci/docs"}'
# other NAME BUCKET — one entry for a check that isn't required.
other() { printf '{"name":"%s","bucket":"%s","link":"https://ci/%s"}' "$1" "$2" "$1"; }
# all_checks JSON [RC] — every `gh pr checks` without --required answers this.
all_checks() { echo "$1" > "$stub/all_checks.json"; echo "${2:-0}" > "$stub/all_checks.rc"; }
# all_seq N JSON — all_checks.seq/N
all_seq() { mkdir -p "$stub/all_checks.seq"; echo "$2" > "$stub/all_checks.seq/$1"; }
all_reads() { if [ -f "$stub/all_checks.calls" ]; then wc -l < "$stub/all_checks.calls" | tr -d ' '; else echo 0; fi; }
run_wait_all() { run_wait WAIT_ALL_CHECKS=true WAIT_TIMEOUT=60 "$@"; }

case_begin "wait: a failing check that isn't required: passes and names it, no wait (#4105)"
new_case
all_checks "[$REQ,$(other Schema fail),$(other Preview cancel)]" 1
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 0
assert_marker checks_green
assert_context_contains "required checks green on ${head:0:7}; failing, not required: Schema (https://ci/Schema), Preview (https://ci/Preview)"
assert_jq 'has("check_results") | not'
assert_eq "1" "$(all_reads)" "reads of all checks"
assert_no_sleep

case_begin "wait: a pending check that isn't required: passes at once (#4105)"
new_case
all_checks "[$REQ,$(other Preview pending)]" 8
run_wait
assert_exit 0
assert_jq ".context == \"required checks green on ${head:0:7}\""
assert_eq "1" "$(all_reads)" "reads of all checks"
assert_no_sleep

case_begin "wait: the full list can't be read: a note, and passes (#4105)"
new_case
all_checks "" 1
echo "HTTP 401: bad credentials" > "$stub/all_checks.err"
run_wait
assert_exit 0
assert_marker checks_green
assert_jq ".context == \"required checks green on ${head:0:7}\""
assert_stderr_contains "Note: could not read all checks for PR #7"
assert_no_stop_marker

case_begin "wait: no required checks but another one fails: passes after the grace and names it (#4105)"
new_case
no_checks "no required checks reported on the 'x' branch"
all_checks "[$(other Schema fail)]" 1
run_wait EMPTY_GRACE=0
assert_exit 0
assert_marker checks_green
assert_context_contains "no required checks reported for ${head:0:7}; failing, not required: Schema (https://ci/Schema)"
assert_stderr_contains "Warning: no required checks reported for PR #7; continuing."

case_begin "wait all: every check passes: the counts, after two equal reads (#4105)"
new_case
all_checks "[$REQ,$(other Schema pass)]"
run_wait_all
assert_exit 0
assert_marker checks_green
assert_jq '.check_results == {total: 4, passed: 3, skipped: 1, failed: [], unfinished: []}'
assert_eq "2" "$(all_reads)" "reads of all checks"

case_begin "wait all: a failing check that isn't required: passes and reports it (#4105)"
new_case
all_checks "[$REQ,$(other Schema fail)]" 1
run_wait_all
assert_exit 0
assert_marker checks_green
assert_jq '.check_results.failed == [{name: "Schema", link: "https://ci/Schema", bucket: "fail"}] and .check_results.unfinished == []'
assert_jq '.check_results.total == 4 and .check_results.passed == 2'
assert_context_contains "failing, not required: Schema (https://ci/Schema)"

case_begin "wait all: a pending check that isn't required is waited for (#4105)"
new_case
all_seq 0 "[$REQ,$(other Preview pending)]"
all_seq 1 "[$REQ,$(other Preview pass)]"
run_wait_all
assert_exit 0
assert_jq '.check_results == {total: 4, passed: 3, skipped: 1, failed: [], unfinished: []}'
assert_eq "3" "$(all_reads)" "reads of all checks"
assert_slept

case_begin "wait all: still pending at the time limit: passes and reports it as unfinished (#4105)"
new_case
all_checks "[$REQ,$(other Preview pending),$(other Schema fail)]" 8
run_wait_all WAIT_TIMEOUT=2
assert_exit 0
assert_marker checks_green
assert_jq '.check_results.unfinished == [{name: "Preview", link: "https://ci/Preview"}]'
assert_jq '[.check_results.failed[].name] == ["Schema"]'
assert_context_contains "not finished, not required: Preview (https://ci/Preview)"
[ "$(all_reads)" -gt 1 ] || fail "expected more than one poll, got $(all_reads)"
assert_no_stop_marker

case_begin "wait all: a check that registers after the others finished is included (#4105)"
new_case
all_seq 0 "[$REQ,$(other Build pending)]"
all_seq 1 "[$REQ,$(other Build pass)]"
all_seq 2 "[$REQ,$(other Build pass),$(other Deploy pending)]"
all_seq 3 "[$REQ,$(other Build pass),$(other Deploy fail)]"
run_wait_all
assert_exit 0
assert_jq '.check_results.total == 5 and [.check_results.failed[].name] == ["Deploy"]'
assert_eq "5" "$(all_reads)" "reads of all checks"

case_begin "wait all: a failing required check is refused (#4105)"
new_case
echo '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
run_wait_all
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_stop_marker
assert_eq "0" "$(all_reads)" "reads of all checks"

case_begin "wait all: a required check that fails by the time all are read is refused (#4105)"
new_case
all_checks '[{"name":"Clippy","bucket":"pass","link":""},{"name":"Test","bucket":"fail","link":""}]' 1
run_wait_all
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_stop_marker

case_begin "wait all: a required check still running at the time limit is refused (#4105)"
new_case
all_checks '[{"name":"Clippy","bucket":"pass","link":""},{"name":"Test","bucket":"pending","link":""}]' 8
run_wait_all WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "required checks still running on ${head:0:7} after"
assert_stop_marker
echo '[{"name":"Test","bucket":"pending"}]' > "$stub/checks.json"
echo 8 > "$stub/checks.rc"
run_wait_all WAIT_TIMEOUT=0
assert_exit 1
assert_stderr_contains "required checks still running on ${head:0:7} after"
assert_stop_marker

case_begin "wait all: the base says PRs run no CI and no checks: one read, no wait (#4105)"
new_case
base_pipeline_toml "$NO_CI_TOML"
no_checks "$NO_CI"
run_wait_all EMPTY_GRACE=300
assert_exit 0
assert_jq '.check_results == {total: 0, passed: 0, skipped: 0, failed: [], unfinished: []}'
assert_eq "1" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "reads of the required checks"
assert_eq "0" "$(all_reads)" "reads of all checks"
assert_no_sleep

case_begin "wait all: the base says PRs run no CI: a pending check that isn't required isn't waited for (#4105)"
new_case
base_pipeline_toml "$NO_CI_TOML"
no_checks "no required checks reported on the 'x' branch"
all_checks "[$(other Preview pending)]" 8
run_wait_all EMPTY_GRACE=300
assert_exit 0
assert_jq '[.check_results.unfinished[].name] == ["Preview"]'
assert_no_sleep
# The same with required checks that passed.
rm -f "$stub/checks.rc" "$stub/checks.err"
echo "$ALL_PASS" > "$stub/checks.json"
run_wait_all
assert_exit 0
assert_jq '[.check_results.unfinished[].name] == ["Preview"]'
assert_stderr_contains "pr_checks = false; not waiting for checks that aren't required"
assert_no_sleep

case_begin "wait all: no checks at all: passes after the grace (#4105)"
new_case
no_checks "$NO_CI"
run_wait_all EMPTY_GRACE=1
assert_exit 0
assert_jq '.check_results.total == 0'
assert_slept
assert_eq "1" "$(wc -l < "$stub/slept" | tr -d ' ')" "sleeps"
assert_stderr_contains "Warning: no checks reported for PR #7; continuing."

case_begin "wait all: the full list can't be read: fails, not a refusal (#4105)"
new_case
all_checks "" 1
echo "HTTP 401: bad credentials" > "$stub/all_checks.err"
run_wait_all
assert_exit 1
assert_stderr_contains "could not read all checks for PR #7"
assert_no_stop_marker

case_begin "wait all: an invalid WAIT_ALL_CHECKS fails; an empty one is false; a dry run has no check_results (#4105)"
new_case
run_wait WAIT_ALL_CHECKS=yes
assert_exit 1
assert_stderr_contains "WAIT_ALL_CHECKS must be true or false, got 'yes'"
assert_no_stop_marker
run_wait WAIT_ALL_CHECKS=
assert_exit 0
assert_jq 'has("check_results") | not'
run_wait_all DRY_RUN=true
assert_exit 0
assert_jq 'has("check_results") | not'

# --- wait-for-pr-checks.sh: its progress lines (#4329) ---

# progress — the JSON of each progress line on stderr, one per line; progress_n N — the Nth.
progress() { sed -n 's/^<<<PROGRESS>>> //p' <<< "$STDERR"; }
progress_n() { progress | sed -n "$1p"; }
progress_count() { progress | wc -l | tr -d ' '; }

case_begin "wait progress: some checks finished: the counts and the running names, one line per poll (#4329)"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"},{"name":"Docs","bucket":"skipping"},{"name":"Build","bucket":"pending"}]' 8
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"},{"name":"Docs","bucket":"skipping"},{"name":"Build","bucket":"pass"}]' 8
seq 2 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"},{"name":"Docs","bucket":"skipping"},{"name":"Build","bucket":"pass"}]'
run_wait REQUIRED_CHECKS="Clippy, Test"
assert_exit 0
assert_marker checks_green
assert_eq '{"doing":"PR checks: Test, Build","done":2,"total":4}' "$(progress_n 1)" "poll 1"
assert_eq '{"doing":"PR checks: Test","done":3,"total":4}' "$(progress_n 2)" "poll 2"
assert_eq '{"doing":"PR checks: all finished","done":4,"total":4}' "$(progress_n 3)" "poll 3"
assert_eq "$(cat "$stub/checks.n")" "$(progress_count)" "lines, one per poll"
assert_stdout_not_contains "PROGRESS"

case_begin "wait progress: more than three running: the first three and how many more (#4329)"
new_case
seq 0 '[{"name":"A","bucket":"pending"},{"name":"B","bucket":"pending"},{"name":"C","bucket":"pending"},{"name":"D","bucket":"pending"},{"name":"E","bucket":"pending"},{"name":"F","bucket":"pass"}]' 8
seq 1 '[{"name":"A","bucket":"pending"},{"name":"B","bucket":"pending"},{"name":"C","bucket":"pending"},{"name":"D","bucket":"pass"},{"name":"E","bucket":"pass"},{"name":"F","bucket":"pass"}]' 8
run_wait WAIT_TIMEOUT=1
assert_exit 1
assert_eq '{"doing":"PR checks: A, B, C and 2 more","done":1,"total":6}' "$(progress_n 1)" "five running"
assert_eq '{"doing":"PR checks: A, B, C","done":3,"total":6}' "$(progress_n 2)" "three running"
assert_eq "2" "$(progress_count)" "lines, one per poll"
assert_stop_marker

case_begin "wait progress: a name of 41 characters is cut, one of 40 isn't (#4329)"
new_case
n39=$(printf 'x%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39)
seq 0 "$(jq -nc --arg a "${n39}yz" --arg b "${n39}y" '[{name: $a, bucket: "pending"}, {name: $b, bucket: "pending"}]')" 8
run_wait WAIT_TIMEOUT=0
assert_exit 1
assert_eq "PR checks: ${n39}…, ${n39}y" "$(progress_n 1 | jq -r .doing)" "names"

case_begin "wait progress: none registered yet: waiting, without counts; named ones are unfinished (#4329)"
new_case
no_checks_seq 0 "$NO_CI"
seq 1 "$ALL_PASS"
run_wait EMPTY_GRACE=5
assert_exit 0
assert_eq '{"doing":"PR checks: waiting for them to register"}' "$(progress_n 1)" "none named"
assert_eq '{"doing":"PR checks: all finished","done":2,"total":2}' "$(progress_n 2)" "registered"
rm -f "$stub/checks.n"
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 0
assert_eq '{"doing":"PR checks: Clippy, Test","done":0,"total":2}' "$(progress_n 1)" "named"
assert_eq "2" "$(progress_count)" "lines, one per poll"

case_begin "wait progress: a context the rules require that hasn't registered is unfinished (#4329)"
new_case
printf 'Clippy\nTest\n' > "$stub/rules.contexts"
seq 0 '[{"name":"Clippy","bucket":"pass"}]'
seq 1 "$ALL_PASS"
run_wait
assert_exit 0
assert_eq '{"doing":"PR checks: Test","done":1,"total":2}' "$(progress_n 1)" "poll 1"

case_begin "wait progress: the PR head lags the local one: waiting, and FLOW_STOP stays last (#4329)"
new_case
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_wait REQUIRED_CHECKS="Clippy,Test" WAIT_TIMEOUT=2
assert_exit 1
assert_stop_marker
assert_eq "3" "$(progress_count)" "lines, one per poll"
assert_eq '{"doing":"PR checks: waiting for them to register"}' "$(progress_n 3)" "last poll"

case_begin "wait progress: a failing required check: one line, and FLOW_STOP stays last (#4329)"
new_case
seq 0 '[{"name":"Clippy","bucket":"pending"},{"name":"Test","bucket":"fail"}]' 1
run_wait
assert_exit 1
assert_stop_marker
assert_eq '{"doing":"PR checks: Clippy","done":1,"total":2}' "$(progress)" "lines"

case_begin "wait progress: WAIT_ALL_CHECKS: the total covers all checks once the required ones settled (#4329)"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
seq 1 "$ALL_PASS"
all_seq 0 "[$REQ,$(other Preview pending),$(other Schema fail)]"
all_seq 1 "[$REQ,$(other Preview pass),$(other Schema fail)]"
run_wait_all
assert_exit 0
assert_eq '{"doing":"PR checks: Test","done":1,"total":2}' "$(progress_n 1)" "the required ones"
assert_eq '{"doing":"PR checks: Preview","done":4,"total":5}' "$(progress_n 2)" "all: a failed one is finished"
assert_eq '{"doing":"PR checks: all finished","done":5,"total":5}' "$(progress_n 3)" "all finished"
# checks.n stops counting once the numbered answers run out, so count the polls instead: the first
# one read only the required checks, each later one read all of them as well.
assert_eq "$(( $(all_reads) + 1 ))" "$(progress_count)" "lines, one per poll"

case_begin "wait progress: WAIT_ALL_CHECKS: a required check failing in the full read prints one line (#4329)"
new_case
all_checks '[{"name":"Clippy","bucket":"pass","link":""},{"name":"Test","bucket":"fail","link":""}]' 1
run_wait_all
assert_exit 1
assert_stop_marker
assert_eq "1" "$(progress_count)" "lines"

# --- verify-and-merge in two parts: prepare-merge and merge-prepared (#4216) ---

case_begin "wait: ON_FAIL=report: a failing check or the timeout is reported, not refused (#4216)"
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' 1
run_wait REQUIRED_CHECKS="Clippy,Test" ON_FAIL=report
assert_exit 0
assert_marker checks_failed
assert_jq '.failed_checks == "Test"'
rm -f "$stub/checks.n"
run_wait REQUIRED_CHECKS="Clippy,Test"
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"
assert_stop_marker
new_case
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
run_wait REQUIRED_CHECKS="Clippy,Test" ON_FAIL=report WAIT_TIMEOUT=0
assert_exit 0
assert_marker checks_failed
assert_jq '.failed_checks == "Test"'
run_wait ON_FAIL=sometimes
assert_exit 1
assert_stderr_contains "ON_FAIL must be refuse or report"
assert_no_stop_marker

# --- the base branch's required contexts from its rules (#4269) ---

CLIPPY_FORMAT='[{"name":"Clippy","bucket":"pass"},{"name":"Format","bucket":"pass"}]'

case_begin "wait: a required context that hasn't registered (Test) is pending, then green once it passes (#4269)"
new_case
printf 'Clippy\nTest\nFormat\n' > "$stub/rules.contexts"
seq 0 "$CLIPPY_FORMAT"
seq 1 "$CLIPPY_FORMAT"
seq 2 '[{"name":"Clippy","bucket":"pass"},{"name":"Format","bucket":"pass"},{"name":"Test","bucket":"pass"}]'
run_wait
assert_exit 0
assert_marker checks_green
assert_eq "3" "$(cat "$stub/checks.n")" "polls"
assert_eq "repos/{owner}/{repo}/rules/branches/release/0.22.2" "$(cat "$stub/rules.calls")" "rules reads (once)"
case "$STDERR" in *"Warning: could not read the required checks"*) fail "warned with readable rules: $STDERR" ;; esac

case_begin "wait: a required context that never registers times out as still running, never green (#4269)"
new_case
printf 'Clippy\nTest\nFormat\n' > "$stub/rules.contexts"
seq 0 "$CLIPPY_FORMAT"
run_wait ON_FAIL=report WAIT_TIMEOUT=2
assert_exit 0
assert_marker checks_failed
assert_no_marker checks_green
assert_jq '.failed_checks == "Test"'
assert_context_contains "still running"
assert_context_contains "not registered yet: Test"
rm -f "$stub/checks.n"
run_wait WAIT_TIMEOUT=2
assert_exit 1
assert_stop_marker
assert_stderr_contains "required checks still running on ${head:0:7}"
assert_stderr_contains "Test"
assert_stdout_not_contains "checks_green"

case_begin "wait: rules that can't be read fall back to gh's required checks, with one warning (#4269)"
new_case
printf 'Clippy\nTest\nFormat\n' > "$stub/rules.contexts"
touch "$stub/rules_fail"
seq 0 '[{"name":"Clippy","bucket":"pending"},{"name":"Format","bucket":"pass"}]' 8
seq 1 "$CLIPPY_FORMAT"
run_wait
assert_exit 0
assert_marker checks_green
assert_eq "2" "$(cat "$stub/checks.n")" "polls"
assert_eq "1" "$(grep -c "Warning: could not read the required checks in release/0.22.2's branch rules" <<< "$STDERR")" "warnings"
assert_eq "1" "$(wc -l < "$stub/rules.calls" | tr -d ' ')" "rules reads"

case_begin "wait: classic protection's required checks count; one it can't read is a note (#4269)"
new_case
echo '{"contexts":["Test"],"checks":[{"context":"Format","app_id":1}]}' > "$stub/protection.json"
seq 0 '[{"name":"Clippy","bucket":"pass"}]'
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"}]'
seq 2 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"},{"name":"Format","bucket":"pass"}]'
run_wait
assert_exit 0
assert_marker checks_green
assert_eq "3" "$(cat "$stub/checks.n")" "polls"
new_case
printf 'Clippy\nTest\n' > "$stub/rules.contexts"
touch "$stub/protection_fail"
seq 0 '[{"name":"Clippy","bucket":"pass"}]'
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pass"}]'
run_wait
assert_exit 0
assert_marker checks_green
assert_eq "2" "$(cat "$stub/checks.n")" "polls"
assert_stderr_contains "could not read release/0.22.2's classic branch protection"
case "$STDERR" in *"Warning: could not read the required checks"*) fail "a protection 403 fell back: $STDERR" ;; esac

# --- wait-for-pr-checks.sh: a PR that starts to conflict with its base (#4628) ---

# mergeable_seq VALUE... — what each `gh pr view` says the PR's mergeable is, the last repeating.
mergeable_seq() {
  local i=0 v
  mkdir -p "$stub/mergeable.seq"
  for v in "$@"; do echo "$v" > "$stub/mergeable.seq/$i"; i=$((i + 1)); done
}

case_begin "wait: head matches, CONFLICTING, a required check not registered: ends after two such reads, naming the conflict and the base branch (#4628)"
new_case
set_pr '.mergeable = "CONFLICTING"'
seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 1 '[{"name":"Clippy","bucket":"pending"}]' 8
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
assert_exit 0
assert_marker base_conflict
assert_no_marker checks_green
assert_no_marker checks_failed
assert_jq ".context == \"$CONFLICT_REASON\""
# Two reads, not one: GitHub's value can lag a push.
assert_eq "2" "$(cat "$stub/checks.n")" "polls"
# The default refuses at once, with the same reason, also with ON_FAIL=report: checks_failed would
# start a CI fix for checks that never ran.
for on_fail in refuse report; do
  rm -f "$stub/checks.n"
  run_wait REQUIRED_CHECKS="Clippy,Test" ON_FAIL="$on_fail"
  assert_exit 1
  assert_stop_marker
  assert_last_stderr "FLOW_STOP: not merged: $CONFLICT_REASON"
  assert_eq "" "$STDOUT" "a refusal emits no markers"
  assert_eq "2" "$(cat "$stub/checks.n")" "polls"
done
# A context the base branch's rules require that hasn't registered counts too (#4269).
new_case
set_pr '.mergeable = "CONFLICTING"'
printf 'Clippy\nTest\n' > "$stub/rules.contexts"
seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 1 '[{"name":"Clippy","bucket":"pending"}]' 8
run_wait ON_CONFLICT=report
assert_exit 0
assert_marker base_conflict
assert_jq ".context == \"$CONFLICT_REASON\""
assert_eq "2" "$(cat "$stub/checks.n")" "polls"

case_begin "wait: one CONFLICTING read followed by MERGEABLE: the wait goes on (#4628)"
new_case
mergeable_seq CONFLICTING MERGEABLE
seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 1 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 2 "$ALL_PASS"
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
assert_exit 0
assert_marker checks_green
assert_no_marker base_conflict
assert_eq "3" "$(cat "$stub/checks.n")" "polls"
# Still pending: it waits to the timeout as before, never base_conflict.
new_case
mergeable_seq CONFLICTING MERGEABLE
seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
assert_exit 1
assert_stop_marker
assert_stderr_contains "required checks still running on ${head:0:7} after"
case "$STDERR" in *"conflicts with its base"*) fail "named a conflict after one read: $STDERR" ;; esac
# The reads must be in a row: CONFLICTING, MERGEABLE, CONFLICTING doesn't end at the third.
new_case
mergeable_seq CONFLICTING MERGEABLE CONFLICTING
seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 1 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 2 '[{"name":"Clippy","bucket":"pending"}]' 8
seq 3 '[{"name":"Clippy","bucket":"pending"}]' 8
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
assert_exit 0
assert_marker base_conflict
assert_eq "4" "$(cat "$stub/checks.n")" "polls"

case_begin "wait: CONFLICTING with every required check registered: the wait goes on until they finish (#4628)"
for on_conflict in report refuse; do
  new_case
  set_pr '.mergeable = "CONFLICTING"'
  seq 0 '[{"name":"Clippy","bucket":"pending"},{"name":"Test","bucket":"pending"}]' 8
  seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
  seq 2 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
  seq 3 "$ALL_PASS"
  run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT="$on_conflict"
  assert_exit 0
  assert_marker checks_green
  assert_no_marker base_conflict
  assert_eq "4" "$(cat "$stub/checks.n")" "polls"
done
# A failing check is a failing check, conflict or not.
new_case
set_pr '.mergeable = "CONFLICTING"'
seq 0 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' 1
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
assert_exit 1
assert_stderr_contains "required check failing on ${head:0:7}: Test"

case_begin "wait: UNKNOWN: the wait goes on as today (#4628)"
for m in UNKNOWN -; do
  new_case
  mergeable_seq "$m"
  seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
  run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "required checks still running on ${head:0:7} after"
  assert_stderr_contains "Test"
  case "$STDERR" in *"conflicts with its base"*) fail "mergeable $m named a conflict: $STDERR" ;; esac
  # And it ends green once the checks pass.
  new_case
  mergeable_seq "$m"
  seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
  seq 1 '[{"name":"Clippy","bucket":"pending"}]' 8
  seq 2 "$ALL_PASS"
  run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report
  assert_exit 0
  assert_marker checks_green
  assert_eq "3" "$(cat "$stub/checks.n")" "polls"
done

case_begin "wait: CONFLICTING while the PR head isn't the local head doesn't count (#4628)"
new_case
set_pr '.mergeable = "CONFLICTING" | .headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report WAIT_TIMEOUT=3
assert_exit 1
assert_stop_marker
assert_stderr_contains "is not the local head ${head:0:7}"
assert_stdout_not_contains "base_conflict"

case_begin "wait: CONFLICTING with no check reported and none named waits out the grace as before (#4628)"
new_case
set_pr '.mergeable = "CONFLICTING"'
: > "$stub/checks.json"
echo 1 > "$stub/checks.rc"
echo "no checks reported on the 'x' branch" > "$stub/checks.err"
run_wait EMPTY_GRACE=3 ON_CONFLICT=report
assert_exit 0
assert_marker checks_green
assert_eq "4" "$(wc -l < "$stub/checks.calls" | tr -d ' ')" "checks reads"

case_begin "wait: an invalid ON_CONFLICT fails; an empty one is refuse; a dry run doesn't read the PR (#4628)"
new_case
run_wait ON_CONFLICT=sometimes
assert_exit 1
assert_stderr_contains "ON_CONFLICT must be refuse or report, got 'sometimes'"
assert_no_stop_marker
set_pr '.mergeable = "CONFLICTING"'
seq 0 '[{"name":"Clippy","bucket":"pending"}]' 8
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=
assert_exit 1
assert_last_stderr "FLOW_STOP: not merged: $CONFLICT_REASON"
rm -f "$stub/checks.calls"
run_wait REQUIRED_CHECKS="Clippy,Test" ON_CONFLICT=report DRY_RUN=true
assert_exit 0
assert_marker checks_green
assert_no_marker base_conflict
[ ! -f "$stub/checks.calls" ] || fail "a dry run read the checks"

finish

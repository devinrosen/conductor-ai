#!/usr/bin/env bash
# approval-outcome.sh (#4367): whether the approved commit passes in CI and here, what the fix
# agent is told, and when the run must fail instead of ending approved. The real
# acceptance-checks.sh and ci-check-result.sh produce some of its input, over stub gh and cargo.
# The workflow around it runs in Rust (workflow::tests::ci_at_approval).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.44.0 or later"

CONFIG='after_review = "quick"
crates = ["core"]

[[test_when]]
paths = ["core/**"]
run = "tw-suite"'
CI_YML='name: CI
jobs:
  test:
    steps:
      - run: cargo nextest run
      - name: "ran: cargo nextest -p core"
        run: echo ran
      - uses: actions/upload-artifact
        with:
          name: passed-tests'

# The stubs, driven by files in $STUB: actions.json, jobs.json,
# arts.json and dl/ (CI's report), ci-fail (the report can't be read), list.json (cargo nextest
# list), fail-run and fail-suite; calls logs cargo and the suite.
new_repo() {
  STUB=$(scratch_dir)
  export STUB
  mkdir -p "$STUB/bin" "$STUB/dl"
  cat > "$STUB/bin/cargo" <<'S'
#!/usr/bin/env bash
[ "$1" != metadata ] || exit 1
echo "$*" >> "$STUB/calls"
case "$1 $2" in
  "nextest list") cat "$STUB/list.json" ;;
  "nextest run")
    if [ -f "$STUB/fail-run" ]; then
      echo "        FAIL [   0.101s] core m::three"
      echo "     Summary [   0.1s] 1 test run: 0 passed, 1 failed, 0 skipped"
      exit 100
    fi
    echo "     Summary [   0.1s] 1 test run: 1 passed, 0 skipped" ;;
esac
S
  cat > "$STUB/bin/tw-suite" <<'S'
#!/usr/bin/env bash
echo tw-suite >> "$STUB/calls"
[ ! -f "$STUB/fail-suite" ] || { echo "suite broken"; exit 1; }
S
  cat > "$STUB/bin/gh" <<'S'
#!/usr/bin/env bash
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "pr view") jq -n --arg h "$(git rev-parse HEAD)" '{body: "", headRefOid: $h, baseRefName: "main", isCrossRepository: false}'; exit 0 ;;
  "api repos/o/r/actions/runs?head_sha="*)
    [ ! -f "$STUB/ci-fail" ] || { echo "HTTP 502" >&2; exit 1; }
    cat "$STUB/actions.json"; exit 0 ;;
  "api repos/o/r/actions/runs/"*/artifacts*) cat "$STUB/arts.json"; exit 0 ;;
  "api --paginate") cat "$STUB/jobs.json"; exit 0 ;;
  "run download") cp "$STUB/dl/"* "$9/"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
S
  chmod +x "$STUB/bin/"*
  : > "$STUB/calls"
  jq -nc '{"rust-suites": {core: {testcases: {"m::one": {ignored: false, "filter-match": {status: "matches"}}, "m::two": {ignored: false, "filter-match": {status: "matches"}}}}}}' > "$STUB/list.json"
  repo=$(scratch_repo)
  commit_file "$repo" core/src/lib.rs "// core" init
  commit_file "$repo" .conductor/verify.toml "$CONFIG" config
  commit_file "$repo" .github/workflows/ci.yml "$CI_YML" ci
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" core/src/lib.rs "// the PR" "the PR"
  cd "$repo" || die "cd failed"
  HEAD_SHA=$(git rev-parse HEAD)
  git update-ref refs/remotes/origin/feature HEAD
}

# ci CONCLUSION RAN PASSED FAILED — a finished CI run: the nextest step's conclusion, the ran:
# step's, and the lists of its passed-tests artifact.
ci() {
  echo '{"workflow_runs": [{"id": 101, "workflow_id": 1, "name": "CI", "status": "completed", "html_url": "https://ci/run", "run_started_at": "2026-01-01T10:00:00Z"}]}' > "$STUB/actions.json"
  jq -nc --arg c "$1" --arg r "$2" '{jobs: [{name: "Test", status: "completed", html_url: "https://ci/job", steps: [{name: "nextest", conclusion: $c}, {name: "ran: cargo nextest -p core", conclusion: $r}]}]}' > "$STUB/jobs.json"
  echo '{"artifacts":[{"id":1,"name":"passed-tests","expired":false,"created_at":"2026-01-01T10:05:00Z"}]}' > "$STUB/arts.json"
  printf '%s' "$3" > "$STUB/dl/passed-tests.txt"
  printf '%s' "$4" > "$STUB/dl/failed-tests.txt"
}

# entry STEP MARKERS_JSON [CONTEXT] [OUTPUT_JSON] — one prior_contexts entry.
entry() {
  local o="${4:-}"
  [ -n "$o" ] || o='{}'
  jq -nc --arg s "$1" --argjson m "$2" --arg c "${3:-}" --arg o "$o" '{step: $s, markers: $m, context: $c, structured_output: $o}'
}
# as_entry STEP — the last script's FLOW_OUTPUT as STEP's entry.
as_entry() { flow_output | jq -c --arg s "$1" '{step: $s, markers: (.markers // []), context: (.context // ""), structured_output: tojson}'; }
outcome() { # ROUNDS ENTRY...
  local rounds="$1"
  shift
  run_script approval-outcome.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 HEAD_SHA="$HEAD_SHA" \
    CI_FIX_ROUNDS="$rounds" PRIOR_CONTEXTS="$(printf '%s\n' "$@" | jq -sc .)"
}
approval_checks() { # [ENV=VAL...]
  run_script acceptance-checks.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PART=checks HEAD_SHA="$HEAD_SHA" \
    PR_NUMBER=7 BASE_BRANCH=main DRY_RUN=false ACCEPTANCE_CI_WAIT=0 ACCEPTANCE_CI_POLL=1 "$@"
}
# split_checks [ENV=VAL...] — the checks as ci-at-approval.wf runs them since #4617: the wait step
# wait-for-approval-results (SPLIT=wait), then, on checks_left, approval-checks (SPLIT=run) with
# the wait's ci_evidence. SPLIT_ENTRIES: their prior_contexts entries, one per line; HANDED_OVER:
# 1 when approval-checks ran.
split_checks() {
  approval_checks SPLIT=wait "$@"
  [ "$EXIT" -eq 0 ] || fail "wait-for-approval-results failed: $STDERR"
  SPLIT_ENTRIES=$(as_entry wait-for-approval-results)
  HANDED_OVER=0
  flow_output | jq -e '.markers | index("checks_left")' > /dev/null 2>&1 || return 0
  HANDED_OVER=1
  approval_checks SPLIT=run CI_EVIDENCE="$(flow_output | jq -r .ci_evidence)" "$@"
  [ "$EXIT" -eq 0 ] || fail "approval-checks failed: $STDERR"
  SPLIT_ENTRIES="$SPLIT_ENTRIES
$(as_entry approval-checks)"
}
assert_failures() { # TEXT — ci_failures holds TEXT
  flow_output | jq -e --arg t "$1" '.ci_failures | contains($t)' > /dev/null \
    || fail "ci_failures lacks [$1]: $(flow_output | jq -r .ci_failures)"
}

GREEN=$(entry wait-for-approval-checks '["checks_green"]')
RED=$(entry wait-for-approval-checks '["checks_failed"]' "required check failing on abc: Test" '{"failed_checks":"Test"}')
CHECKED=$(entry approval-checks '[]')
NOT_PENDING=$(entry device-pending '[]')
PENDING=$(entry device-pending '["device_pending"]')

case_begin "CI green and nothing left: the run goes on as approved"
new_repo
outcome 0 "$GREEN" "$CHECKED" "$NOT_PENDING"
assert_exit 0
assert_no_markers
assert_jq '.ci_failures == ""'
outcome 0 "$GREEN" "$CHECKED" "$PENDING" "$(entry verify-device '[]' PASS '{"passed":true}')"
assert_exit 0
assert_no_markers

case_begin "CI failed: the agent gets the job, the failed check and the failing tests"
new_repo
ci failure skipped "core m::one
" "core m::two
"
outcome 0 "$RED"
assert_exit 0
assert_marker needs_ci_fix
assert_failures "failed on ${HEAD_SHA:0:7}: Test"
assert_failures 'cargo nextest -p core'
assert_failures "https://ci/job"
assert_failures "core m::two"
flow_output | jq -e '.ci_failures | contains("m::one") | not' > /dev/null || fail "a passed test is listed"

case_begin "CI failed and its report can't be read: the job is named and the tests are unknown"
new_repo
touch "$STUB/ci-fail"
outcome 0 "$RED"
assert_exit 0
assert_marker needs_ci_fix
assert_failures "Test"
assert_failures "the failing tests are unknown"

case_begin "CI still running at the limit: the run fails and nothing is fixed"
new_repo
outcome 0 "$(entry wait-for-approval-checks '["checks_failed"]' "required checks still running on ${HEAD_SHA:0:7} after 2700s: Test" '{"failed_checks":"Test"}')"
assert_exit 1
assert_stderr_contains "CI did not finish"
# The text it goes by is wait-for-pr-checks.sh's own.
grep -qF 'required checks still running on ' "$SCRIPTS/wait-for-pr-checks.sh" || fail "wait-for-pr-checks.sh no longer says so"

case_begin "a test CI didn't run and a suite it has no step for run here"
new_repo
ci success success "core m::one
" ""
approval_checks
assert_exit 0
assert_no_markers
grep -E '^nextest run .*m::two' "$STUB/calls" > /dev/null || fail "m::two did not run here: $(cat "$STUB/calls")"
grep -x 'tw-suite' "$STUB/calls" > /dev/null || fail "the suite did not run here: $(cat "$STUB/calls")"
outcome 0 "$GREEN" "$(as_entry approval-checks)" "$NOT_PENDING"
assert_exit 0
assert_no_markers

case_begin "one of those fails: the agent gets its name and output"
touch "$STUB/fail-suite"
approval_checks
assert_marker suites_failed
outcome 1 "$GREEN" "$(as_entry approval-checks)"
assert_exit 0
assert_marker needs_ci_fix
assert_failures "tw-suite"
assert_jq '.context | contains("CI fix 2 of 3")'

case_begin "the device stage failed"
new_repo
outcome 0 "$GREEN" "$CHECKED" "$PENDING" \
  "$(entry verify-device '["has_failures"]' 'FAIL: testCard' '{"passed":false,"failures":["ui: testCard"]}')"
assert_exit 0
assert_marker needs_ci_fix
assert_failures "ui: testCard"

case_begin "the fourth failure in a run fails it"
new_repo
touch "$STUB/ci-fail"
outcome 3 "$RED"
assert_exit 1
assert_stderr_contains "still fails after 3 CI fixes"

case_begin "a missing result is never an approval"
new_repo
outcome 0 "$(entry push '[]')"
assert_exit 1
outcome 0 "$(entry wait-for-approval-checks '[]')"
assert_exit 1
outcome 0 "$GREEN"
assert_exit 1
outcome 0 "$GREEN" "$CHECKED"
assert_exit 1
outcome 0 "$GREEN" "$CHECKED" "$PENDING"
assert_exit 1
run_script approval-outcome.sh PRIOR_CONTEXTS='{{prior_contexts}}' HEAD_SHA="$HEAD_SHA"
assert_exit 1

# --- the wait for CI's results apart from the checks (#4617) ------------------------------------

# same_outcome UNSPLIT_ENTRY SPLIT_ENTRIES — approval-outcome gives the same exit, markers and
# ci_failures for the one-step entry and the two steps' entries.
same_outcome() {
  local one
  outcome 0 "$GREEN" "$1" "$NOT_PENDING"
  one=$(printf '%s ' "$EXIT"; flow_output | jq -cS '{markers, ci_failures}')
  outcome 0 "$GREEN" "$2" "$NOT_PENDING"
  assert_eq "$one" "$(printf '%s ' "$EXIT"; flow_output | jq -cS '{markers, ci_failures}')" "the outcome of the two steps"
}

case_begin "split checks: a failure from approval-checks after a hand-over is named as the one step's (#4617)"
new_repo
ci success success "core m::one
" ""
touch "$STUB/fail-suite"
approval_checks
assert_marker suites_failed
unsplit=$(as_entry approval-checks)
split_checks
assert_eq 1 "$HANDED_OVER" "the wait step handed over"
same_outcome "$unsplit" "$SPLIT_ENTRIES"
assert_marker needs_ci_fix
assert_failures "tw-suite"

case_begin "split checks: a failure wait-for-approval-results ended itself is named as approval-checks' (#4617)"
new_repo
ci success success "core m::one
" ""
touch "$STUB/fail-suite"
approval_checks
assert_marker suites_failed
# When nothing is left, the wait step ends the checks with the report of one step
# (test-acceptance-checks.sh), so its entry is that report under its own name.
report=$(flow_output)
unsplit=$(printf '%s' "$report" | jq -c '{step: "approval-checks", markers: (.markers // []), context: (.context // ""), structured_output: tojson}')
waited=$(printf '%s' "$report" | jq -c '{step: "wait-for-approval-results", markers: (.markers // []), context: (.context // ""), structured_output: tojson}')
same_outcome "$unsplit" "$waited"
assert_marker needs_ci_fix
assert_failures "tw-suite"
# The same with the failure from approval-checks after a hand-over.
handed=$(entry wait-for-approval-results '["checks_left"]' "Left for the checks step" '{"ci_evidence":"{}"}')
same_outcome "$unsplit" "$handed
$unsplit"

case_begin "split checks: CI late or never coming, the checks run in approval-checks with today's outcome (#4617)"
new_repo
# No CI run on the commit: the grace, then everything runs.
echo '{"workflow_runs": []}' > "$STUB/actions.json"
echo '{"jobs": []}' > "$STUB/jobs.json"
echo '{"artifacts": []}' > "$STUB/arts.json"
approval_checks ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=0
unsplit=$(as_entry approval-checks)
: > "$STUB/calls"
split_checks ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=0
assert_eq 1 "$HANDED_OVER" "no CI run: the wait step handed over"
assert_eq 1 "$(grep -cx tw-suite "$STUB/calls")" "the suite runs once"
same_outcome "$unsplit" "$SPLIT_ENTRIES"
assert_exit 0
assert_no_markers
# CI still running at the limit.
echo '{"workflow_runs": [{"id": 101, "workflow_id": 1, "name": "CI", "status": "in_progress", "html_url": "https://ci/run", "run_started_at": "2026-01-01T10:00:00Z"}]}' > "$STUB/actions.json"
echo '{"jobs": [{"name": "Test", "status": "in_progress", "html_url": "https://ci/job", "steps": [{"name": "nextest", "conclusion": null}, {"name": "ran: cargo nextest -p core", "conclusion": null}]}]}' > "$STUB/jobs.json"
approval_checks
unsplit=$(as_entry approval-checks)
split_checks
assert_eq 1 "$HANDED_OVER" "CI late: the wait step handed over"
same_outcome "$unsplit" "$SPLIT_ENTRIES"
assert_exit 0
assert_no_markers

case_begin "split checks: nothing left passes from the wait step; a hand-over without approval-checks never approves (#4617)"
new_repo
outcome 0 "$GREEN" "$(entry wait-for-approval-results '[]')" "$NOT_PENDING"
assert_exit 0
assert_no_markers
outcome 0 "$GREEN" "$(entry wait-for-approval-results '["checks_left"]')" "$NOT_PENDING"
assert_exit 1
assert_stderr_contains "did not run"
outcome 0 "$GREEN" "$(entry wait-for-approval-results '["checks_left"]')" "$CHECKED" "$NOT_PENDING"
assert_exit 0
assert_no_markers
# A run stored before the split: approval-checks alone, as before.
outcome 0 "$GREEN" "$CHECKED" "$NOT_PENDING"
assert_exit 0
assert_no_markers

case_begin "ci-at-approval.wf: the device stage waits for both checks steps, and the wait for CI's results comes after the required checks (#4617)"
wf="$(dirname "$SCRIPTS")/workflows/ci-at-approval.wf"
order=$(grep -oE '^ +(call workflow|call|script) [a-z-]+' "$wf" | awk '{ print $NF }' | paste -sd ' ' -)
case "$order" in
  *"wait-for-approval-checks wait-for-approval-results approval-checks device-pending verify-device approval-outcome"*) ;;
  *) fail "ci-at-approval's steps: $order" ;;
esac
grep -qE '^    if wait-for-approval-results\.checks_left \{' "$wf" || fail "approval-checks isn't under if wait-for-approval-results.checks_left"
awk '/^    unless wait-for-approval-results\.suites_failed \{/ { a = NR } /^      unless approval-checks\.suites_failed \{/ && a { b = NR }
  /^        script device-pending \{/ && b { c = NR } END { exit !(a && b && c && a < b && b < c) }' "$wf" \
  || fail "device-pending isn't under unless wait-for-approval-results.suites_failed { unless approval-checks.suites_failed"

case_begin "a fix that commits nothing, or that is already pushed, fails the run"
new_repo
run_script approval-outcome.sh OUTCOME=fixed
assert_exit 1
assert_stderr_contains "no new commit to push"
commit_file "$repo" core/src/lib.rs "// fixed" fix
run_script approval-outcome.sh OUTCOME=fixed
assert_exit 0
assert_no_markers
git update-ref refs/remotes/origin/feature HEAD
run_script approval-outcome.sh OUTCOME=fixed
assert_exit 1

case_begin "the fix agent's brief: with ci_failures it neither pushes nor polls"
brief="$(dirname "$SCRIPTS")/agents/fix-ci-failures.md"
part=$(awk '/^\{\{#if ci_failures\}\}$/ { n++ } n == 2 && /^\{\{else\}\}$/ { exit } n == 2 { print }' "$brief")
case "$part" in *'{{ci_failures}}'*"Don't push"*) ;; *) fail "the brief's part for ci_failures: $part" ;; esac
case "$part" in *"git push"* | *"--watch"* | *"--workspace"*) fail "the brief's part for ci_failures pushes, polls or runs the suite" ;; esac

cd / || exit 1
finish

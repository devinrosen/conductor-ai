#!/usr/bin/env bash
# acceptance-checks.sh (#4364): the checks of verify.toml before the acceptance agent, without
# those verify or an earlier step passed or CI ran on this commit. The real `conductor pipeline acceptance-checks`
# (VERIFY_CONFIG_CONDUCTOR, set by run.sh) and ci-check-result.sh and verified-sha.sh, over a
# scratch repo in cargo mode with stubs for cargo, gh and one device suite. The parts that need
# neither are in Rust (conductor-verify's pipeline::verify_run::acceptance).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

CONFIG='crates = ["core", "cli"]

[path_tests."data/"]
core = "test(/^data::/)"

[[test_when]]
paths = ["ui/**"]
run = "tw-ui"
stage = "device"'
CI_YML='name: CI
jobs:
  fmt:
    steps:
      - run: cargo fmt --all --check
      - name: "ran: cargo fmt"
        run: echo ran
  test:
    steps:
      - uses: actions/upload-artifact
        with:
          name: passed-tests'
NAMES='["test targets compile","cargo fmt","cargo clippy -p core","cargo nextest -p core"]'

# The stubs, driven by files in $STUB:
#   calls       written: one line per cargo call but `metadata`, and per tw-ui run
#   fail-<verb> cargo <verb> fails; fail-run is `cargo nextest run`, fail-ui the device suite
#   disk-<verb> cargo <verb> fails on a full disk (#4449)
#   list.json   what `cargo nextest list` prints (missing: it fails)
#   gh          written: one line per gh call
#   body, fork  the PR's body and isCrossRepository
#   actions.json, jobs.json, arts.json, dl/   CI's answers and the passed-tests artifact's files
#   clock       when present, the time in s: each `date +%s` adds 1 to it and prints it, so the
#               CI wait's clock moves exactly 1 s per pass (#4453); other `date` calls are real
# The real date, found before any $STUB/bin is on PATH, so the stub doesn't call itself.
REAL_DATE=$(command -v date)
write_stubs() {
  mkdir -p "$STUB/bin" "$STUB/dl"
  cat > "$STUB/bin/cargo" <<'S'
#!/usr/bin/env bash
[ "$1" != metadata ] || { echo "stub: no metadata" >&2; exit 1; }
echo "$*" >> "$STUB/calls"
case "$1 $2" in
  "nextest list")
    [ -f "$STUB/list.json" ] || { echo "error: no such command" >&2; exit 101; }
    cat "$STUB/list.json"
    exit 0 ;;
  "nextest run")
    if [ -f "$STUB/fail-run" ]; then
      echo "        FAIL [   0.101s] core m::three"
      echo "     Summary [   0.1s] 3 tests run: 2 passed, 1 failed, 0 skipped"
      exit 100
    fi
    echo "     Summary [   0.1s] 3 tests run: 3 passed, 0 skipped"
    exit 0 ;;
esac
[ ! -f "$STUB/fail-$1" ] || { echo "error: $1 is broken"; exit 1; }
[ ! -f "$STUB/disk-$1" ] || { echo "error: failed to write target/debug/x.rlib: No space left on device (os error 28)"; exit 101; }
S
  cat > "$STUB/bin/tw-ui" <<'S'
#!/usr/bin/env bash
echo "tw-ui" >> "$STUB/calls"
[ ! -f "$STUB/fail-ui" ] || { echo "Test Case '-[AppUITests.CardTests testCardHeight]' failed (2.1 seconds)."; exit 65; }
S
  cat > "$STUB/bin/gh" <<'S'
#!/usr/bin/env bash
echo "$*" >> "$STUB/gh"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "pr view") jq -n --rawfile b "$STUB/body" --argjson f "$(cat "$STUB/fork")" '{body: $b, headRefOid: "", isCrossRepository: $f}'; exit 0 ;;
  "api repos/o/r/actions/runs?head_sha="*) cat "$STUB/actions.json"; exit 0 ;;
  "api repos/o/r/actions/runs/"*/artifacts*) cat "$STUB/arts.json"; exit 0 ;;
  "api --paginate") cat "$STUB/jobs.json"; exit 0 ;;
  "run download") cp "$STUB/dl/"* "$9/"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
S
  { echo '#!/usr/bin/env bash'; printf 'REAL_DATE=%q\n' "$REAL_DATE"; cat <<'S'
if [ -f "$STUB/clock" ] && [ "$#" -eq 1 ] && [ "$1" = +%s ]; then
  t=$(($(cat "$STUB/clock") + 1))
  echo "$t" > "$STUB/clock"
  echo "$t"
  exit 0
fi
exec "$REAL_DATE" "$@"
S
  } > "$STUB/bin/date"
  chmod +x "$STUB/bin/"*
}

# new_repo [CONFIG] [CI_YML] — a repo with crates core and cli on main and the change core/src/lib.rs
# on branch feature; fresh stubs, no record, no CI run. cd's into it and sets HEAD_SHA.
new_repo() {
  STUB=$(scratch_dir)
  export STUB
  write_stubs
  : > "$STUB/calls"
  : > "$STUB/gh"
  echo "## Summary" > "$STUB/body"
  echo false > "$STUB/fork"
  echo '{"workflow_runs":[]}' > "$STUB/actions.json"
  echo '{"jobs":[]}' > "$STUB/jobs.json"
  echo '{"artifacts":[]}' > "$STUB/arts.json"
  repo=$(scratch_repo)
  commit_file "$repo" core/src/lib.rs "// core" init
  commit_file "$repo" cli/src/lib.rs "// cli" cli
  [ -z "${1-$CONFIG}" ] || commit_file "$repo" .conductor/verify.toml "${1-$CONFIG}" config
  [ -z "${2-$CI_YML}" ] || commit_file "$repo" .github/workflows/ci.yml "${2-$CI_YML}" ci
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
  change core/src/lib.rs
}

# change PATH — a commit that changes PATH. Sets HEAD_SHA.
change() {
  commit_file "$repo" "$1" "// $1 $(git rev-list --count HEAD)" "change $1"
  HEAD_SHA=$(git rev-parse HEAD)
}

# base_moves PATH — the base changes PATH and is merged into feature. Sets FROM and HEAD_SHA.
base_moves() {
  FROM=$(git rev-parse HEAD)
  git checkout -q main
  commit_file "$repo" "$1" "// another PR" "another PR"
  git checkout -q feature
  git merge -q --no-edit main > /dev/null || die "merge failed"
  HEAD_SHA=$(git rev-parse HEAD)
}

# record SHA NAMES_JSON — verify's record in the PR body.
record() {
  printf '%s\n' "## Verification" "" "<!-- conductor:verified-sha $1 -->" "<!-- conductor:verified-passed $2 -->" > "$STUB/body"
}

# ci STATUS STEPS_JSON — one CI run with one job; each step is [name, conclusion].
ci() {
  jq -nc --arg s "$1" '{workflow_runs: [{id: 101, workflow_id: 1, name: "CI", status: $s, html_url: "https://ci/run", run_started_at: "2026-01-01T10:00:00Z"}]}' > "$STUB/actions.json"
  jq -nc --arg s "$1" --argjson st "$2" '{jobs: [{name: "Checks", status: $s, html_url: "https://ci/job", steps: ($st | map({name: .[0], conclusion: .[1]}))}]}' > "$STUB/jobs.json"
}
FMT_OK='[["fmt","success"],["ran: cargo fmt","success"]]'
# ci_jobs STATUS JOBS_JSON — one CI run with several jobs, each {name, status, steps: [[name,
# conclusion]...]}; the Nth job's link is https://ci/job/N.
ci_jobs() {
  jq -nc --arg s "$1" '{workflow_runs: [{id: 101, workflow_id: 1, name: "CI", status: $s, html_url: "https://ci/run", run_started_at: "2026-01-01T10:00:00Z"}]}' > "$STUB/actions.json"
  jq -nc --argjson j "$2" '{jobs: [$j | to_entries[] | .value + {html_url: "https://ci/job/\(.key + 1)",
    steps: (.value.steps | map({name: .[0], conclusion: .[1]}))}]}' > "$STUB/jobs.json"
}
# ci_tests PASSED FAILED — the run's passed-tests artifact.
ci_tests() {
  echo '{"artifacts":[{"id":1,"name":"passed-tests","expired":false,"created_at":"2026-01-01T10:05:00Z"}]}' > "$STUB/arts.json"
  printf '%s' "$1" > "$STUB/dl/passed-tests.txt"
  printf '%s' "$2" > "$STUB/dl/failed-tests.txt"
}
# machine NAME... — the tests of core on this machine.
machine() {
  jq -nc '{"rust-suites": {core: {testcases: ($ARGS.positional | map({key: ., value: {ignored: false, "filter-match": {status: "matches"}}}) | from_entries)}}}' \
    --args "$@" > "$STUB/list.json"
}

checks() { # PART [ENV=VAL...]
  local part="$1"
  shift
  run_script acceptance-checks.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PART="$part" HEAD_SHA="$HEAD_SHA" \
    PR_NUMBER=7 BASE_BRANCH=main DRY_RUN=false ACCEPTANCE_CI_WAIT=0 ACCEPTANCE_CI_POLL=1 "$@"
}
field() { flow_output | jq -r ".$1"; }
ran() { grep -cE -- "$1" "$STUB/calls"; } # REGEX
assert_ran() { [ "$(ran "$1")" -gt 0 ] || fail "[$1] did not run; calls: $(cat "$STUB/calls")"; }
assert_not_ran() { [ "$(ran "$1")" -eq 0 ] || fail "[$1] ran; calls: $(cat "$STUB/calls")"; }
assert_all_ran() {
  assert_ran '^fmt '
  assert_ran '^clippy -p core '
  assert_ran '^test --workspace --no-run'
  assert_ran '^nextest run .*package\(core\)$'
}
assert_ci_not_read() { if grep -q "actions/runs" "$STUB/gh"; then fail "CI was read: $(cat "$STUB/gh")"; fi; }
assert_ci_read_once() { assert_eq 1 "$(grep -c 'actions/runs?head_sha' "$STUB/gh")" "CI reads"; }
# assert_row CHECK TEXT — CHECK's row of the report contains TEXT.
assert_row() {
  local row
  row=$(field checks_report | grep -F "| \`$1\` |")
  case "$row" in *"$2"*) ;; *) fail "the row of $1 lacks [$2]: ${row:-none}; report: $(field checks_report)" ;; esac
}

# --- verify's record --------------------------------------------------------------------------

case_begin "the head is the commit verify passed on: nothing runs, and CI is read once without waiting"
new_repo
record "$HEAD_SHA" "$NAMES"
# CI is read for a failed ran: step, which counts even for a check verify passed (#4780).
checks checks ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=60
assert_exit 0
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_ci_read_once
assert_row "cargo nextest -p core" "| passed | \`${HEAD_SHA:0:7}\` | verify passed it on this commit |"
assert_jq '.suite_report == "" and .device_report == "" and .verified_sha_script == ""'

case_begin "a new commit after verify: every check runs, and the report says why"
new_repo "$CONFIG" ""
record "$HEAD_SHA" "$NAMES"
old=$HEAD_SHA
change core/src/lib.rs
checks checks
assert_exit 0
assert_no_markers
assert_all_ran
assert_row "cargo fmt" "ran here: verify last passed on ${old:0:7}, not on this commit"

case_begin "a base merge: every check runs, and those of the files it brought in too"
new_repo "$CONFIG" ""
record "$HEAD_SHA" "$NAMES"
base_moves cli/src/other.rs
checks checks MERGED_FROM="$FROM"
assert_exit 0
assert_all_ran
assert_ran '^nextest run .*package\(cli\)$'
assert_row "cargo nextest -p cli" "passed"

case_begin "no record: every check runs"
new_repo "$CONFIG" ""
checks checks
assert_exit 0
assert_all_ran
assert_row "cargo fmt" "the PR body has no verify record"

case_begin "a PR from a fork, or one gh doesn't place: its record and its CI don't count"
for fork in true null; do
  new_repo
  record "$HEAD_SHA" "$NAMES"
  echo "$fork" > "$STUB/fork"
  ci completed "$FMT_OK"
  checks checks
  assert_exit 0
  assert_all_ran
  assert_ci_not_read
  assert_row "cargo fmt" "the PR is from a fork"
done

case_begin "a check verify ran for fewer changed files runs again on the same commit"
new_repo "$CONFIG" ""
git reset -q --hard main
change data/x.txt
base_moves core/src/other.rs
record "$HEAD_SHA" "$NAMES"
checks checks MERGED_FROM="$FROM"
assert_exit 0
assert_ran '^nextest run .*package\(core\)$'
assert_not_ran '^fmt '
assert_row "cargo nextest -p core" "fewer changed files"

# --- CI's report -------------------------------------------------------------------------------

case_begin "a check CI ran and passed isn't run here"
new_repo
ci completed "$FMT_OK"
checks checks
assert_exit 0
assert_no_markers
assert_not_ran '^fmt '
assert_ran '^clippy '
assert_row "cargo fmt" 'CI job `Checks` passed it on this commit ([job](https://ci/job))'

case_begin "a ran: step that was skipped, is missing or has another name: the check runs"
for steps in '[["fmt","skipped"],["ran: cargo fmt","skipped"]]' '[["fmt","success"]]' '[["fmt","success"],["ran: cargo format","success"]]'; do
  new_repo
  ci completed "$steps"
  checks checks
  assert_exit 0
  assert_no_markers
  assert_ran '^fmt '
done
assert_row "cargo fmt" 'CI has no `ran: cargo fmt` step on this commit'

case_begin "a near pass of the script tests isn't a pass of them: with no CI result they run here (#4773)"
new_repo "$CONFIG" "${CI_YML}
      - name: \"ran: pipeline script tests\"
        run: echo ran"
commit_file "$repo" .conductor/tests/run.sh 'echo "run.sh $*" >> "$STUB/calls"; echo "passed: 1, failed: 0"' "run.sh"
change .conductor/scripts/foo.sh
# A change under .conductor/scripts also needs `conductor workflow validate`, which would start the
# conductor on PATH: CI has none there.
record "$HEAD_SHA" '["test targets compile","conductor workflow validate","cargo fmt","cargo clippy -p core","cargo nextest -p core","pipeline script tests (near)"]'
ci completed "$FMT_OK"
checks checks
assert_exit 0
assert_no_markers
assert_ran '^run.sh'
assert_not_ran '^nextest run'
assert_row "pipeline script tests" 'CI has no `ran: pipeline script tests` step on this commit'

case_begin "a check that failed in CI fails here without a run"
new_repo
ci completed '[["fmt","failure"],["ran: cargo fmt","skipped"]]'
checks checks
assert_exit 0
assert_marker suites_failed
assert_not_ran '^fmt '
assert_not_ran '^nextest '
assert_row "cargo fmt" "**failed**"
assert_row "cargo nextest -p core" "not run: an earlier stage failed"
assert_jq '.suite_report | fromjson | .checks | any(.command == "cargo fmt" and .result == "fail" and (.excerpt | contains("https://ci/job")))'

case_begin "CI still running at the limit: a progress line, then the check runs here"
new_repo
ci in_progress '[["fmt",null],["ran: cargo fmt",null]]'
# The fake clock: the first pass is at 1 s of a 2 s limit, the second at the limit (#4453).
echo 1000 > "$STUB/clock"
checks checks ACCEPTANCE_CI_WAIT=2
assert_exit 0
assert_no_markers
assert_ran '^fmt '
assert_stderr_contains '<<<PROGRESS>>> {"doing":"waiting for CI: cargo fmt, tests","done":0,"total":2}'
assert_eq 1 "$(grep -c 'waiting for CI' <<< "$STDERR")" "progress lines before the limit"
assert_stderr_contains "after 2 s"
assert_row "cargo fmt" "CI hadn't finished it when the wait ended"

case_begin "no run on the commit: the grace, then everything runs"
new_repo
checks checks ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=0
assert_exit 0
assert_all_ran
assert_row "cargo fmt" "CI has no run on this commit"

case_begin "a repo whose workflows have no ran: step for a check left: CI isn't read"
new_repo "$CONFIG" "name: CI"
ci completed "$FMT_OK"
checks checks
assert_exit 0
assert_all_ran
assert_ci_not_read

# --- CI's tests ---------------------------------------------------------------------------------

case_begin "only the tests CI didn't run are run here"
new_repo
ci completed "$FMT_OK"
ci_tests $'core m::one\ncore m::two\n' ""
machine m::one m::two mac::only
checks checks
assert_exit 0
assert_no_markers
assert_eq 1 "$(ran '^nextest run ')" "test runs"
grep -qF -- '-E package(core) & ((binary_id(=core) & (test(=mac::only))))' "$STUB/calls" || fail "the filter: $(cat "$STUB/calls")"
assert_row "cargo nextest -p core" "1 of 3 tests aren't in CI's list of passed tests"

case_begin "CI passed every test: none runs here"
new_repo
ci completed "$FMT_OK"
ci_tests $'core m::one\ncore m::linux_only\n' ""
machine m::one
checks checks
assert_exit 0
assert_not_ran '^nextest run '
assert_row "cargo nextest -p core" "passed its 1 test on this commit"

case_begin "a test that failed in CI fails the check by name, without a run"
new_repo
ci completed "$FMT_OK"
ci_tests $'core m::one\n' $'core m::two\n'
machine m::one m::two
checks checks
assert_marker suites_failed
assert_not_ran '^nextest run '
assert_jq '.suite_report | fromjson | .checks | any(.command == "cargo nextest -p core" and .tests == "core m::two")'

case_begin "an unreadable list, no list, or a machine whose tests can't be listed: every test runs"
new_repo
ci completed "$FMT_OK"
ci_tests $'<html>\n' ""
machine m::one
checks checks
assert_ran '^nextest run .*package\(core\)$'
assert_row "cargo nextest -p core" "the list of tests CI passed misses a file or has a line that is not a test"
new_repo
ci completed "$FMT_OK"
machine m::one
checks checks
assert_ran '^nextest run .*package\(core\)$'
new_repo
ci completed "$FMT_OK"
ci_tests $'core m::one\n' ""
checks checks
assert_ran '^nextest run .*package\(core\)$'
assert_row "cargo nextest -p core" "could not be listed"

# --- a failure ------------------------------------------------------------------------------------

case_begin "a failing suite is reported with its tests, as a failed verification"
new_repo "$CONFIG" ""
touch "$STUB/fail-run"
checks checks
assert_exit 0
assert_marker suites_failed
assert_no_marker device_checks_left
assert_jq '.suite_report | fromjson | .verified == false and .suite_failure == true and .source == "acceptance-checks" and .criteria == []'
assert_jq '.suite_report | fromjson | .checks | any(.command == "cargo nextest -p core" and .result == "fail" and .tests == "core m::three")'
assert_jq '.suite_report | fromjson | .summary | contains("cargo nextest -p core") and contains("core m::three")'
assert_stderr_contains "cargo nextest -p core failed on ${HEAD_SHA:0:7}"

# --- the device part --------------------------------------------------------------------------------

DEVICE='test_when: tw-ui'
device_repo() {
  new_repo "$@"
  git reset -q --hard main
  change ui/App.swift
}

case_begin "only a device check is left: the first part runs nothing and leaves it, the second runs it"
device_repo
record "$HEAD_SHA" '["cargo build","cargo fmt"]'
checks checks
assert_exit 0
assert_marker device_checks_left
assert_eq "" "$(cat "$STUB/calls")" "commands run"
evidence=$(field checks_evidence)
: > "$STUB/gh"
checks device EVIDENCE="$evidence"
assert_exit 0
assert_no_markers
assert_eq "tw-ui" "$(cat "$STUB/calls")" "commands run"
assert_eq "" "$(cat "$STUB/gh")" "gh calls of the device part"
assert_jq ".device_report | contains(\"\`$DEVICE\`\") and contains(\"passed\")"
assert_jq 'has("checks_report") | not'

case_begin "a device check verify passed on this commit leaves nothing for the device part"
device_repo
record "$HEAD_SHA" "[\"cargo build\",\"cargo fmt\",\"$DEVICE\"]"
checks checks
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_row "$DEVICE" "verify passed it on this commit"

case_begin "a failing device check is named; without evidence every device check runs"
for evidence in ""; do
  device_repo
  touch "$STUB/fail-ui"
  checks device EVIDENCE="$evidence"
  assert_exit 0
  assert_marker suites_failed
  assert_jq '.suite_report | fromjson | .checks[0].tests | contains("testCardHeight")'
done

# --- nothing to do, and refusals ---------------------------------------------------------------------

case_begin "no verify.toml, or a dry run: empty outputs, and the brief gets verified-sha.sh as before"
new_repo ""
checks checks
assert_exit 0
assert_no_markers
assert_jq '.checks_report == "" and .suite_report == "" and (.verified_sha_script | endswith("/verified-sha.sh"))'
new_repo
checks checks DRY_RUN=true
assert_exit 0
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")$(cat "$STUB/gh")" "commands run"

case_begin "uncommitted changes are refused; another HEAD fails"
new_repo
echo x > stray.txt
checks checks
assert_exit 1
assert_stderr_contains "FLOW_STOP: not merged: the worktree has uncommitted changes"
rm stray.txt
checks checks HEAD_SHA=0123456789abcdef0123456789abcdef01234567
assert_exit 1
assert_stderr_contains "is not the PR head 0123456"

case_begin "a config error fails the step without a stop marker"
new_repo "crates = [" ""
checks checks
assert_exit 1
case "$STDERR" in *FLOW_STOP*) fail "a stop marker: $STDERR" ;; esac
assert_stderr_contains "the checks could not run"

case_begin "a check that fails on a full disk fails the step with no report, so no fix starts (#4449)"
new_repo
touch "$STUB/disk-test"
checks checks
assert_exit 1
assert_eq "" "$(flow_output)" "flow output"
case "$STDERR" in *FLOW_STOP*) fail "a stop marker: $STDERR" ;; esac
assert_stderr_contains "the disk is full (No space left on device) while the checks ran"
assert_stderr_contains "then resume the run, which runs the checks again"
assert_ran '^test --workspace --no-run'
assert_not_ran '^nextest run'

# sig_conductor — a conductor that SIGTERM stops (a shutdown, #4767), where SIG_AT says: `run`
# the acceptance-checks command, `probe` its --help probe, `old-probe` the --help probe of
# `pipeline verify` after the conductor said it has no acceptance-checks.
sig_conductor() {
  { echo '#!/usr/bin/env bash'
    cat <<'S'
case "$SIG_AT $2 $3" in
  "run acceptance-checks --help") ;;
  "run acceptance-checks "* | "probe acceptance-checks --help" | "old-probe verify --help") kill -TERM $$ ;;
  "old-probe acceptance-checks "*) echo "error: unrecognized subcommand" >&2; exit 2 ;;
esac
S
    printf 'exec %s "$@"\n' "${VERIFY_CONFIG_CONDUCTOR:-conductor}"
  } > "$STUB/bin/sig-conductor"
  chmod +x "$STUB/bin/sig-conductor"
}

case_begin "a check or probe stopped by SIGTERM exits 143 with no suites_failed or has_failures (#4767)"
for at in run probe old-probe; do
  new_repo
  sig_conductor
  checks checks VERIFY_CONFIG_CONDUCTOR=sig-conductor SIG_AT="$at"
  assert_exit 143
  assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"
  assert_stdout_not_contains "suites_failed"
  assert_stdout_not_contains "has_failures"
  case "$STDERR" in *FLOW_STOP*) fail "$at: a stop marker: $STDERR" ;; esac
  assert_not_ran '^nextest run'
done

# old_conductor — a conductor with `pipeline verify` but without `pipeline acceptance-checks`.
old_conductor() {
  printf '#!/usr/bin/env bash\n[ "$2" != acceptance-checks ] || { echo "error: unrecognized subcommand" >&2; exit 2; }\nexec %s "$@"\n' \
    "${VERIFY_CONFIG_CONDUCTOR:-conductor}" > "$STUB/bin/old-conductor"
  chmod +x "$STUB/bin/old-conductor"
}

case_begin "an older conductor: the whole verify runs, and nothing is skipped"
new_repo
old_conductor
record "$HEAD_SHA" "$NAMES"
checks checks VERIFY_CONFIG_CONDUCTOR=old-conductor VERIFY_STAGE=lint VERIFY_SUMMARY=1
assert_exit 0
assert_no_markers
assert_all_ran
assert_ci_not_read
assert_stderr_contains "with nothing skipped"
assert_row "cargo nextest -p core" "| passed | \`${HEAD_SHA:0:7}\` | "
assert_row "cargo fmt" "ran here: this conductor is older than 0.44.0"
assert_jq '.suite_report == ""'

case_begin "an older conductor runs the device stage with the others, and the device part runs nothing"
new_repo
old_conductor
change ui/Card.swift
checks checks VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 0
assert_no_markers
assert_ran '^tw-ui'
: > "$STUB/calls"
checks device VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 0
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run"

case_begin "an older conductor: a failed check is reported with its tests"
new_repo
old_conductor
touch "$STUB/fail-run"
checks checks VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 0
assert_marker suites_failed
assert_row "cargo nextest -p core" "**failed**"
assert_jq '.suite_report | fromjson | .verified == false and .suite_failure == true and (.summary | contains("cargo nextest -p core"))'
assert_jq '.suite_report | fromjson | [.checks[] | select(.result == "fail")][0].excerpt | contains("m::three")'

case_begin "an older conductor whose verify prints no result fails the step"
new_repo
printf '#!/bin/sh\n[ "$2" != acceptance-checks ] || { echo "error: unrecognized subcommand" >&2; exit 2; }\n' > "$STUB/bin/old-conductor"
chmod +x "$STUB/bin/old-conductor"
checks checks VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 1
assert_stderr_contains "printed no readable result"

case_begin "a conductor with neither command says which version is needed"
new_repo
printf '#!/bin/sh\necho "error: unrecognized subcommand" >&2\nexit 2\n' > "$STUB/bin/old-conductor"
chmod +x "$STUB/bin/old-conductor"
checks checks VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 1
assert_stderr_contains "install conductor 0.44.0 or later"

# --- the wait for CI and the checks in two steps (#4400) ------------------------------------------

# two_steps [ENV=VAL...] — part checks as prepare-merge runs it: the wait step (SPLIT=wait), then,
# when it leaves checks, the checks step (SPLIT=run) with the wait step's ci_evidence. STDOUT,
# STDERR and EXIT are the last step's; on_wait and on_run switch to either. WAIT_CALLS is the
# number of lines of calls the wait step made: wait_calls and run_calls print each step's.
two_steps() {
  checks checks SPLIT=wait "$@"
  W_OUT=$STDOUT W_ERR=$STDERR W_EXIT=$EXIT
  WAIT_CALLS=$(wc -l < "$STUB/calls" | tr -d ' ')
  R_OUT="" R_ERR="" R_EXIT=""
  [ "$EXIT" -eq 0 ] && flow_output | jq -e '.markers | index("checks_left")' > /dev/null 2>&1 || return 0
  checks checks SPLIT=run CI_EVIDENCE="$(field ci_evidence)" "$@"
  R_OUT=$STDOUT R_ERR=$STDERR R_EXIT=$EXIT
}
on_wait() { STDOUT=$W_OUT STDERR=$W_ERR EXIT=$W_EXIT; }
on_run() { STDOUT=$R_OUT STDERR=$R_ERR EXIT=$R_EXIT; }
wait_calls() { head -n "${WAIT_CALLS}" "$STUB/calls"; }
run_calls() { tail -n "+$((WAIT_CALLS + 1))" "$STUB/calls"; }
assert_no_run_step() { [ -z "$R_EXIT" ] || fail "the checks step ran: $(on_run; flow_output)"; }
assert_no_progress() { case "$STDERR" in *"<<<PROGRESS>>> {\"doing\":\"waiting for CI"*) fail "a progress line: $STDERR" ;; esac; }
# same_result — the fields of the step's result that the workflow reads, as one JSON.
same_result() { flow_output | jq -cS '{markers, context, suite_report, checks_report, device_report, checks_evidence, proof_tests, device_proof_tests}'; }

case_begin "two steps, every check covered: the wait step ends the checks, nothing waits for a compute place, and the report is the one of one step"
for covered in record ci; do
  new_repo
  if [ "$covered" = record ]; then
    record "$HEAD_SHA" "$NAMES"
  else
    # verify ran all but fmt on this commit, and CI passed fmt.
    record "$HEAD_SHA" '["test targets compile","cargo clippy -p core","cargo nextest -p core"]'
    ci completed "$FMT_OK"
  fi
  checks checks
  assert_exit 0
  one=$(same_result)
  : > "$STUB/calls"
  two_steps
  assert_exit 0
  assert_no_run_step
  assert_no_marker checks_left
  assert_eq "" "$(cat "$STUB/calls")" "commands run ($covered)"
  assert_eq "$one" "$(same_result)" "the report of the wait step ($covered)"
  assert_jq '.ci_evidence == ""'
done

case_begin "two steps, CI still running at the limit: the progress line in the wait step, then the check runs once in the checks step"
new_repo
ci in_progress '[["fmt",null],["ran: cargo fmt",null]]'
# The fake clock, as in the one-step case: one progress line, then the 2 s limit (#4453).
echo 1000 > "$STUB/clock"
two_steps ACCEPTANCE_CI_WAIT=2
on_wait
assert_exit 0
assert_marker checks_left
assert_stderr_contains '<<<PROGRESS>>> {"doing":"waiting for CI: cargo fmt, tests","done":0,"total":2}'
assert_eq 1 "$(grep -c 'waiting for CI' <<< "$STDERR")" "progress lines before the limit"
assert_stderr_contains "after 2 s"
assert_jq '.checks_report == "" and .suite_report == "" and (.ci_evidence | fromjson | .head) != null'
assert_eq "" "$(wait_calls)" "commands of the wait step"
on_run
assert_exit 0
assert_no_markers
assert_no_progress
assert_eq 1 "$(run_calls | grep -c '^fmt ')" "fmt runs in the checks step"
assert_row "cargo fmt" "CI hadn't finished it when the wait ended"
assert_jq '.ci_evidence == ""'

case_begin "two steps, no CI run on the commit: the grace in the wait step, then everything runs in the checks step"
new_repo
two_steps ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=0
on_wait
assert_marker checks_left
assert_eq "" "$(wait_calls)" "commands of the wait step"
on_run
assert_exit 0
assert_all_ran
assert_row "cargo fmt" "CI has no run on this commit"

case_begin "two steps, a check that failed in CI: the checks step fails without a run, or the wait step when nothing else is left"
new_repo
ci completed '[["fmt","failure"],["ran: cargo fmt","skipped"]]'
two_steps
on_wait
assert_marker checks_left
on_run
assert_exit 0
assert_marker suites_failed
assert_not_ran '^fmt '
assert_not_ran '^nextest '
assert_row "cargo fmt" "**failed**"
assert_row "cargo nextest -p core" "not run: an earlier stage failed"
assert_jq '.suite_report | fromjson | .checks | any(.command == "cargo fmt" and .result == "fail" and (.excerpt | contains("https://ci/job")))'
# Only fmt was left, and CI failed it: the wait step reports it as one step does.
new_repo
record "$HEAD_SHA" '["test targets compile","cargo clippy -p core","cargo nextest -p core"]'
ci completed '[["fmt","failure"],["ran: cargo fmt","skipped"]]'
checks checks
assert_marker suites_failed
one=$(same_result)
: > "$STUB/calls"
two_steps
assert_no_run_step
assert_marker suites_failed
assert_no_marker checks_left
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_eq "$one" "$(same_result)" "the wait step's failure report"

case_begin "two steps, a check CI doesn't cover runs once, in the checks step"
new_repo
ci completed "$FMT_OK"
ci_tests $'core m::one\ncore m::two\n' ""
machine m::one m::two mac::only
two_steps
on_wait
assert_marker checks_left
assert_eq "" "$(wait_calls)" "commands of the wait step"
on_run
assert_exit 0
assert_no_markers
assert_eq 1 "$(run_calls | grep -c '^nextest run ')" "test runs in the checks step"
assert_eq 1 "$(run_calls | grep -c '^clippy -p core ')" "clippy runs in the checks step"
assert_not_ran '^fmt '
grep -qF -- '-E package(core) & ((binary_id(=core) & (test(=mac::only))))' "$STUB/calls" || fail "the filter: $(cat "$STUB/calls")"
assert_row "cargo nextest -p core" "1 of 3 tests aren't in CI's list of passed tests"
assert_row "cargo fmt" 'CI job `Checks` passed it on this commit'

case_begin "two steps: a dry run, no verify.toml, a fork or an older conductor ends the wait at once, without CI"
new_repo
two_steps DRY_RUN=true
assert_no_run_step
assert_no_markers
assert_ci_not_read
assert_no_progress
new_repo ""
two_steps
assert_no_run_step
assert_no_markers
assert_ci_not_read
for kind in fork old; do
  new_repo
  ci in_progress '[["fmt",null],["ran: cargo fmt",null]]'
  if [ "$kind" = fork ]; then
    echo true > "$STUB/fork"
    two_steps ACCEPTANCE_CI_WAIT=60
  else
    old_conductor
    two_steps ACCEPTANCE_CI_WAIT=60 VERIFY_CONFIG_CONDUCTOR=old-conductor
  fi
  on_wait
  assert_exit 0
  assert_marker checks_left
  assert_no_progress
  assert_eq "" "$(wait_calls)" "commands of the wait step ($kind)"
  on_run
  assert_exit 0
  assert_all_ran
  assert_ci_not_read
done

case_begin "two steps: the checks step without usable evidence reads CI once, without waiting"
new_repo
ci in_progress '[["fmt",null],["ran: cargo fmt",null]]'
for evidence in "" '{"head":"0123456"}'; do
  : > "$STUB/gh"
  : > "$STUB/calls"
  checks checks SPLIT=run CI_EVIDENCE="$evidence" ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=60
  assert_exit 0
  assert_stderr_contains "no usable evidence from the wait step"
  assert_no_progress
  assert_eq 1 "$(grep -c 'actions/runs?head_sha' "$STUB/gh")" "CI reads"
  assert_ran '^fmt '
  assert_row "cargo fmt" "CI hadn't finished it when the wait ended"
done
# CI's list of tests is gone from the git dir: it is read again.
new_repo
ci completed "$FMT_OK"
ci_tests $'core m::one\ncore m::two\n' ""
machine m::one m::two mac::only
checks checks SPLIT=wait
evidence=$(field ci_evidence)
rm -rf "$(git rev-parse --absolute-git-dir)/conductor-acceptance-ci"
checks checks SPLIT=run CI_EVIDENCE="$evidence"
assert_exit 0
assert_stderr_contains "no usable evidence from the wait step"
assert_eq 1 "$(ran '^nextest run ')" "test runs"
assert_row "cargo nextest -p core" "1 of 3 tests aren't in CI's list of passed tests"

# --- a ran: step CI failed counts, also for a check that passed here (#4780) -----------------------

case_begin "verify passed every check, and CI's ran: cargo fmt was skipped after its check failed: the check fails, with CI's job and link (#4780)"
new_repo
record "$HEAD_SHA" "$NAMES"
ci completed '[["fmt","failure"],["ran: cargo fmt","skipped"]]'
checks checks
assert_exit 0
assert_marker suites_failed
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_row "cargo fmt" '| **failed** |'
assert_row "cargo fmt" 'CI job `Checks` failed it on this commit ([job](https://ci/job))'
assert_jq '.suite_report | fromjson | .checks | any(.command == "cargo fmt" and .result == "fail" and (.excerpt | contains("https://ci/job")))'
one=$(same_result)
: > "$STUB/calls"
two_steps
assert_no_run_step
assert_marker suites_failed
assert_no_marker checks_left
assert_eq "" "$(cat "$STUB/calls")" "commands run in two steps"
assert_eq "$one" "$(same_result)" "the wait step's failure report"

case_begin "a check verify never runs: a failure of CI's ran: pipeline base tests fails the checks, with the job and its link (#4780)"
new_repo "$CONFIG" "${CI_YML}
  base:
    steps:
      - name: \"ran: pipeline base tests\"
        run: echo ran"
record "$HEAD_SHA" "$NAMES"
ci_jobs completed '[{"name": "Checks", "status": "completed", "steps": [["fmt","success"],["ran: cargo fmt","success"]]},
  {"name": "Pipeline Base", "status": "completed", "steps": [["Run ./.github/actions/pipeline-verdict","failure"],["ran: pipeline base tests","skipped"]]}]'
for split in "" wait; do
  : > "$STUB/calls"
  checks checks SPLIT="$split"
  assert_exit 0
  assert_marker suites_failed
  assert_no_marker checks_left
  assert_eq "" "$(cat "$STUB/calls")" "commands run (SPLIT=$split)"
  assert_row "pipeline base tests" '| **failed** |'
  assert_row "pipeline base tests" 'CI job `Pipeline Base` failed it on this commit ([job](https://ci/job/2))'
  assert_row "cargo fmt" "verify passed it on this commit"
  assert_jq '.suite_report | fromjson | .checks | any(.command == "pipeline base tests" and .result == "fail" and (.excerpt | contains("https://ci/job/2")))'
done

case_begin "every check passed here: a ran: job that was cancelled, or is still running, fails nothing and adds no wait (#4780)"
for kind in cancelled running; do
  new_repo
  record "$HEAD_SHA" "$NAMES"
  if [ "$kind" = cancelled ]; then
    ci completed '[["fmt","cancelled"],["ran: cargo fmt","skipped"]]'
  else
    ci in_progress '[["fmt",null],["ran: cargo fmt",null]]'
  fi
  echo 1000 > "$STUB/clock"
  checks checks ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=60
  assert_exit 0
  assert_no_markers
  assert_no_progress
  assert_eq "" "$(cat "$STUB/calls")" "commands run ($kind)"
  assert_ci_read_once
  assert_row "cargo fmt" "| passed | \`${HEAD_SHA:0:7}\` | verify passed it on this commit |"
  : > "$STUB/gh"
  two_steps ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=60
  assert_no_run_step
  assert_no_markers
  assert_no_progress
  assert_ci_read_once
done

case_begin "a failing job without a ran: step, which isn't required, stays a note and doesn't fail the checks (#4780)"
new_repo
record "$HEAD_SHA" "$NAMES"
ci_jobs completed '[{"name": "Checks", "status": "completed", "steps": [["fmt","success"],["ran: cargo fmt","success"]]},
  {"name": "Schema Diagram Count", "status": "completed", "steps": [["count","failure"]]}]'
checks checks
assert_exit 0
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_jq '.suite_report == "" and (.checks_report | contains("**failed**") | not)'

case_begin "the matrix form: a part that failed is found through the last job, which carries the ran: step (#4772, #4780)"
new_repo "$CONFIG" "${CI_YML}
  scripts:
    steps:
      - name: \"ran: pipeline script tests\"
        run: echo ran"
commit_file "$repo" .conductor/tests/run.sh 'echo "run.sh $*" >> "$STUB/calls"; echo "passed: 1, failed: 0"' "run.sh"
change .conductor/scripts/foo.sh
record "$HEAD_SHA" '["test targets compile","conductor workflow validate","cargo fmt","cargo clippy -p core","cargo nextest -p core","pipeline script tests"]'
ci_jobs completed '[{"name": "Checks", "status": "completed", "steps": [["fmt","success"],["ran: cargo fmt","success"]]},
  {"name": "Pipeline Scripts (1/2)", "status": "completed", "steps": [["Run the tests","failure"]]},
  {"name": "Pipeline Scripts (2/2)", "status": "completed", "steps": [["Run the tests","success"]]},
  {"name": "Pipeline Scripts", "status": "completed", "steps": [["Run ./.github/actions/pipeline-verdict","failure"],["ran: pipeline script tests","skipped"]]}]'
checks checks
assert_exit 0
assert_marker suites_failed
assert_not_ran '^run.sh'
assert_row "pipeline script tests" '| **failed** |'
assert_row "pipeline script tests" 'CI job `Pipeline Scripts` failed it on this commit ([job](https://ci/job/4))'
assert_jq '.suite_report | fromjson | .checks | any(.command == "pipeline script tests" and .result == "fail" and (.excerpt | contains("https://ci/job/4")))'

# --- ci-at-approval and merge-prepared split the same way (#4617) --------------------------------

WF_DIR="$(dirname "$SCRIPTS")/workflows"
# step_block FILE STEP — the lines of script STEP in FILE, from its `script` line to its closing brace.
step_block() {
  awk -v s="$2" '
    !p && $0 ~ ("^ *script " s " \\{") { p = 1; d = 0 }
    p { print; t = $0; o = gsub(/\{/, "", t); t = $0; c = gsub(/\}/, "", t); d += o - c; if (d <= 0) exit }' "$1"
}
# split_shape WF WAIT CHECKS — WAIT and CHECKS of WF run part checks of acceptance-checks.sh with
# SPLIT = "wait" and SPLIT = "run", the checks step with the wait's evidence and inside
# `if WAIT.checks_left`, and without the old 9000 s timeout of one step.
split_shape() {
  local file="$WF_DIR/$1.wf" wait checks left
  [ -f "$file" ] || { fail "no $1.wf"; return 0; }
  # Spaces squashed: ci-at-approval.wf aligns its env.
  wait=$(step_block "$file" "$2" | tr -s ' ')
  checks=$(step_block "$file" "$3" | tr -s ' ')
  for want in 'acceptance-checks"' 'PART = "checks"' 'SPLIT = "wait"' 'timeout = 3000'; do
    grep -qF -- "$want" <<< "$wait" || fail "$1: $2 lacks [$want]: $wait"
  done
  for want in 'acceptance-checks"' 'PART = "checks"' 'SPLIT = "run"' 'CI_EVIDENCE = "{{ci_evidence}}"' 'timeout = 7200'; do
    grep -qF -- "$want" <<< "$checks" || fail "$1: $3 lacks [$want]: $checks"
  done
  if grep -qF 'CI_EVIDENCE' <<< "$wait"; then fail "$1: $2 passes CI_EVIDENCE"; fi
  left=$(awk -v w="$2" -v c="$3" '$0 ~ ("^ *if " w "\\.checks_left \\{") { p = NR } p && $0 ~ ("^ *script " c " \\{") { print "inside"; exit }' "$file")
  assert_eq inside "$left" "$1: $3 inside if $2.checks_left"
}

for split in "ci-at-approval wait-for-approval-results approval-checks" "merge-prepared wait-for-merged-results merged-checks"; do
  read -r wf wait_step checks_step <<< "$split"

  case_begin "$wf: $wait_step waits with SPLIT = wait, and $checks_step runs what is left with SPLIT = run (#4617)"
  split_shape "$wf" "$wait_step" "$checks_step"

  case_begin "$wf, every check covered by CI: $checks_step is skipped, and $wait_step's report is the one of one step (#4617)"
  new_repo
  # verify ran all but fmt on this commit, and CI passed fmt.
  record "$HEAD_SHA" '["test targets compile","cargo clippy -p core","cargo nextest -p core"]'
  ci completed "$FMT_OK"
  checks checks
  assert_exit 0
  one=$(same_result)
  : > "$STUB/calls"
  two_steps
  assert_exit 0
  assert_no_run_step
  assert_no_marker checks_left
  assert_eq "" "$(cat "$STUB/calls")" "$wf: commands run"
  assert_eq "$one" "$(same_result)" "$wf: the report of $wait_step"

  case_begin "$wf, a check left to run: it runs once, in $checks_step, with the report of one step (#4617)"
  new_repo
  ci completed "$FMT_OK"
  ci_tests $'core m::one\ncore m::two\n' ""
  machine m::one m::two mac::only
  checks checks
  assert_exit 0
  one=$(same_result)
  : > "$STUB/calls"
  two_steps
  on_wait
  assert_marker checks_left
  assert_eq "" "$(wait_calls)" "$wf: commands of $wait_step"
  on_run
  assert_exit 0
  assert_eq 1 "$(run_calls | grep -c '^nextest run ')" "$wf: test runs in $checks_step"
  assert_eq "$one" "$(same_result)" "$wf: the report of $checks_step"

  case_begin "$wf, a check that failed in CI: the same failure as one step, from $checks_step or from $wait_step (#4617)"
  new_repo
  ci completed '[["fmt","failure"],["ran: cargo fmt","skipped"]]'
  checks checks
  assert_marker suites_failed
  one=$(same_result)
  two_steps
  on_run
  assert_exit 0
  assert_eq "$one" "$(same_result)" "$wf: the failure of $checks_step"
  new_repo
  record "$HEAD_SHA" '["test targets compile","cargo clippy -p core","cargo nextest -p core"]'
  ci completed '[["fmt","failure"],["ran: cargo fmt","skipped"]]'
  checks checks
  one=$(same_result)
  two_steps
  assert_no_run_step
  assert_eq "$one" "$(same_result)" "$wf: the failure of $wait_step"

  case_begin "$wf, CI late: the progress line in $wait_step, then the check runs in $checks_step as in one step (#4617)"
  new_repo
  ci in_progress '[["fmt",null],["ran: cargo fmt",null]]'
  echo 1000 > "$STUB/clock"
  checks checks ACCEPTANCE_CI_WAIT=2
  one=$(same_result)
  echo 1000 > "$STUB/clock"
  : > "$STUB/calls"
  two_steps ACCEPTANCE_CI_WAIT=2
  on_wait
  assert_marker checks_left
  assert_stderr_contains '<<<PROGRESS>>> {"doing":"waiting for CI: cargo fmt, tests","done":0,"total":2}'
  on_run
  assert_exit 0
  assert_no_progress
  assert_eq 1 "$(run_calls | grep -c '^fmt ')" "$wf: fmt runs once"
  assert_eq "$one" "$(same_result)" "$wf: the report after CI came late"

  case_begin "$wf, no CI run: the grace in $wait_step, then everything runs in $checks_step as in one step (#4617)"
  new_repo
  checks checks ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=0
  one=$(same_result)
  : > "$STUB/calls"
  two_steps ACCEPTANCE_CI_WAIT=60 ACCEPTANCE_CI_GRACE=0
  on_wait
  assert_marker checks_left
  assert_eq "" "$(wait_calls)" "$wf: commands of $wait_step"
  on_run
  assert_exit 0
  assert_all_ran
  assert_eq "$one" "$(same_result)" "$wf: the report without a CI run"
done

case_begin "two steps, a bad SPLIT fails the step"
new_repo
checks checks SPLIT=both
assert_exit 1
assert_stderr_contains "SPLIT must be empty, wait or run"
checks device SPLIT=wait
assert_exit 1
assert_stderr_contains "SPLIT is for PART checks only"

# --- what an earlier step passed on the same commit (#4706) ---------------------------------------

# in_step STEP — IN_STEP: the variables the engine gives a script step. run.sh clears them, so the
# other cases keep no pass.
in_step() { IN_STEP=(CONDUCTOR_STEP="$1" CONDUCTOR_WORKFLOW_RUN_ID="01-$1"); }

case_begin "approval-checks, then the acceptance steps on the same commit: nothing runs again, and the counts line names the reused ones (#4706)"
new_repo
ci completed "$FMT_OK"
in_step approval-checks
checks checks "${IN_STEP[@]}"
assert_exit 0
assert_eq "Checks (checks) on ${HEAD_SHA:0:7}: 3 ran here, 0 passed in verify on this commit, 1 taken from CI." \
  "$(field context)" "the counts line without a reused check"
: > "$STUB/calls"
in_step wait-for-acceptance-checks
two_steps "${IN_STEP[@]}"
assert_exit 0
assert_no_run_step
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_eq "Checks (checks) on ${HEAD_SHA:0:7}: 0 ran here, 0 passed in verify on this commit, 3 passed in an earlier step on this commit, 1 taken from CI." \
  "$(field context)" "the counts line with reused checks"
assert_row "cargo clippy -p core" "| passed | \`${HEAD_SHA:0:7}\` | passed in approval-checks on ${HEAD_SHA:0:7}: no warnings |"
assert_row "cargo fmt" 'CI job `Checks` passed it on this commit'

case_begin "a new commit after approval-checks: every check runs again (#4706)"
new_repo "$CONFIG" ""
in_step approval-checks
checks checks "${IN_STEP[@]}"
assert_all_ran
change core/src/lib.rs
: > "$STUB/calls"
in_step acceptance-checks
checks checks "${IN_STEP[@]}"
assert_exit 0
assert_all_ran

case_begin "an earlier step ran a check for fewer changed files: it runs again on the same commit, the others don't (#4706)"
new_repo "$CONFIG" ""
git reset -q --hard main
change data/x.txt
base_moves core/src/other.rs
in_step approval-checks
checks checks "${IN_STEP[@]}"
assert_exit 0
assert_ran '^nextest run .*package\(core\) & '
assert_ran '^fmt '
: > "$STUB/calls"
in_step acceptance-checks
checks checks MERGED_FROM="$FROM" "${IN_STEP[@]}"
assert_exit 0
assert_ran '^nextest run .*package\(core\)$'
assert_not_ran '^fmt '
assert_row "cargo fmt" "passed in approval-checks on ${HEAD_SHA:0:7}"
: > "$STUB/calls"
checks checks MERGED_FROM="$FROM" "${IN_STEP[@]}"
assert_not_ran '^nextest run '
assert_row "cargo nextest -p core" "passed in acceptance-checks on ${HEAD_SHA:0:7}"

case_begin "a device check an earlier step passed leaves nothing for the device part (#4706)"
device_repo "$CONFIG" ""
in_step approval-suites
checks device "${IN_STEP[@]}"
assert_exit 0
assert_ran '^tw-ui'
: > "$STUB/calls"
in_step acceptance-checks
checks checks "${IN_STEP[@]}"
assert_exit 0
assert_no_marker device_checks_left
assert_not_ran '^tw-ui'
assert_row "$DEVICE" "passed in approval-suites on ${HEAD_SHA:0:7}"
: > "$STUB/calls"
checks device "${IN_STEP[@]}"
assert_exit 0
assert_eq "" "$(cat "$STUB/calls")" "commands of the device part"

case_begin "a PR from a fork: an earlier step's passes count, its record and its CI still don't (#4706)"
new_repo
record "$HEAD_SHA" "$NAMES"
echo true > "$STUB/fork"
in_step approval-checks
checks checks "${IN_STEP[@]}"
assert_all_ran
: > "$STUB/calls"
in_step acceptance-checks
two_steps "${IN_STEP[@]}"
on_wait
assert_marker checks_left
on_run
assert_exit 0
assert_eq "" "$(cat "$STUB/calls")" "commands run"
assert_ci_not_read
assert_row "cargo fmt" "passed in approval-checks on ${HEAD_SHA:0:7}"

# --- the tests listed as proof (#4365) ---------------------------------------------------------------

source "$SCRIPTS/lib-criteria-proof.sh" || exit 1

# proof_repo [CI_YML] — new_repo whose core crate has a manifest and the tests one and two, without a
# CI workflow by default; the PR lists both and a test that doesn't exist. The tests are on main, so
# they aren't changed tests, which verify runs again.
proof_repo() {
  new_repo "$CONFIG" "${1-}"
  git checkout -q main
  commit_file "$repo" core/Cargo.toml '[package]
name = "core"' manifest
  commit_file "$repo" core/src/m.rs '#[test]
fn one() {}
#[test]
fn two() {}' tests
  git checkout -q feature
  git merge -q --no-edit main > /dev/null || die "merge failed"
  HEAD_SHA=$(git rev-parse HEAD)
  proof m::one m::two m::three
}
# proof NAME... — the PR's body lists these tests of core/src/m.rs.
proof() {
  local list
  list=$(jq -nc '[{criterion: "it holds", tests: [$ARGS.positional[] | {file: "core/src/m.rs", name: .}]}]' --args "$@")
  printf '\n%s\n' "$(proof_section "$list")" >> "$STUB/body"
}
# state NAME [FIELD] — "<state>: <why>" of a test in the step's output.
state() {
  field "${2:-proof_tests}" | jq -r --arg n "$1" '.[] | select(.name == $n) | "\(.state): \(.why)"'
}
assert_state() { # NAME PREFIX [FIELD]
  local got
  got=$(state "$1" "${3:-proof_tests}")
  case "$got" in "$2"*) ;; *) fail "the state of $1: expected [$2], got [$got]" ;; esac
}

case_begin "a listed Rust test passed when nextest's own list has it, and an ignored one didn't run (#4365)"
proof_repo
machine m::one
checks checks
assert_exit 0
assert_no_markers
assert_state m::one "passed: \`cargo nextest -p core\` passed on this commit"
assert_state m::two "not_run: \`cargo nextest -p core\` leaves it out"
assert_state m::three "missing: the file has no test of that name"
assert_eq 1 "$(ran '^nextest list ')" "listings"
assert_jq '.device_proof_tests == ""'

case_begin "CI's list settles a listed test without a listing here; one that failed there is failed (#4365)"
proof_repo "$CI_YML"
record "$HEAD_SHA" '["cargo fmt","cargo clippy -p core","test targets compile"]'
proof m::one
ci completed "$FMT_OK"
ci_tests $'core m::one\n' ""
machine m::one
checks checks
assert_exit 0
assert_state m::one "passed: CI"
assert_not_ran '^nextest run '
proof_repo "$CI_YML"
ci completed "$FMT_OK"
ci_tests $'core m::one\n' $'core m::two\n'
machine m::one
checks checks
assert_no_markers
assert_state m::two "failed: CI"

case_begin "a listed test the [path_tests] filter leaves out didn't run (#4365)"
proof_repo ""
git checkout -q main
git checkout -q -b data-only
change data/x.txt
machine data::reads
checks checks
assert_exit 0
assert_ran '^nextest list .*package\(core\) & \(test\(/\^data::/\)\)'
assert_state m::one "not_run: \`cargo nextest -p core\` leaves it out"

case_begin "a machine whose tests can't be listed: unclear, never passed (#4365)"
proof_repo
checks checks
assert_exit 0
assert_state m::one "unclear: \`cargo nextest -p core\` passed, but its tests can't be listed"

case_begin "the device part gets the list from the evidence, without gh, and says unclear for Swift (#4365)"
device_repo "$CONFIG" ""
commit_file "$repo" ui/CardTests.swift 'func testCard() {}' tests
HEAD_SHA=$(git rev-parse HEAD)
printf '\n%s\n' "$(proof_section '[{"criterion":"c","tests":[{"file":"ui/CardTests.swift","name":"testCard"}]}]')" >> "$STUB/body"
checks checks
assert_marker device_checks_left
assert_state testCard "not_run: "
evidence=$(field checks_evidence)
: > "$STUB/gh"
checks device EVIDENCE="$evidence"
assert_exit 0
assert_state testCard "unclear: \`$DEVICE\` passed" device_proof_tests
assert_eq "" "$(cat "$STUB/gh")" "gh calls of the device part"

case_begin "no list, or a PR from a fork: no states, and the checks run as before (#4365)"
new_repo "$CONFIG" ""
checks checks
assert_exit 0
assert_jq '.proof_tests == "" and .device_proof_tests == ""'
proof_repo
echo true > "$STUB/fork"
machine m::one
checks checks
assert_exit 0
assert_jq '.proof_tests == ""'
assert_all_ran

case_begin "a conductor without the command, or without --proof-tests: the option is left out, every state unknown (#4365)"
proof_repo
old_conductor
checks checks VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 0
assert_no_markers
assert_stderr_contains "can't be looked up: this conductor is older than 0.44.0"
assert_state m::one "unknown: this conductor is older than 0.44.0"
proof_repo
# Its help doesn't name the option, and it refuses it.
cat > "$STUB/bin/early-conductor" <<S
#!/usr/bin/env bash
case " \$* " in
  *" --help "*) echo "Usage: conductor pipeline acceptance-checks [OPTIONS]"; exit 0 ;;
  *" --proof-tests "*) echo "error: unexpected argument '--proof-tests' found" >&2; exit 2 ;;
esac
exec ${VERIFY_CONFIG_CONDUCTOR:-conductor} "\$@"
S
chmod +x "$STUB/bin/early-conductor"
checks checks VERIFY_CONFIG_CONDUCTOR=early-conductor
assert_exit 0
assert_no_markers
assert_state m::one "unknown: this conductor's"


case_begin "two steps, a Rust test listed as proof with nothing left: the wait step hands over, and builds nothing (#4400)"
proof_repo
record "$HEAD_SHA" "$NAMES"
proof m::one
machine m::one
two_steps
on_wait
assert_exit 0
assert_marker checks_left
assert_context_contains "lists a Rust test as proof"
assert_eq "" "$(wait_calls)" "commands of the wait step"
on_run
assert_exit 0
assert_jq '.proof_tests | fromjson | length > 0'

finish

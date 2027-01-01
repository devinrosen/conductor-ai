#!/usr/bin/env bash
# release-ci-checks.sh, conductor-ai's hook-release-ci (#4368): what CI ran on the release commit
# isn't run again, the rest runs here, a failed check stops the run before the gate, and the release
# PR and the gate say where each check ran. `gh`, `cargo` and the checkout's run.sh are stubs; git,
# lib-pr-checks.sh and ci-check-result.sh are real. Not in the pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

export GH_RETRY_DELAYS=0

BIN=$(scratch_dir)
# gh, driven by files in $STUB_DIR:
#   pr.json          `pr view`; `pr edit` puts the new body there and in edited.md
#   all.json, required.json   `pr checks` without and with --required
#   rules            the contexts the default branch's rules require, one per line
#   jobs.json        the jobs of CI's one run; no_report makes the list of runs fail
#   lists/           the passed-tests artifact (none without the folder)
#   check_run.json   `api repos/o/r/check-runs/ID`, the cancelled check run (the call fails without it)
#   head_check_runs.json  `api repos/o/r/commits/SHA/check-runs?...`, its commit's runs of the name
#                    (lib-pr-checks.sh reads a cancelled check as its newest run, #4775)
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
d="$STUB_DIR"
echo "gh $*" >> "$d/gh_calls"
case "$*" in
  "pr view 90 --repo o/r --json headRefOid,body") cat "$d/pr.json" ;;
  "pr checks 90 --repo o/r --required "*) cat "$d/required.json" ;;
  "pr checks 90 --repo o/r "*) cat "$d/all.json" ;;
  "pr edit 90 --repo o/r --body-file "*)
    cp "$7" "$d/edited.md"
    jq --rawfile b "$7" '.body = $b' "$d/pr.json" > "$d/tmp" && mv "$d/tmp" "$d/pr.json" ;;
  "api repos/o/r/rules/branches/main "*) cat "$d/rules" 2>/dev/null || true ;;
  "api repos/o/r/branches/main/protection/"*) echo "gh: Branch not protected (HTTP 404)" >&2; exit 1 ;;
  "api repos/o/r/actions/runs?head_sha="*)
    [ ! -f "$d/no_report" ] || { echo "gh stub: HTTP 401" >&2; exit 1; }
    echo '{"workflow_runs": [{"id": 5, "workflow_id": 1, "name": "CI", "status": "completed", "html_url": "https://ci/run/5", "run_started_at": "2026-01-01T10:00:00Z"}]}' ;;
  "api --paginate repos/o/r/actions/runs/5/jobs"*) cat "$d/jobs.json" ;;
  "api repos/o/r/actions/runs/5/artifacts"*)
    if [ -d "$d/lists" ]; then echo '{"artifacts": [{"id": 1, "name": "passed-tests", "expired": false}]}'; else echo '{"artifacts": []}'; fi ;;
  "run download 5 -R o/r -n passed-tests -D "*) cp "$d/lists/"* "$9/" ;;
  "api repos/o/r/check-runs/"[0-9]*)
    [ -f "$d/check_run.json" ] || { echo "gh stub: HTTP 404 not found" >&2; exit 1; }
    cat "$d/check_run.json" ;;
  "api repos/o/r/commits/"*"/check-runs?"*)
    [ -f "$d/head_check_runs.json" ] || { echo "gh stub: HTTP 404 not found" >&2; exit 1; }
    cat "$d/head_check_runs.json" ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
# cargo: logs its arguments and any variable of the step it can see. `fails` holds a word of the
# command that fails; no_nextest hides nextest; `nextest list` prints list.json, or fails without it.
cat > "$BIN/cargo" <<'STUB'
#!/usr/bin/env bash
d="$STUB_DIR"
if [ "$*" = "nextest --version" ]; then [ ! -f "$d/no_nextest" ]; exit; fi
echo "cargo $*${HEAD_SHA:+ HEAD_SHA}${PR_NUMBER:+ PR_NUMBER}${VERSION:+ VERSION}${REPO:+ REPO}" >> "$d/local"
if [ "$1 $2" = "nextest list" ]; then
  cat "$d/list.json" 2>/dev/null || { echo "error: could not compile" >&2; exit 101; }
  exit
fi
if [ -f "$d/fails" ]; then case "$*" in *"$(cat "$d/fails")"*) echo "error: it broke" >&2; exit 101 ;; esac; fi
STUB
# uname: `uname -s` prints $STUB_DIR/uname, else Linux, so the cases run as on Linux on any
# machine (#4773); any other call is the real one.
REAL_UNAME=$(command -v uname)
cat > "$BIN/uname" <<STUB
#!/usr/bin/env bash
if [ "\$*" = "-s" ]; then cat "\$STUB_DIR/uname" 2>/dev/null || echo Linux; exit 0; fi
exec "$REAL_UNAME" "\$@"
STUB
chmod +x "$BIN/gh" "$BIN/cargo" "$BIN/uname"

NAMES='cargo build --workspace
cargo clippy -p conductor-base
cargo clippy -p conductor-verify
cargo clippy -p conductor-core
cargo clippy -p conductor-cli
cargo clippy -p conductor-tui
cargo clippy -p conductor-server
cargo fmt
pipeline script tests
pipeline base tests'

# jobs [NAME CONCLUSION] — CI's jobs, one per name in $NAMES, all passed; NAME's `ran:` step and the
# step before it get CONCLUSION, or the `ran:` step is left out for "missing".
jobs() {
  jq -Rn --arg n "${1:-}" --arg c "${2:-}" '{jobs: [inputs | select(. != "") | . as $name
    | (if $name == $n then $c else "success" end) as $end
    | {name: "Job \($name)", status: "completed", html_url: ("https://ci/job/" + ($name | gsub(" "; "-"))),
       steps: ([{name: "run it", conclusion: (if $end == "missing" then "success" else $end end)}]
         + (if $end == "missing" then []
            else [{name: "ran: \($name)", conclusion: (if $end == "failure" then "skipped" else $end end)}] end))}]}' \
    <<< "$NAMES" > "$STUB_DIR/jobs.json"
}

# tests_here BINARY/TEST… — the tests this machine lists, with an ignored one CI never runs.
tests_here() {
  printf '%s\n' "$@" | jq -Rn '[inputs | capture("^(?<b>[^/]+)/(?<n>.*)$")] | group_by(.b)
    | {"rust-suites": (map({key: .[0].b, value: {testcases: (
        (map({key: .n, value: {ignored: false, "filter-match": {status: "matches"}}})
         + [{key: "ignored_one", value: {ignored: true, "filter-match": {status: "matches"}}}]) | from_entries)}}) | from_entries)}' \
    > "$STUB_DIR/list.json"
}
ci_passed() { # BINARY/TEST…
  mkdir -p "$STUB_DIR/lists"
  printf '%s\n' "$@" | sed 's|/| |' > "$STUB_DIR/lists/passed-tests.txt"
  : > "$STUB_DIR/lists/failed-tests.txt"
}

BODY='## Notes

- A change.

<!-- release-pr-only -->
> **Merge with "Rebase and merge".**
<!-- /release-pr-only -->
The end.'

# setup — a release worktree on `release: 0.44.0`, and a CI that ran everything and passed.
setup() {
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  WT=$(scratch_repo)
  mkdir -p "$WT/.conductor/tests"
  cat > "$WT/.conductor/tests/run.sh" <<'STUB'
#!/usr/bin/env bash
echo "run.sh FULL=${PIPELINE_BASE_FULL:-no}${HEAD_SHA:+ HEAD_SHA}${PR_NUMBER:+ PR_NUMBER} ${*:-every file}" >> "$STUB_DIR/local"
STUB
  chmod +x "$WT/.conductor/tests/run.sh"
  commit_file "$WT" src.txt x "feat: something"
  TESTED=$(git -C "$WT" rev-parse HEAD)
  commit_file "$WT" Cargo.toml "version 0.44.0" "release: 0.44.0"
  HEAD=$(git -C "$WT" rev-parse HEAD)
  cd "$WT" || die "cd failed"
  jq -n --arg h "$HEAD" --arg b "$BODY" '{headRefOid: $h, body: $b}' > "$STUB_DIR/pr.json"
  echo '[{"name": "Test", "bucket": "pass", "link": "https://ci/test"}]' > "$STUB_DIR/required.json"
  echo '[{"name": "Test", "bucket": "pass", "link": "https://ci/test"}, {"name": "Pipeline Base", "bucket": "pass", "link": "https://ci/base"}]' > "$STUB_DIR/all.json"
  jobs
  tests_here core/m::one core/m::two cli::it/runs
  ci_passed core/m::one core/m::two cli::it/runs
}
checks() { # [ENV=VAL...]
  : > "$STUB_DIR/local"
  run_script release-ci-checks.sh PATH="$BIN:$PATH" VERSION=0.44.0 RELEASE_BRANCH=release/0.44.0 \
    DEFAULT_BRANCH=main REPO=o/r PR_NUMBER=90 HEAD_SHA="$HEAD" LOCAL_SUITE=false DRY_RUN=false "$@"
  STOP=$(printf '%s\n' "$STDERR" | tail -n 1)
}
# ran_here EXPECTED — the local commands, without the list of tests.
LIST="cargo nextest list --workspace --message-format json"
ran_here() { assert_eq "$1" "$(grep -vxF "$LIST" "$STUB_DIR/local")" "what ran on this machine"; }
assert_stop() { # TEXT…
  local t
  assert_exit 1
  case "$STOP" in "FLOW_STOP: release not merged: "*) ;; *) fail "the last stderr line is not a stop: $STOP" ;; esac
  for t in "$@"; do case "$STOP" in *"$t"*) ;; *) fail "the stop lacks [$t]: $STOP" ;; esac; done
}
assert_not_edited() { [ ! -f "$STUB_DIR/edited.md" ] || fail "the PR was edited: $(cat "$STUB_DIR/edited.md")"; }
DROP_STEPS() {
  assert_stop "merge the fix into release/0.44.0" "git rebase --onto $HEAD~1 $HEAD" "scripts/release/bump.sh 0.44.0" \
    "git push --force-with-lease origin HEAD:release/0.44.0" "--from-step workflow:hook-release-test"
}

# ---------------------------------------------------------------- where each check runs

case_begin "CI ran everything: nothing runs here but the list of tests"
setup
checks
assert_exit 0
assert_eq "$LIST" "$(cat "$STUB_DIR/local")" "local commands"
assert_context_contains "build: CI (Job cargo build --workspace: https://ci/job/cargo-build---workspace)"
assert_context_contains "workspace tests: all 3 in CI (CI: https://ci/run/5)"
assert_context_contains "clippy: CI (Job cargo clippy -p conductor-base: "
assert_context_contains "format: CI (Job cargo fmt: "
assert_context_contains "Pipeline Scripts: CI (Job pipeline script tests: "
assert_context_contains "Pipeline Base: CI (Job pipeline base tests: "
assert_jq '.release_gate_note == .context and (.context | contains("\n") | not)'

case_begin "on macOS the pipeline script tests run here although CI ran them, and on Linux they don't (#4773)"
setup
echo Darwin > "$STUB_DIR/uname"
checks
assert_exit 0
ran_here "run.sh FULL=no every file"
assert_context_contains "Pipeline Scripts: this machine; macOS, CI ran it on Linux only"
assert_context_contains "Pipeline Base: CI (Job pipeline base tests: "
echo Linux > "$STUB_DIR/uname"
checks
assert_exit 0
ran_here ""
assert_context_contains "Pipeline Scripts: CI (Job pipeline script tests: "
echo Darwin > "$STUB_DIR/uname"
checks LOCAL_SUITE=true
assert_exit 0
assert_eq "" "$(cat "$STUB_DIR/local")" "local_suite on macOS: nothing runs here"

case_begin "a skipped or missing ran: step runs that check here, and only that one"
while IFS='|' read -r name label command <&3; do
  for how in skipped missing; do
    setup
    jobs "$name" "$how"
    checks
    assert_exit 0
    ran_here "$command"
    assert_context_contains "$label: this machine; CI "
    assert_context_contains "\`ran: $name\` step"
    assert_eq 1 "$(flow_output | jq -r '.context' | grep -o 'this machine' | wc -l | tr -d ' ')" "checks here ($name $how)"
  done
done 3<<'EOF'
cargo build --workspace|build|cargo build --workspace
cargo clippy -p conductor-tui|clippy|cargo clippy --workspace --all-targets -- -D warnings
cargo fmt|format|cargo fmt --all --check
pipeline script tests|Pipeline Scripts|run.sh FULL=no every file
pipeline base tests|Pipeline Base|run.sh FULL=1 test-pipeline-base.sh
EOF

case_begin "every ran: name the script asks for is a step of ci.yml"
setup
saved="$NAMES"
NAMES=""
asked=0
while :; do
  jobs
  checks
  assert_exit 0
  missing=$(flow_output | jq -r '.context' | grep -oE '`ran: [^`]+`' | sed 's/^`ran: //; s/`$//')
  [ -n "$missing" ] && [ "$asked" -lt 20 ] || break
  while IFS= read -r name; do
    asked=$((asked + 1))
    grep -F "name: \"ran: $name\"" "$REPO_ROOT/.github/workflows/ci.yml" >/dev/null || fail "ci.yml has no step \"ran: $name\""
    NAMES="$NAMES$name"$'\n'
  done <<< "$missing"
done
assert_eq 10 "$asked" "names asked for"
NAMES="$saved"

# ---------------------------------------------------------------- the tests

case_begin "only the tests missing from CI's list run here"
setup
tests_here core/m::one core/m::two core/m::mac cli::it/runs mac::bin/only
checks
assert_exit 0
ran_here "cargo nextest run --workspace -E (binary_id(=core) & (test(=m::mac))) | binary_id(=mac::bin)"
assert_context_contains "workspace tests: 3 of 5 in CI (CI: https://ci/run/5), and the 2 missing from CI's list on this machine"

case_begin "a test in CI's failed list isn't taken as passed"
setup
echo "core m::two" > "$STUB_DIR/lists/failed-tests.txt"
checks
assert_exit 0
ran_here "cargo nextest run --workspace -E (binary_id(=core) & (test(=m::two)))"

case_begin "a test name a filter can't hold runs its whole binary, and the note says so"
setup
tests_here core/m::one "core/case (1)" cli::it/runs
checks
assert_exit 0
ran_here "cargo nextest run --workspace -E binary_id(=core)"
assert_context_contains "the 1 missing from CI's list on this machine with others"

case_begin "without a usable list on either side, every test runs here with the reason"
setup
rm -r "$STUB_DIR/lists"
checks
assert_exit 0
assert_eq "cargo nextest run --workspace" "$(cat "$STUB_DIR/local")" "local commands"
assert_context_contains "workspace tests: this machine, all of them; CI has no list of the passed tests"
setup
echo "<html>" > "$STUB_DIR/lists/passed-tests.txt"
checks
assert_exit 0
ran_here "cargo nextest run --workspace"
assert_context_contains "has a line that is not a test"
setup
rm "$STUB_DIR/list.json"
checks
assert_exit 0
ran_here "cargo nextest run --workspace"
assert_context_contains "this machine's tests could not be listed"
setup
echo '{"rust-suites": {}}' > "$STUB_DIR/list.json"
checks
assert_exit 0
ran_here "cargo nextest run --workspace"
setup
touch "$STUB_DIR/no_nextest"
checks
assert_exit 0
ran_here "cargo test --workspace"
assert_context_contains "cargo nextest isn't installed here"

case_begin "an unreadable report is no evidence: everything runs here, without this step's variables"
setup
touch "$STUB_DIR/no_report"
checks
assert_exit 0
ran_here "cargo build --workspace
cargo nextest run --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
run.sh FULL=no every file
run.sh FULL=1 test-pipeline-base.sh"
assert_context_contains "build: this machine; CI's report could not be read"
assert_stderr_contains "nothing counts as run by CI"

# ---------------------------------------------------------------- failures

case_begin "a failed required check stops with its link and the steps, and runs nothing here"
setup
echo '[{"name": "Test", "bucket": "fail", "link": "https://ci/test"}]' > "$STUB_DIR/required.json"
echo '[{"name": "Test", "bucket": "fail", "link": "https://ci/test"}, {"name": "Lint", "bucket": "pass", "link": "https://ci/lint"}]' > "$STUB_DIR/all.json"
jobs "cargo fmt" skipped
checks
assert_stop "\`Test\` failed (https://ci/test)." "--from-step wait-for-release-checks"
DROP_STEPS
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"
assert_not_edited

case_begin "a failed or cancelled check that isn't required stops too"
for bucket in fail cancel; do
  setup
  jq --arg b "$bucket" 'map(if .name == "Pipeline Base" then .bucket = $b else . end)' "$STUB_DIR/all.json" > "$STUB_DIR/tmp"
  mv "$STUB_DIR/tmp" "$STUB_DIR/all.json"
  checks
  assert_stop "\`Pipeline Base\` $([ "$bucket" = fail ] && echo failed || echo "was cancelled") (https://ci/base)"
  DROP_STEPS
  assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"
  assert_not_edited
done

# cancelled_test [STATUS CONCLUSION] — Test is listed as cancelled (check run 11 of the release
# commit); the commit has a newer run 12 with STATUS and CONCLUSION, or none without them (#4775).
TEST_11="https://github.com/o/r/actions/runs/5/job/11"
TEST_12="https://github.com/o/r/actions/runs/6/job/12"
cancelled_test() {
  local listed
  listed=$(jq -nc --arg l "$TEST_11" '{name: "Test", bucket: "cancel", link: $l}')
  echo "[$listed]" > "$STUB_DIR/required.json"
  echo "[$listed, {\"name\": \"Pipeline Base\", \"bucket\": \"pass\", \"link\": \"https://ci/base\"}]" > "$STUB_DIR/all.json"
  jq -n --arg h "$HEAD" '{id: 11, head_sha: $h}' > "$STUB_DIR/check_run.json"
  jq -n --arg l11 "$TEST_11" --arg l12 "$TEST_12" --arg s "${1:-}" --arg c "${2:-}" '{check_runs: (
    [{id: 11, name: "Test", status: "completed", conclusion: "cancelled", html_url: $l11}]
    + (if $s == "" then [] else [{id: 12, name: "Test", status: $s,
         conclusion: (if $c == "" then null else $c end), html_url: $l12}] end))}' \
    > "$STUB_DIR/head_check_runs.json"
}

case_begin "a check cancelled on the head's older run and passed on its newer one is passed (#4775)"
setup
cancelled_test completed success
checks
assert_exit 0
case "$STDERR" in *"was cancelled"*|*"haven't finished"*) fail "the newer run didn't count: $STDERR" ;; esac
grep -q "check-runs?check_name=Test&" "$STUB_DIR/gh_calls" || fail "the commit's runs weren't read: $(cat "$STUB_DIR/gh_calls")"

case_begin "a check cancelled on the head's older run and pending on its newer one is pending (#4775)"
setup
cancelled_test queued ""
checks
assert_stop "haven't finished" "\`Test\` ($TEST_12)"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"

case_begin "a check whose newest run on the head was cancelled is failed, as today (#4775)"
setup
cancelled_test
checks
assert_stop "\`Test\` was cancelled ($TEST_11)"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"

case_begin "a cancelled check whose runs can't be looked up stays failed, with a note (#4775)"
setup
cancelled_test completed success
rm "$STUB_DIR/check_run.json"
checks
assert_stop "\`Test\` was cancelled ($TEST_11)"
assert_stderr_contains "Note: a cancelled check counts as failed"

case_begin "a crash of newest-check-run.py is reported in the note, and the check stays failed (#4775)"
setup
cancelled_test completed success
echo '{"check_runs": [{"name": "Test"}]}' > "$STUB_DIR/head_check_runs.json"
checks
assert_stop "\`Test\` was cancelled ($TEST_11)"
assert_stderr_contains "newest-check-run resolve failed"

case_begin "a check CI's report calls failed stops, whatever the PR's checks say"
setup
jobs "pipeline script tests" failure
checks
assert_stop "\`pipeline script tests\` failed (https://ci/job/pipeline-script-tests)"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"

case_begin "a required check that hasn't finished, or isn't registered, stops before any local work"
setup
echo '[{"name": "Test", "bucket": "pending", "link": "https://ci/test"}]' > "$STUB_DIR/required.json"
checks
assert_stop "haven't finished" "\`Test\` (https://ci/test)" "--from-step wait-for-release-checks"
setup
printf 'Test\nClippy\n' > "$STUB_DIR/rules"
checks
assert_stop "haven't finished" "\`Clippy\`"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"

case_begin "unreadable checks fail the step, never pass it"
setup
printf '#!/usr/bin/env bash\ncase "$*" in "pr checks "*) echo "HTTP 401" >&2; exit 1 ;; esac\nexec "%s/gh" "$@"\n' "$BIN" > "$STUB_DIR/gh"
chmod +x "$STUB_DIR/gh"
checks PATH="$STUB_DIR:$BIN:$PATH"
assert_exit 1
assert_stderr_contains "could not read all checks"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"

case_begin "a failure on this machine stops with the log and the steps, and the PR isn't edited"
setup
jobs "cargo clippy -p conductor-cli" skipped
echo clippy > "$STUB_DIR/fails"
checks
assert_stop "clippy failed on this machine" "release-ci-checks.log"
DROP_STEPS
assert_stderr_contains "error: it broke"
assert_not_edited

case_begin "another commit in the worktree or on the PR stops"
setup
commit_file "$WT" late.txt x "fix: late"
checks
assert_stop "not at the release PR's head ${HEAD:0:7}"
setup
jq '.headRefOid = "1111111111111111111111111111111111111111"' "$STUB_DIR/pr.json" > "$STUB_DIR/tmp" && mv "$STUB_DIR/tmp" "$STUB_DIR/pr.json"
checks
assert_stop "someone pushed to release/0.44.0"
setup
echo changed > "$WT/src.txt"
checks
assert_stop "uncommitted changes"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"

case_begin "a dry run calls nothing"
setup
checks DRY_RUN=true HEAD_SHA= PR_NUMBER=
assert_exit 0
assert_context_contains "[dry run]"
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"
[ ! -f "$STUB_DIR/gh_calls" ] || fail "gh was called: $(cat "$STUB_DIR/gh_calls")"

# ---------------------------------------------------------------- the release PR

# without_section FILE — the body without the section and the blank line before it.
without_section() {
  awk '{ l[NR] = $0 } $0 == "<!-- release-ci-checks -->" { s = NR } $0 == "<!-- /release-ci-checks -->" { e = NR }
    END { for (i = 1; i <= NR; i++) if (i < s - 1 || i > e) print l[i] }' "$1"
}

case_begin "the PR gets the list in its release-pr-only block, and keeps the rest"
setup
checks
assert_exit 0
new="$STUB_DIR/edited.md"
assert_eq "$BODY" "$(without_section "$new")" "the rest of the description"
block=$(awk '/^<!-- release-pr-only -->/ { p = 1 } p { print } /^<!-- \/release-pr-only -->/ { p = 0 }' "$new")
for want in "for the release commit \`${HEAD:0:7}\`" "- format: CI (Job cargo fmt: https://ci/job/cargo-fmt)" "- workspace tests: all 3 in CI"; do
  case "$block" in *"$want"*) ;; *) fail "the block lacks [$want]: $block" ;; esac
done

case_begin "a second run replaces the list and keeps a person's edits"
jq '.body |= sub("- A change."; "- A better text.")' "$STUB_DIR/pr.json" > "$STUB_DIR/tmp" && mv "$STUB_DIR/tmp" "$STUB_DIR/pr.json"
jobs "cargo fmt" missing
checks
assert_exit 0
assert_eq 1 "$(grep -c -- '<!-- release-ci-checks -->' "$new")" "lists"
grep -F -- "- format: this machine" "$new" >/dev/null || fail "the list wasn't replaced: $(cat "$new")"
assert_eq "${BODY/A change/A better text}" "$(without_section "$new")" "the rest of the description"
rm "$new"
checks
assert_exit 0
assert_not_edited

case_begin "a description without the block gets one"
setup
jq '.body = "Only notes."' "$STUB_DIR/pr.json" > "$STUB_DIR/tmp" && mv "$STUB_DIR/tmp" "$STUB_DIR/pr.json"
checks
assert_exit 0
assert_eq "Only notes.

<!-- release-pr-only -->
<!-- /release-pr-only -->" "$(without_section "$STUB_DIR/edited.md")" "the rest of the description"

case_begin "a description that names a private repo isn't posted"
setup
printf '#!/bin/sh\necho "match: secret"\nexit 1\n' > "$STUB_DIR/refuse"
chmod +x "$STUB_DIR/refuse"
checks CHECK_TEXT_CONDUCTOR="$STUB_DIR/refuse"
assert_exit 1
assert_stderr_contains "names a private registered repo (secret)"
assert_not_edited

# ---------------------------------------------------------------- local_suite

case_begin "local_suite: what CI lacks was run before the push and isn't run again"
setup
touch "$STUB_DIR/no_report"
checks LOCAL_SUITE=true
assert_exit 0
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"
assert_context_contains "build: this machine, before the push, on ${TESTED:0:7} (local_suite)"
assert_context_contains "workspace tests: this machine, before the push, on ${TESTED:0:7} (local_suite)"
setup
checks LOCAL_SUITE=true
assert_exit 0
assert_eq "" "$(cat "$STUB_DIR/local")" "local commands"
assert_context_contains "build: CI ("

case_begin "local_suite: a failed check still stops"
setup
jq 'map(.bucket = "fail")' "$STUB_DIR/all.json" > "$STUB_DIR/tmp" && mv "$STUB_DIR/tmp" "$STUB_DIR/all.json"
checks LOCAL_SUITE=true
assert_stop "\`Pipeline Base\` failed"

cd / || true
finish

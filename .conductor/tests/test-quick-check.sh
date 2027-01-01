#!/usr/bin/env bash
# quick-check.sh (#4367): what the machine checks after a review fix when CI runs the full tests.
# The real `conductor pipeline quick-check` (VERIFY_CONFIG_CONDUCTOR, set by run.sh) over a scratch
# repo in cargo mode with a stub cargo. Which tests are near a file is in Rust
# (conductor-verify's pipeline::verify_run::near). Also approval-mode.sh and after-base-mode.sh, which read the same
# setting.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.44.0 or later"
REAL="$VERIFY_CONFIG_CONDUCTOR"

QUICK='after_review = "quick"
crates = ["core", "cli"]

[path_tests."data/"]
core = "test(/^data::/)"'
CI_YML='name: CI
jobs:
  fmt:
    steps:
      - run: cargo fmt --all --check
      - name: "ran: cargo fmt"
        run: echo ran'

# The stub cargo logs each call but `metadata` to $STUB/calls. fail-<verb> makes `cargo <verb>`
# fail, fail-rerun a nextest call with --retries, and none makes nextest select no test.
write_cargo() {
  mkdir -p "$STUB/bin"
  cat > "$STUB/bin/cargo" <<'S'
#!/usr/bin/env bash
[ "$1" != metadata ] || { echo "stub: no metadata" >&2; exit 1; }
echo "$*" >> "$STUB/calls"
if [ "$1 $2" = "nextest run" ]; then
  case " $* " in *" --retries "*) fail=fail-rerun ;; *) fail=fail-nextest ;; esac
  if [ -f "$STUB/$fail" ]; then
    echo "        FAIL [   0.101s] core m::three"
    echo "     Summary [   0.1s] 3 tests run: 2 passed, 1 failed, 0 skipped"
    exit 100
  fi
  if [ -f "$STUB/none" ]; then
    echo "     Summary [   0.0s] 0 tests run: 0 passed, 3 skipped"
    exit 0
  fi
  echo "     Summary [   0.1s] 3 tests run: 3 passed, 0 skipped"
  exit 0
fi
[ ! -f "$STUB/fail-$1" ] || { echo "error: $1 is broken"; exit 1; }
S
  chmod +x "$STUB/bin/cargo"
}

# new_repo [CONFIG] — crates core and cli on main, the PR's change of core/src/m.rs on feature, and
# that commit as the pushed, reviewed one. cd's into it.
new_repo() {
  STUB=$(scratch_dir)
  export STUB
  write_cargo
  : > "$STUB/calls"
  repo=$(scratch_repo)
  commit_file "$repo" core/src/lib.rs "pub mod m;" init
  commit_file "$repo" cli/src/lib.rs "// cli" cli
  commit_file "$repo" .conductor/verify.toml "${1-$QUICK}" config
  commit_file "$repo" .github/workflows/ci.yml "$CI_YML" ci
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" core/src/m.rs "// the PR" "the PR"
  cd "$repo" || die "cd failed"
  git update-ref refs/remotes/origin/feature HEAD
}
# fix PATH [TEXT] — the review fix: a commit after the reviewed one.
fix() { commit_file "$repo" "$1" "${2:-// fixed}" "fix $1"; }

quick() { run_script quick-check.sh PATH="$STUB/bin:$PATH" FEATURE_BASE_BRANCH=main "$@"; }
ran() { grep -E -- "$1" "$STUB/calls" > /dev/null; }
assert_ran() { ran "$1" || fail "[$1] did not run; calls: $(cat "$STUB/calls")"; }
assert_not_ran() { ! ran "$1" || fail "[$1] ran; calls: $(cat "$STUB/calls")"; }
assert_nothing_ran() { assert_eq "" "$(cat "$STUB/calls")" "cargo calls"; }
# assert_full REASON — no marker, and the reason: iterate-pr runs the full verify.
assert_full() {
  assert_exit 0
  assert_no_markers
  assert_jq '.passed == false and .mode == "full"'
  flow_output | jq -e --arg r "$1" '.reason | contains($r)' > /dev/null \
    || fail "the reason lacks [$1]: $(flow_output | jq -r .reason)"
}

# --- the setting -------------------------------------------------------------------------------

case_begin "without the setting nothing runs here and the full verify follows"
for config in 'crates = ["core", "cli"]' 'after_review = "full"
crates = ["core", "cli"]'; do
  new_repo "$config"
  fix core/src/m.rs
  quick
  assert_full "checks_after_review isn't \"quick\""
  assert_nothing_ran
done

case_begin "a verify.toml the conductor can't read: a warning and the full verify"
new_repo
fix core/src/m.rs
cat > "$STUB/bin/old" <<S
#!/usr/bin/env bash
if [ "\$1 \$2" = "pipeline verify-config" ]; then
  echo '.conductor/verify.toml:1: unknown key \`after_review\`' >&2
  exit 1
fi
exec $REAL "\$@"
S
chmod +x "$STUB/bin/old"
quick VERIFY_CONFIG_CONDUCTOR="$STUB/bin/old"
assert_full "verify.toml can't be read: "
assert_full "unknown key"
assert_stderr_contains "unknown key"
assert_nothing_ran

case_begin "a conductor without the subcommand: a warning and the full verify"
new_repo
fix core/src/m.rs
cat > "$STUB/bin/old" <<S
#!/usr/bin/env bash
if [ "\$1 \$2" = "pipeline quick-check" ]; then
  echo "error: unrecognized subcommand 'quick-check'" >&2
  exit 2
fi
exec $REAL "\$@"
S
chmod +x "$STUB/bin/old"
quick VERIFY_CONFIG_CONDUCTOR="$STUB/bin/old"
assert_full "older than 0.44.0"
assert_stderr_contains "running the full verify"
assert_nothing_ran

# --- what runs ---------------------------------------------------------------------------------

case_begin "a fix in one module: the build, lint and that module's tests"
new_repo
fix core/src/m.rs
quick
assert_exit 0
assert_marker quick_passed
assert_ran '^test --workspace --no-run'
assert_ran '^fmt '
assert_ran '^clippy -p core '
assert_ran '^nextest run .*package\(core\) & \(test\(/\^m::/\)\)$'
assert_not_ran 'package\(cli\)'
assert_not_ran '--retries'
assert_jq ".mode == \"quick\" and .passed and .head == \"$(git rev-parse HEAD)\" and (has(\"tested_sha\") | not)"
assert_jq '[.checks[].name] == ["test targets compile", "cargo fmt", "cargo clippy -p core", "cargo nextest -p core"]'

case_begin "it keeps no verify result: a later verify runs its test stage"
: > "$STUB/calls"
run_script verify.sh PATH="$STUB/bin:$PATH" FEATURE_BASE_BRANCH=main VERIFY_STAGE=test
assert_ran '^nextest run .*package\(core\)$'

case_begin "a module without tests passes"
new_repo
fix core/src/m.rs
touch "$STUB/none"
quick
assert_marker quick_passed
assert_ran '--no-tests=pass'
assert_jq '.checks | any(.name == "cargo nextest -p core" and (.summary | contains("no tests near it")))'

case_begin "a changed test file: its own tests, and the flaky rerun of the changed one"
new_repo
fix core/tests/x.rs '#[test]
fn three() {
}'
quick
assert_marker quick_passed
assert_ran 'package\(core\) & \(binary\(=x\)\)$'
assert_ran '--retries 0'
touch "$STUB/fail-rerun"
quick
assert_exit 0
assert_no_markers
assert_jq '.mode == "quick" and .passed == false and (.checks | any(.name == "flaky tests" and .status == "fail"))'

case_begin "a [path_tests] file: its filter, which must match a test"
new_repo
fix data/x.json '{}'
quick
assert_marker quick_passed
assert_ran '--no-tests=fail.*package\(core\) & \(test\(/\^data::/\)\)$'

case_begin "a fix of documents: nothing runs"
new_repo
fix README.md "# r"
quick
assert_marker quick_passed
assert_nothing_ran
assert_jq '.checks == []'

case_begin "a failing check: no marker, and the checks after it don't run"
new_repo
fix core/src/m.rs
touch "$STUB/fail-clippy"
quick
assert_exit 0
assert_no_markers
assert_jq '.mode == "quick" and .passed == false and (.failures | length) > 0'
assert_not_ran '^nextest '

case_begin "a quick check or its probe stopped by SIGTERM exits 143 with no result, not the full verify (#4767)"
for at in run probe; do
  new_repo
  fix core/src/m.rs
  # A conductor that SIGTERM stops (a shutdown), in `pipeline quick-check` or its --help probe.
  cat > "$STUB/bin/sig" <<S
#!/usr/bin/env bash
if [ "\$1 \$2" = "pipeline quick-check" ]; then
  case "$at \$3" in "run --help") ;; "run "* | "probe --help") kill -TERM \$\$ ;; esac
fi
exec $REAL "\$@"
S
  chmod +x "$STUB/bin/sig"
  quick VERIFY_CONFIG_CONDUCTOR="$STUB/bin/sig"
  assert_exit 143
  assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"
  assert_stdout_not_contains "has_failures"
  assert_stdout_not_contains "suites_failed"
  case "$STDERR" in *"running the full verify"*) fail "$at: the full verify follows: $STDERR" ;; esac
  assert_not_ran '^nextest '
done

# --- what it can't check -----------------------------------------------------------------------

case_begin "a file that names no tests, or can change every test: the full verify"
for path in core/src/lib.rs script.sh Cargo.toml core/src/db/migrations/v2.sql; do
  new_repo
  fix core/src/m.rs
  fix "$path"
  quick
  assert_full "$path: "
  assert_nothing_ran
done

case_begin "a repo with [commands]: the full verify"
new_repo 'after_review = "quick"
[commands]
test = ["true"]'
fix src.c
quick
assert_full "[commands]"

case_begin "a branch whose reviewed commit isn't known, or was rewritten: the full verify"
new_repo
fix core/src/m.rs
git update-ref -d refs/remotes/origin/feature
quick
assert_full "last pushed commit of feature isn't known"
new_repo
other=$(git commit-tree -m other "HEAD^{tree}")
git update-ref refs/remotes/origin/feature "$other"
fix core/src/m.rs
quick
assert_full "isn't a commit HEAD builds on"
assert_nothing_ran

# --- the modes ---------------------------------------------------------------------------------

case_begin "approval-mode and after-base-mode follow the setting"
new_repo
run_script approval-mode.sh PRIOR_CONTEXTS='[{"step":"fix-ci-failures"},{"step":"push"},{"step":"fix-ci-failures"}]'
assert_exit 0
assert_marker ci_at_approval
assert_jq '.ci_fix_rounds == "2"'
run_script after-base-mode.sh
assert_exit 0
assert_marker ci_after_base
assert_jq '.ci_after_base == "true"'
new_repo 'crates = ["core", "cli"]'
run_script approval-mode.sh PRIOR_CONTEXTS='[]'
assert_exit 0
assert_no_markers
assert_jq '.ci_fix_rounds == "0"'
run_script after-base-mode.sh
assert_exit 0
assert_no_markers
assert_jq '.ci_after_base == "false"'

case_begin "approval-mode, after-base-mode and the quick check follow checks_after_review as after_review (#4605)"
new_repo "${QUICK/after_review/checks_after_review}"
case "$(cat .conductor/verify.toml)" in "checks_after_review = \"quick\""*) ;; *) fail "the config: $(cat .conductor/verify.toml)" ;; esac
run_script approval-mode.sh PRIOR_CONTEXTS='[{"step":"fix-ci-failures"}]'
assert_exit 0
assert_marker ci_at_approval
assert_context_contains "checks_after_review is quick"
run_script after-base-mode.sh
assert_exit 0
assert_marker ci_after_base
fix core/src/m.rs
quick
assert_exit 0
assert_jq '.mode == "quick"'
new_repo 'checks_after_review = "full"
crates = ["core", "cli"]'
run_script approval-mode.sh PRIOR_CONTEXTS='[]'
assert_exit 0
assert_no_markers
run_script after-base-mode.sh
assert_exit 0
assert_no_markers

case_begin "the modes on a conductor that can't read the setting: as without it, with a warning"
new_repo
printf '#!/usr/bin/env bash\necho "verify.toml:1: unknown key after_review" >&2\nexit 1\n' > "$STUB/bin/old"
chmod +x "$STUB/bin/old"
for script in approval-mode.sh after-base-mode.sh; do
  run_script "$script" PRIOR_CONTEXTS='[]' VERIFY_CONFIG_CONDUCTOR="$STUB/bin/old"
  assert_exit 0
  assert_no_markers
  assert_stderr_contains "unknown key"
done

case_begin "approval-mode can't count the CI fixes: it fails rather than losing the cap"
new_repo
run_script approval-mode.sh PRIOR_CONTEXTS='{{prior_contexts}}'
assert_exit 1
assert_stderr_contains "PRIOR_CONTEXTS can't be read"

cd / || exit 1
finish

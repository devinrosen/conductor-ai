#!/usr/bin/env bash
# cases.sh — the recorded verify cases (#4114). Sourced by record.sh, which recorded each case's
# output from the shell verify of 0.37 (since removed; it is .conductor/scripts/verify-legacy.sh
# at the v0.38.0 tag) into <case>.json, and by
# test-verify-recorded.sh, which runs the same case through today's verify.sh (the Rust
# `conductor pipeline verify`) and compares. Needs lib.sh (scratch_dir, scratch_repo,
# commit_file) sourced first.
#
# Each case is one scratch repo on branch `feature` off `main`, with a stub `cargo` first on
# PATH whose behaviour comes from files in $REC_STUB_DIR. Cargo mode checks crate `app`
# (dir app/); command mode runs scripts committed in the repo. The cases, in both modes:
#   pass, one failure, several failures, a flaky test, a time limit, a crate without tests.
#
# Normalizing (normalize.jq) removes only the wanted differences listed in pipeline/README.md
# (the verify script's contract): the new `stage` and `stages` fields, every `seconds` value
# and the ` (N s)` times in the context, `load_at_start`, the commit hash of `tested_sha`, the
# order of the checks and of the context's FAIL blocks and PASS names, and the precheck
# checks the build stage adds (`test targets compile`, `pending snapshots`).

# shellcheck disable=SC2034  # read by record.sh and test-verify-recorded.sh
REC_CASES="cargo-pass cargo-one-failure cargo-several-failures cargo-flaky cargo-time-limit cargo-no-tests
cmd-pass cmd-one-failure cmd-several-failures cmd-flaky cmd-time-limit cmd-no-tests"

# rec_stub_setup — make $REC_STUB_DIR with the stub cargo and put it first on PATH.
rec_stub_setup() {
  REC_STUB_DIR=$(scratch_dir)
  export REC_STUB_DIR
  mkdir -p "$REC_STUB_DIR/bin"
  cat > "$REC_STUB_DIR/bin/cargo" <<'STUB'
#!/usr/bin/env bash
case "$1" in
  metadata)
    jq -n --arg root "$PWD" '{workspace_root: $root, packages: [{name: "app", manifest_path: ($root + "/app/Cargo.toml")}]}'
    exit 0
    ;;
  nextest)
    case "$*" in
      *" --retries 0 "*)
        # A rerun of the changed tests (its --retries 0 tells it from the main run, which since
        # #4205 also selects its crate with -E): fail rerun number $(cat flaky_on).
        n=$(( $(cat "$REC_STUB_DIR/rerun_count" 2>/dev/null || echo 0) + 1 ))
        echo "$n" > "$REC_STUB_DIR/rerun_count"
        if [ -f "$REC_STUB_DIR/flaky_on" ] && [ "$(cat "$REC_STUB_DIR/flaky_on")" = "$n" ]; then
          echo "        FAIL [   0.1s] (1/1) app tests::new_test"
          echo "thread 'tests::new_test' panicked at app/src/lib.rs:12:9:"
          echo "assertion \`left == right\` failed"
          exit 100
        fi
        exit 0
        ;;
    esac
    [ -f "$REC_STUB_DIR/nextest_out" ] && cat "$REC_STUB_DIR/nextest_out"
    exit "$(cat "$REC_STUB_DIR/nextest_rc" 2>/dev/null || echo 0)"
    ;;
esac
exit 0
STUB
  chmod +x "$REC_STUB_DIR/bin/cargo"
  PATH="$REC_STUB_DIR/bin:$PATH"
  export PATH
}

REC_CARGO_CONFIG='crates = ["app"]

[features]
app = ["test-helpers"]'

REC_LIB='pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(1, 1), 2);
    }
}'

# _rec_cargo_repo — a cargo-mode repo with app/src/lib.rs on main; cd into it on `feature`.
_rec_cargo_repo() {
  repo=$(scratch_repo)
  commit_file "$repo" app/src/lib.rs "$REC_LIB" init
  commit_file "$repo" .conductor/verify.toml "$REC_CARGO_CONFIG" config
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
}

# _rec_cmd_repo CONFIG — a command-mode repo with CONFIG and src/app.swift on main; cd into it
# on `feature`, where src/app.swift changes.
_rec_cmd_repo() {
  repo=$(scratch_repo)
  commit_file "$repo" src/app.swift "let x = 1" init
  commit_file "$repo" .conductor/verify.toml "$1" config
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
}

# rec_case NAME — set up case NAME: reset the stub, make the repo and its change.
rec_case() {
  rm -f "$REC_STUB_DIR/nextest_out" "$REC_STUB_DIR/nextest_rc" "$REC_STUB_DIR/rerun_count" \
    "$REC_STUB_DIR/flaky_on" "$REC_STUB_DIR/flaky_count"
  case "$1" in
    cargo-pass)
      _rec_cargo_repo
      printf '%s\n' "     LEAK [   0.2s] (2/3) app tests::spawns" \
        "     Summary [   0.5s] 3 tests run: 3 passed (1 leaky), 0 skipped" > "$REC_STUB_DIR/nextest_out"
      commit_file "$repo" app/src/lib.rs "// changed
$REC_LIB" change
      ;;
    cargo-one-failure)
      _rec_cargo_repo
      printf '%s\n' "        FAIL [   0.1s] (1/3) app tests::adds" \
        "thread 'tests::adds' panicked at app/src/lib.rs:11:9:" \
        "assertion \`left == right\` failed" "  left: 1" " right: 2" \
        "     Summary [   0.5s] 3 tests run: 2 passed, 1 failed, 0 skipped" \
        "        FAIL [   0.1s] (1/3) app tests::adds" > "$REC_STUB_DIR/nextest_out"
      echo 100 > "$REC_STUB_DIR/nextest_rc"
      commit_file "$repo" app/src/lib.rs "// changed
$REC_LIB" change
      ;;
    cargo-several-failures)
      _rec_cargo_repo
      printf '%s\n' "        FAIL [   0.1s] (1/4) app tests::adds" \
        "thread 'tests::adds' panicked at app/src/lib.rs:11:9:" \
        "        FAIL [   0.1s] (2/4) app tests::subtracts" \
        "     SIGKILL [   0.3s] (3/4) app tests::crashes" \
        "     LEAK [   0.2s] (4/4) app tests::spawns" \
        "     Summary [   0.5s] 4 tests run: 1 passed (1 leaky), 3 failed, 0 skipped" \
        "        FAIL [   0.1s] (1/4) app tests::adds" \
        "        FAIL [   0.1s] (2/4) app tests::subtracts" > "$REC_STUB_DIR/nextest_out"
      echo 100 > "$REC_STUB_DIR/nextest_rc"
      commit_file "$repo" app/src/lib.rs "// changed
$REC_LIB" change
      ;;
    cargo-flaky)
      _rec_cargo_repo
      printf '%s\n' "     Summary [   0.5s] 2 tests run: 2 passed, 0 skipped" > "$REC_STUB_DIR/nextest_out"
      echo 2 > "$REC_STUB_DIR/flaky_on"
      commit_file "$repo" app/src/lib.rs "${REC_LIB%\}}
    #[test]
    fn new_test() {
        assert_eq!(add(2, 2), 4);
    }
}" change
      ;;
    cargo-time-limit)
      _rec_cargo_repo
      printf '%s\n' "     TIMEOUT [  60.0s] (2/3) app tests::hangs" \
        "     Summary [  60.5s] 3 tests run: 2 passed, 1 timed out, 0 skipped" \
        "     TIMEOUT [  60.0s] (2/3) app tests::hangs" > "$REC_STUB_DIR/nextest_out"
      echo 100 > "$REC_STUB_DIR/nextest_rc"
      commit_file "$repo" app/src/lib.rs "// changed
$REC_LIB" change
      ;;
    cargo-no-tests)
      _rec_cargo_repo
      commit_file "$repo" app/src/lib.rs "pub fn add(a: i32, b: i32) -> i32 { a + b }" change
      ;;
    cmd-pass)
      _rec_cmd_repo '[commands]
build = "sh build.sh"
test = ["sh t1.sh"]
lint = ["sh lint.sh"]'
      commit_file "$repo" build.sh "echo built" scripts
      commit_file "$repo" t1.sh "echo 'Executed 3 tests, with 0 failures'" scripts
      commit_file "$repo" lint.sh "echo 'no lint'" scripts
      commit_file "$repo" src/app.swift "let x = 2" change
      ;;
    cmd-one-failure)
      _rec_cmd_repo '[commands]
build = "sh build.sh"
test = ["sh t1.sh"]
lint = ["sh lint.sh"]'
      commit_file "$repo" build.sh "echo built" scripts
      commit_file "$repo" t1.sh "echo \"Test Case '-[AppTests testSignIn]' failed (0.1 seconds).\"
echo 'error: 1 test failed'
exit 1" scripts
      commit_file "$repo" lint.sh "echo 'no lint'" scripts
      commit_file "$repo" src/app.swift "let x = 2" change
      ;;
    cmd-several-failures)
      _rec_cmd_repo '[commands]
build = "sh build.sh"
test = ["sh t1.sh", "sh t2.sh"]
lint = ["sh lint.sh"]'
      commit_file "$repo" build.sh "echo built" scripts
      commit_file "$repo" t1.sh "echo 'FAILED tests/test_a.py::test_one - AssertionError'
echo 'FAILED tests/test_a.py::test_two - AssertionError'
echo 'error: 2 failed'
exit 1" scripts
      commit_file "$repo" t2.sh "echo 'some output'
echo 'Failure: widget broke'
exit 2" scripts
      commit_file "$repo" lint.sh "echo 'no lint'" scripts
      commit_file "$repo" src/app.swift "let x = 2" change
      ;;
    cmd-flaky)
      _rec_cmd_repo '[commands]
build = "sh build.sh"

[[test_when]]
paths = ["src/**"]
run = "sh flaky.sh"
repeat = 3'
      commit_file "$repo" build.sh "echo built" scripts
      commit_file "$repo" flaky.sh 'n=$(( $(cat "$REC_STUB_DIR/flaky_count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$REC_STUB_DIR/flaky_count"
if [ "$n" -eq 2 ]; then
  echo "✘ Test signIn() failed after 0.1 seconds with 1 issue."
  exit 1
fi
echo "✔ Test signIn() passed"' scripts
      commit_file "$repo" src/app.swift "let x = 2" change
      ;;
    cmd-time-limit)
      _rec_cmd_repo '[commands]
build = "sh build.sh"
test = ["sh slow.sh"]'
      commit_file "$repo" build.sh "echo built" scripts
      commit_file "$repo" slow.sh "echo '     TIMEOUT [  60.0s] (2/3) app tests::hangs'
echo 'error: test run failed'
exit 100" scripts
      commit_file "$repo" src/app.swift "let x = 2" change
      ;;
    cmd-no-tests)
      _rec_cmd_repo '[commands]
test = ["sh none.sh"]'
      commit_file "$repo" none.sh "echo 'running 0 tests'" scripts
      commit_file "$repo" src/app.swift "let x = 2" change
      ;;
    *) die "unknown recorded case $1" ;;
  esac
}

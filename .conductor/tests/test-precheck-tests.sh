#!/usr/bin/env bash
# precheck-tests.sh's command-mode skip (verify.toml [commands], #3625): a command-mode repo skips
# the cargo precheck with a PASS; a repo without [commands], or with a config error, doesn't take
# that path. A cargo stub logs any call, so the cases can tell a skip from a run.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB=$(scratch_dir)
cat > "$STUB/cargo" <<STUB_EOF
#!/usr/bin/env bash
echo "cargo \$*" >> "$STUB/cargo-calls"
STUB_EOF
chmod +x "$STUB/cargo"

# new_repo CONFIG — scratch repo with a committed verify.toml (none when CONFIG is empty) and a
# Rust file, so the changed-file check can't skip the precheck; cd into it.
new_repo() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  rm -f "$STUB/cargo-calls"
  commit_file "$repo" README.md base base
  git branch -q base
  mkdir -p src
  echo 'pub fn f() {}' > src/lib.rs
  if [ -n "$1" ]; then
    mkdir -p .conductor
    printf '%s\n' "$1" > .conductor/verify.toml
  fi
  git add -A
  git commit -q -m change
}
precheck() { run_script precheck-tests.sh PATH="$STUB:$PATH" FEATURE_BASE_BRANCH=base "$@"; }
cargo_calls() { cat "$STUB/cargo-calls" 2>/dev/null; }

case_begin "commands: PASS, exit 0, and no cargo runs"
new_repo '[commands]
test = ["true"]'
precheck
assert_exit 0
assert_context_contains "PASS: command-mode repo"
assert_no_markers
assert_eq "" "$(cargo_calls)" "cargo calls"

case_begin "no [commands]: takes the cargo path, not the command-mode skip"
new_repo '[verify]
crates = ["scratch"]'
precheck
assert_exit 0
assert_stdout_not_contains "command-mode"
assert_stdout_contains "FLOW_OUTPUT"
case "$(cargo_calls)" in *"test --workspace --no-run"*) ;; *) fail "cargo test --no-run didn't run: $(cargo_calls)" ;; esac

case_begin "no verify.toml: takes the cargo path"
new_repo ''
precheck
assert_exit 0
assert_stdout_not_contains "command-mode"
case "$(cargo_calls)" in *"test --workspace --no-run"*) ;; *) fail "cargo test --no-run didn't run: $(cargo_calls)" ;; esac

case_begin "config error: not a failure, and the cargo path runs"
new_repo '[commands]
test = "not-a-list"'
precheck
assert_exit 0
assert_stdout_not_contains "command-mode"
case "$(cargo_calls)" in *"test --workspace --no-run"*) ;; *) fail "cargo test --no-run didn't run: $(cargo_calls)" ;; esac

case_begin "snapshots of a module of tests/all run --test all; a program of its own runs by name"
new_repo '[verify]
crates = ["scratch"]'
mkdir -p cli/tests/all cli/tests/snapshots
touch cli/tests/all/main.rs cli/tests/all/queue_contract.rs cli/tests/own.rs
touch cli/tests/snapshots/queue_contract__a.snap cli/tests/snapshots/own__b.snap
git add -A
git commit -q -m snapshots
precheck
assert_exit 0
calls=$(cargo_calls)
case "$calls" in *"test -p cli --test all"*) ;; *) fail "no --test all run: $calls" ;; esac
case "$calls" in *"test -p cli --test own"*) ;; *) fail "no --test own run: $calls" ;; esac
case "$calls" in *"--test queue_contract"*) fail "ran the merged module as a program: $calls" ;; esac

finish

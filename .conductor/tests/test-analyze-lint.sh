#!/usr/bin/env bash
# analyze-lint.sh: which crates get clippy, the configured pre-build, and the workflow
# validation fallback, with a stub cargo and conductor in scratch repos (#3569).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB_DIR=$(scratch_dir)
export STUB_DIR
mkdir -p "$STUB_DIR/bin"
cat > "$STUB_DIR/bin/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $*" >> "$STUB_DIR/calls"
case "$1" in
  metadata)
    jq -R -s --arg root "$PWD" '{workspace_root: $root, packages: (split("\n") | map(select(. != "") | split(" ") | {name: .[0], manifest_path: (if .[1] == "." then $root + "/Cargo.toml" else $root + "/" + .[1] + "/Cargo.toml" end)}))}' < "$STUB_DIR/crates"
    ;;
  run)
    # the configured conductor command: fails while run_fail exists
    [ -f "$STUB_DIR/run_fail" ] && { echo "run failed"; exit 1; }
    ;;
  check)
    [ -f "$STUB_DIR/check_fail" ] && { echo "error[E0308]: mismatched types"; exit 101; }
    ;;
  clippy)
    [ -f "$STUB_DIR/clippy_fail" ] && { echo "error: clippy stub failure"; exit 1; }
    ;;
esac
exit 0
STUB
cat > "$STUB_DIR/bin/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $*" >> "$STUB_DIR/calls"
[ -f "$STUB_DIR/conductor_fail" ] && { echo "installed conductor failed"; exit 1; }
exit 0
STUB
chmod +x "$STUB_DIR/bin/cargo" "$STUB_DIR/bin/conductor"
export PATH="$STUB_DIR/bin:$PATH"

# new_repo CONFIG — scratch repo on main (a committed config unless CONFIG is NONE),
# then a feature branch; cd's into it.
new_repo() {
  repo=$(scratch_repo)
  rm -f "$STUB_DIR/calls" "$STUB_DIR/run_fail" "$STUB_DIR/clippy_fail" "$STUB_DIR/check_fail" "$STUB_DIR/conductor_fail"
  printf 'alpha crates/alpha\nbeta crates/beta\n' > "$STUB_DIR/crates"
  commit_file "$repo" README.md base init
  [ "$1" = NONE ] || commit_file "$repo" .conductor/verify.toml "$1" config
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
}
lint() { run_script analyze-lint.sh FEATURE_BASE_BRANCH=main; }
has_call() { grep -qxF -- "$1" "$STUB_DIR/calls" 2>/dev/null; }

case_begin "clippy runs only for the crates the diff touches, mapped by directory"
new_repo NONE
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
lint
assert_exit 0
assert_no_markers
has_call "cargo clippy -p beta --all-targets -- -D warnings" || fail "no beta clippy: $(cat "$STUB_DIR/calls")"
if has_call "cargo clippy -p alpha --all-targets -- -D warnings"; then fail "alpha was linted"; fi
has_call "cargo fmt --all --check" || fail "no fmt"

case_begin "no crate changed: workspace clippy"
new_repo NONE
commit_file "$repo" docs/x.md "docs" change
lint
has_call "cargo clippy --workspace --all-targets -- -D warnings" || fail "no workspace clippy: $(cat "$STUB_DIR/calls")"

PATH_CRATES='[path_crates]
"docs/" = ["alpha"]'

case_begin "path_crates: a mapped path plus a crate change adds the mapped crate's clippy"
new_repo "$PATH_CRATES"
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
commit_file "$repo" docs/x.md "docs" change
lint
assert_exit 0
has_call "cargo clippy -p alpha --all-targets -- -D warnings" || fail "no alpha clippy: $(cat "$STUB_DIR/calls")"
has_call "cargo clippy -p beta --all-targets -- -D warnings" || fail "no beta clippy: $(cat "$STUB_DIR/calls")"
if has_call "cargo clippy --workspace --all-targets -- -D warnings"; then fail "workspace clippy ran"; fi

case_begin "path_crates: a mapped-path-only change keeps workspace clippy"
new_repo "$PATH_CRATES"
commit_file "$repo" docs/x.md "docs" change
lint
has_call "cargo clippy --workspace --all-targets -- -D warnings" || fail "no workspace clippy: $(cat "$STUB_DIR/calls")"
if has_call "cargo clippy -p alpha --all-targets -- -D warnings"; then fail "scoped clippy ran"; fi

case_begin "path_crates: no table leaves the scoped crates unchanged"
new_repo NONE
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
commit_file "$repo" docs/x.md "docs" change
lint
has_call "cargo clippy -p beta --all-targets -- -D warnings" || fail "no beta clippy"
if has_call "cargo clippy -p alpha --all-targets -- -D warnings"; then fail "alpha was linted"; fi

case_begin "a clippy failure is has_lint_errors naming the crate"
new_repo NONE
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
touch "$STUB_DIR/clippy_fail"
lint
assert_marker has_lint_errors
assert_context_contains "clippy:beta"

defer_lint() { run_script analyze-lint.sh FEATURE_BASE_BRANCH=main LINT_COMPILE_ERRORS=defer; }

case_begin "defer: clippy failing on code that doesn't compile is left to verify"
new_repo NONE
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
touch "$STUB_DIR/clippy_fail" "$STUB_DIR/check_fail"
defer_lint
assert_exit 0
assert_no_markers
assert_context_contains "does not compile (clippy:beta)"
has_call "cargo check -p beta --all-targets" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "defer: a lint error in code that compiles is still has_lint_errors"
new_repo NONE
commit_file "$repo" docs/x.md "docs" change
touch "$STUB_DIR/clippy_fail"
defer_lint
assert_marker has_lint_errors
has_call "cargo check --workspace --all-targets" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "defer: cargo check gets clippy_args without --no-deps"
new_repo 'clippy_args = ["--all-features", "--no-deps"]'
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
touch "$STUB_DIR/clippy_fail" "$STUB_DIR/check_fail"
defer_lint
assert_no_markers
has_call "cargo check -p beta --all-targets --all-features" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "without defer, code that doesn't compile is has_lint_errors and cargo check doesn't run"
new_repo NONE
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
touch "$STUB_DIR/clippy_fail" "$STUB_DIR/check_fail"
lint
assert_marker has_lint_errors
if grep -q '^cargo check' "$STUB_DIR/calls"; then fail "cargo check ran"; fi

PRE_MISSING='[prebuild]
command = "touch built-marker"
creates = "out/dist"
crates = ["beta"]'
PRE_OK='[prebuild]
command = "mkdir -p out/dist"
creates = "out/dist"
crates = ["beta"]'

CLIPPY_ARGS='clippy_args = ["--all-features"]'

case_begin "clippy_args reach per-crate clippy before the --"
new_repo "$CLIPPY_ARGS"
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
lint
has_call "cargo clippy -p beta --all-targets --all-features -- -D warnings" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "clippy_args reach workspace clippy"
new_repo "$CLIPPY_ARGS"
commit_file "$repo" docs/x.md "docs" change
lint
has_call "cargo clippy --workspace --all-targets --all-features -- -D warnings" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "clippy_args follow the workspace excludes"
new_repo "$CLIPPY_ARGS
$PRE_MISSING"
commit_file "$repo" docs/x.md "docs" change
lint
has_call "cargo clippy --workspace --all-targets --exclude beta --all-features -- -D warnings" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "prebuild runs, and a crate whose output is still missing is skipped"
new_repo "$PRE_MISSING"
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
commit_file "$repo" crates/alpha/src/lib.rs "pub fn a() {}" change
lint
assert_exit 0
assert_no_markers
[ -f built-marker ] || fail "the pre-build did not run"
if has_call "cargo clippy -p beta --all-targets -- -D warnings"; then fail "beta was linted without its pre-build output"; fi
has_call "cargo clippy -p alpha --all-targets -- -D warnings" || fail "alpha not linted"

case_begin "prebuild missing output excludes the crate from workspace clippy"
new_repo "$PRE_MISSING"
commit_file "$repo" docs/x.md "docs" change
lint
has_call "cargo clippy --workspace --all-targets --exclude beta -- -D warnings" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "prebuild that produces its output leaves the crate linted"
new_repo "$PRE_OK"
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
lint
has_call "cargo clippy -p beta --all-targets -- -D warnings" || fail "beta not linted: $(cat "$STUB_DIR/calls")"

case_begin "prebuild is skipped when its output already exists"
new_repo "$PRE_MISSING"
mkdir -p out/dist
commit_file "$repo" docs/x.md "docs" change
lint
[ ! -f built-marker ] || fail "the pre-build ran although its output exists"
has_call "cargo clippy --workspace --all-targets -- -D warnings" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "a changed .wf is validated with the installed conductor"
new_repo NONE
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
lint
assert_exit 0
assert_no_markers
has_call "conductor workflow validate x --path ." || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "a failing installed conductor falls back to the configured command"
new_repo 'conductor = "cargo run -q --bin conductor --"'
touch "$STUB_DIR/conductor_fail"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
lint
assert_no_markers
has_call "cargo run -q --bin conductor -- workflow validate x --path ." || fail "no fallback: $(cat "$STUB_DIR/calls")"

case_begin "no configured command: a failing installed conductor is the failure"
new_repo NONE
touch "$STUB_DIR/conductor_fail"
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
lint
assert_marker has_lint_errors
assert_context_contains "wf:x"

case_begin "a config error is has_lint_errors and runs no checks"
new_repo 'crates = [multi'
commit_file "$repo" crates/beta/src/lib.rs "pub fn b() {}" change
lint
assert_exit 0
assert_marker has_lint_errors
assert_context_contains ".conductor/verify.toml:1"
[ ! -e "$STUB_DIR/calls" ] || fail "something ran: $(cat "$STUB_DIR/calls")"

# --- command mode: [commands] lint replaces clippy and fmt (#3625) ----------------------
# lint-ok / lint-fail log "lint-ok ARGS" to calls; lint-fail prints a lint error and exits 1.
cat > "$STUB_DIR/bin/lint-ok" <<'STUB'
#!/usr/bin/env bash
echo "lint-ok $*" >> "$STUB_DIR/calls"
STUB
cat > "$STUB_DIR/bin/lint-fail" <<'STUB'
#!/usr/bin/env bash
echo "lint-fail $*" >> "$STUB_DIR/calls"
echo "Sources/App.swift:3:1: error: Trailing Whitespace Violation"
exit 2
STUB
chmod +x "$STUB_DIR/bin/lint-ok" "$STUB_DIR/bin/lint-fail"
no_cargo() {
  if grep -q '^cargo ' "$STUB_DIR/calls" 2>/dev/null; then fail "cargo ran: $(cat "$STUB_DIR/calls")"; fi
}

case_begin "commands: each lint command runs, and no clippy, fmt or cargo metadata"
new_repo '[commands]
lint = ["lint-ok format --lint", "lint-ok swiftlint"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
lint
assert_exit 0
assert_no_markers
assert_context_contains "All lint checks passed"
has_call "lint-ok format --lint" || fail "calls: $(cat "$STUB_DIR/calls")"
has_call "lint-ok swiftlint" || fail "calls: $(cat "$STUB_DIR/calls")"
no_cargo

case_begin "commands: a failing lint command is has_lint_errors with its command and excerpt"
new_repo '[commands]
lint = ["lint-ok format --lint", "lint-fail swiftlint --strict"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
lint
assert_exit 0
assert_marker has_lint_errors
assert_context_contains "lint: lint-fail swiftlint --strict"
assert_context_contains "Command: lint-fail swiftlint --strict"
assert_context_contains "Trailing Whitespace Violation"
no_cargo

case_begin "commands: a lint failure is found without calling the build or test command"
new_repo '[commands]
build = "lint-ok build"
test = ["lint-ok test"]
lint = ["lint-fail swiftlint"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
lint
assert_marker has_lint_errors
has_call "lint-fail swiftlint" || fail "calls: $(cat "$STUB_DIR/calls")"
if has_call "lint-ok build"; then fail "the build command ran"; fi
if has_call "lint-ok test"; then fail "the test command ran"; fi
no_cargo

case_begin "commands: a report-only lint command (|| true) passes"
new_repo '[commands]
lint = ["lint-fail swiftlint || true"]'
commit_file "$repo" Sources/App.swift "let x = 1" change
lint
assert_no_markers
has_call "lint-fail swiftlint" || fail "calls: $(cat "$STUB_DIR/calls")"

case_begin "commands: no lint key validates workflows only and says no lint commands are set"
new_repo '[commands]
fix = ["lint-ok fix"]'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
lint
assert_no_markers
assert_context_contains "No lint commands are set"
has_call "conductor workflow validate x --path ." || fail "calls: $(cat "$STUB_DIR/calls")"
if has_call "lint-ok fix"; then fail "a fix command ran"; fi
no_cargo

case_begin "commands: [commands] with clippy_args is a config error"
new_repo 'clippy_args = ["-q"]
[commands]'
commit_file "$repo" Sources/App.swift "let x = 1" change
lint
assert_marker has_lint_errors
assert_context_contains "remove \`clippy_args\`"
[ ! -e "$STUB_DIR/calls" ] || fail "something ran: $(cat "$STUB_DIR/calls")"

finish

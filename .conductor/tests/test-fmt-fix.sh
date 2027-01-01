#!/usr/bin/env bash
# fmt-fix.sh against a scratch one-file crate with the real cargo fmt, and in command mode
# (verify.toml [commands], #3625) against a scratch repo with no crate and stub fixers.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

if ! cargo fmt --version >/dev/null 2>&1; then
  die "rustfmt is required: rustup component add rustfmt"
fi

GOOD='pub fn add(a: i32, b: i32) -> i32 {
    a + b
}'
BAD='pub fn add(a:i32,b:i32)->i32{a+b}'

# new_crate CONTENT — scratch repo with a committed crate and Cargo.lock; cd into it.
new_crate() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  printf '[package]\nname = "scratch"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
  mkdir -p src
  printf '%s\n' "$1" > src/lib.rs
  printf '# lock v1\n' > Cargo.lock
  printf 'target\n' > .gitignore
  git add -A
  git commit -q -m init
}
commits() { git rev-list --count HEAD; }

case_begin "clean code: exit 0, no commit"
new_crate "$GOOD"
before=$(commits)
run_script fmt-fix.sh
assert_exit 0
assert_eq "$before" "$(commits)" "commit count"

case_begin "unformatted code: committed as 'style: cargo fmt'"
new_crate "$BAD"
before=$(commits)
run_script fmt-fix.sh
assert_exit 0
assert_eq "$((before + 1))" "$(commits)" "commit count"
assert_eq "style: cargo fmt" "$(git log -1 --format=%s)" "subject"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "uncommitted tracked change: exit 1, names the file, no commit"
new_crate "$GOOD"
printf '%s\n// edit\n' "$GOOD" > src/lib.rs
before=$(commits)
run_script fmt-fix.sh
assert_exit 1
assert_stderr_contains "src/lib.rs"
assert_eq "$before" "$(commits)" "commit count"
assert_eq " M src/lib.rs" "$(git status --porcelain)" "tree status"

case_begin "lockfile only: committed alone as chore(deps)"
new_crate "$GOOD"
printf '# lock v2\n' > Cargo.lock
before=$(commits)
run_script fmt-fix.sh
assert_exit 0
assert_eq "$((before + 1))" "$(commits)" "commit count"
assert_eq "chore(deps): update lockfiles" "$(git log -1 --format=%s)" "subject"
assert_eq "Cargo.lock" "$(git show --name-only --format= HEAD)" "files in commit"

case_begin "untracked file: warns, is not committed, exit 0"
new_crate "$GOOD"
echo junk > stray.txt
before=$(commits)
run_script fmt-fix.sh
assert_exit 0
assert_stderr_contains "stray.txt"
assert_eq "$before" "$(commits)" "commit count"
assert_eq "?? stray.txt" "$(git status --porcelain)" "tree status"

case_begin "parse error: exit 1"
new_crate "pub fn broken( {"
before=$(commits)
run_script fmt-fix.sh
assert_exit 1
assert_eq "$before" "$(commits)" "commit count"

case_begin "parse error with FMT_FIX_ALLOW_FAILURE=1: exit 0, no commit"
new_crate "pub fn broken( {"
before=$(commits)
run_script fmt-fix.sh FMT_FIX_ALLOW_FAILURE=1
assert_exit 0
assert_stderr_contains "leaving it to verify"
assert_eq "$before" "$(commits)" "commit count"

case_begin "FMT_FIX_ALLOW_FAILURE=1 does not relax the tracked-changes check"
new_crate "$GOOD"
printf '%s\n// edit\n' "$GOOD" > src/lib.rs
run_script fmt-fix.sh FMT_FIX_ALLOW_FAILURE=1
assert_exit 1

# --- command mode (#3625) ---------------------------------------------------------------
# fixer rewrites a.txt; fixer-fail exits 1; cargo logs any call (command mode must make none).
CMD_STUB=$(scratch_dir)
cat > "$CMD_STUB/fixer" <<'STUB'
#!/usr/bin/env bash
printf 'formatted\n' > a.txt
STUB
cat > "$CMD_STUB/fixer-fail" <<'STUB'
#!/usr/bin/env bash
echo "fixer: parse error" >&2
exit 1
STUB
cat > "$CMD_STUB/cargo" <<STUB
#!/usr/bin/env bash
echo "cargo \$*" >> "$CMD_STUB/cargo-calls"
STUB
chmod +x "$CMD_STUB/fixer" "$CMD_STUB/fixer-fail" "$CMD_STUB/cargo"

# new_cmd_repo CONFIG — scratch repo with a committed a.txt and verify.toml; cd into it.
new_cmd_repo() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  rm -f "$CMD_STUB/cargo-calls"
  printf 'unformatted\n' > a.txt
  mkdir -p .conductor
  printf '%s\n' "$1" > .conductor/verify.toml
  git add -A
  git commit -q -m init
}
fmt_cmd() { run_script fmt-fix.sh PATH="$CMD_STUB:$PATH" "$@"; }
no_cargo() { [ ! -e "$CMD_STUB/cargo-calls" ] || fail "cargo ran: $(cat "$CMD_STUB/cargo-calls")"; }

case_begin "commands: a fix command's changes are committed as 'style: format', untracked files left alone"
new_cmd_repo '[commands]
fix = ["fixer"]'
echo junk > stray.txt
before=$(commits)
fmt_cmd
assert_exit 0
assert_eq "$((before + 1))" "$(commits)" "commit count"
assert_eq "style: format" "$(git log -1 --format=%s)" "subject"
assert_eq "a.txt" "$(git show --name-only --format= HEAD)" "files in commit"
assert_eq "?? stray.txt" "$(git status --porcelain)" "tree status"
no_cargo

case_begin "commands: a fix command that changes nothing makes no commit"
new_cmd_repo '[commands]
fix = ["true"]'
before=$(commits)
fmt_cmd
assert_exit 0
assert_eq "$before" "$(commits)" "commit count"
no_cargo

case_begin "commands: a failing fix command exits 1, and 0 under FMT_FIX_ALLOW_FAILURE=1"
new_cmd_repo '[commands]
fix = ["fixer-fail", "fixer"]'
before=$(commits)
fmt_cmd
assert_exit 1
assert_stderr_contains "fixer-fail"
assert_eq "$before" "$(commits)" "commit count"
fmt_cmd FMT_FIX_ALLOW_FAILURE=1
assert_exit 0
assert_stderr_contains "leaving it to verify"
assert_eq "$before" "$(commits)" "commit count with allow-failure"
assert_eq "unformatted" "$(cat a.txt)" "later fix commands don't run"

case_begin "commands: no fix key formats nothing and runs no cargo"
new_cmd_repo '[commands]
lint = ["false"]'
before=$(commits)
fmt_cmd
assert_exit 0
assert_eq "$before" "$(commits)" "commit count"
no_cargo

case_begin "commands: a config error exits 1, and 0 under FMT_FIX_ALLOW_FAILURE=1"
new_cmd_repo 'crates = ["x"]
[commands]
fix = ["fixer"]'
fmt_cmd
assert_exit 1
assert_stderr_contains "[commands] replaces cargo"
fmt_cmd FMT_FIX_ALLOW_FAILURE=1
assert_exit 0
assert_eq "unformatted" "$(cat a.txt)" "nothing formatted"
no_cargo

case_begin "commands: the tracked-changes check still fires"
new_cmd_repo '[commands]
fix = ["fixer"]'
echo edit >> a.txt
fmt_cmd FMT_FIX_ALLOW_FAILURE=1
assert_exit 1
assert_stderr_contains "a.txt"

finish

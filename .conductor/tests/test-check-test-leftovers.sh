#!/usr/bin/env bash
# scripts/check-test-leftovers.sh --scan (#4357) on scratch folders: a clean one passes; a
# database's side files fail with their count, at the top and nested; a leftover in a test's ct-*
# folder names the test (#4431), one outside any still fails; a missing folder or wrong usage exits
# 2, never a pass.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

CHECK="$REPO_ROOT/scripts/check-test-leftovers.sh"

# check ARG... — run the check; set STDOUT (with stderr) and EXIT.
check() {
  STDOUT=$(bash "$CHECK" "$@" 2>&1)
  EXIT=$?
}

case_begin "a folder without side files passes"
DIR=$(scratch_dir)
mkdir -p "$DIR/conductor-test-db-templates"
printf 'x' > "$DIR/conductor-test-db-templates/schema1.db"
printf 'x' > "$DIR/my-wallet"
check --scan "$DIR"
assert_exit 0
assert_eq "test leftovers: 0 -wal and 0 -shm files" "$STDOUT" "output"

case_begin "a pair at the top fails with the count, the size and the paths"
DIR=$(scratch_dir)
printf '%2048s' '' > "$DIR/.tmpAbC123-wal"
printf '%1024s' '' > "$DIR/.tmpAbC123-shm"
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "error: test leftovers: 1 -wal and 1 -shm files (3.0 KB)"
assert_stdout_contains "  .tmpAbC123-wal"
assert_stdout_contains "  .tmpAbC123-shm"
assert_stdout_contains "Test isolation"
assert_stdout_not_contains "more"

case_begin "a nested pair fails"
DIR=$(scratch_dir)
mkdir -p "$DIR/.tmpX/home"
: > "$DIR/.tmpX/home/test.db-wal"
: > "$DIR/.tmpX/home/test.db-shm"
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "1 -wal and 1 -shm files (0 bytes)"
assert_stdout_contains "  .tmpX/home/test.db-wal"

case_begin "a -shm file alone fails"
DIR=$(scratch_dir)
: > "$DIR/test.db-shm"
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "0 -wal and 1 -shm files"

case_begin "only the first 20 paths are listed"
DIR=$(scratch_dir)
i=0
while [ "$i" -lt 23 ]; do
  : > "$DIR/db$i-wal"
  i=$((i + 1))
done
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "23 -wal and 0 -shm files"
assert_stdout_contains "... and 3 more"
assert_eq 20 "$(printf '%s\n' "$STDOUT" | grep -c '^  db')" "listed paths"

case_begin "a leftover in a test's folder fails and names the test"
DIR=$(scratch_dir)
NAME="cli_tests workflow_run_background_accepts_a_worktree_path"
mkdir -p "$DIR/ct-abc/.tmpX"
printf '%s\n' "$NAME" > "$DIR/ct-abc/.conductor-test"
: > "$DIR/ct-abc/.tmpX/conductor.db-wal"
: > "$DIR/ct-abc/.tmpX/conductor.db-shm"
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "error: test leftovers: 1 -wal and 1 -shm files"
assert_stdout_contains "  ct-abc/.tmpX/conductor.db-wal  (test: $NAME)"
assert_stdout_contains "  ct-abc/.tmpX/conductor.db-shm  (test: $NAME)"
assert_stdout_contains "Left by:"
assert_eq 1 "$(printf '%s\n' "$STDOUT" | grep -c -x -F "  $NAME")" "the name under Left by, once"
assert_stdout_not_contains "outside"

case_begin "leftovers of two tests list both names"
DIR=$(scratch_dir)
mkdir -p "$DIR/ct-one/.tmpA" "$DIR/ct-two/home"
printf 'cli_tests first_test\n' > "$DIR/ct-one/.conductor-test"
printf 'conductor_core second_test\n' > "$DIR/ct-two/.conductor-test"
: > "$DIR/ct-one/.tmpA/conductor.db-wal"
: > "$DIR/ct-two/home/test.db-shm"
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "1 -wal and 1 -shm files"
assert_stdout_contains "  ct-one/.tmpA/conductor.db-wal  (test: cli_tests first_test)"
assert_stdout_contains "  ct-two/home/test.db-shm  (test: conductor_core second_test)"
LEFT_BY=$(printf '%s\n' "$STDOUT" | sed -n '/^Left by:$/,/^[^ ]/p')
assert_eq 2 "$(printf '%s\n' "$LEFT_BY" | grep -c -x -e '  cli_tests first_test' -e '  conductor_core second_test')" "both names under Left by"

case_begin "a leftover outside any test's folder still fails"
DIR=$(scratch_dir)
mkdir -p "$DIR/.tmpDqfgcV"
: > "$DIR/.tmpDqfgcV/conductor.db-wal"
: > "$DIR/.tmpDqfgcV/conductor.db-shm"
check --scan "$DIR"
assert_exit 1
assert_stdout_contains "error: test leftovers: 1 -wal and 1 -shm files"
assert_stdout_contains "  .tmpDqfgcV/conductor.db-wal"
assert_stdout_contains "Left by: no test's folder"
assert_stdout_not_contains "(test:"

case_begin "a test's folder with only its name file passes"
DIR=$(scratch_dir)
mkdir -p "$DIR/ct-abc"
printf 'cli_tests a_test\n' > "$DIR/ct-abc/.conductor-test"
check --scan "$DIR"
assert_exit 0
assert_eq "test leftovers: 0 -wal and 0 -shm files" "$STDOUT" "output"

case_begin "a missing folder exits 2"
check --scan "$(scratch_dir)/gone"
assert_exit 2
assert_stdout_contains "no such folder"

case_begin "wrong usage exits 2"
for args in "--scan" "--scan a b" "--runner" "--runner make" "-p" "--other x"; do
  # shellcheck disable=SC2086 # split into arguments
  check $args
  assert_exit 2
  assert_stdout_contains "usage:"
done

finish

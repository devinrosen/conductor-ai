#!/usr/bin/env bash
# scripts/check-test-leftovers.sh --scan (#4357) on scratch folders: a clean one passes; a
# database's side files fail with their count, at the top and nested; a missing folder or wrong
# usage exits 2, never a pass.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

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

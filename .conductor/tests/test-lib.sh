#!/usr/bin/env bash
# lib.sh's die (#3702): it prints to stderr, so a failed `$(scratch_dir)` never yields the FAIL
# message as a path, and from a subshell it stops the whole test file, so no caller goes on with
# an empty path; run.sh still prints and counts the failure.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

RUN_SH="$TESTS_DIR/run.sh"
export LIB_SH="$TESTS_DIR/lib.sh"

# child BODY — write a test file that sources lib.sh and runs BODY; print its path.
child() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  printf '#!/usr/bin/env bash\nset -uo pipefail\n# shellcheck source=/dev/null\nsource "$LIB_SH" || exit 1\n%s\n' "$1" > "$d/test-child.sh"
  echo "$d/test-child.sh"
}

# run_child FILE — run FILE with bash from a new empty dir, CWD; set STDOUT, STDERR and EXIT.
run_child() {
  local errf
  CWD=$(cd "$(scratch_dir)" && pwd)
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(cd "$CWD" && bash "$1" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# assert_cwd_empty — the child created nothing in its working directory (no FAIL* folder, no .git).
assert_cwd_empty() {
  local left
  left=$(cd "$CWD" && find . -mindepth 1 -maxdepth 1)
  [ -z "$left" ] || fail "the child wrote to its working directory: $left"
}

# run_suite FILE — run run.sh on FILE, capturing everything, like test-run-repo.sh's run_repo.
run_suite() {
  STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" "$1" 2>&1)
  EXIT=$?
}

case_begin "die prints its FAIL line to stderr, not stdout"
run_child "$(child 'CASE_NAME=c
die boom')"
assert_exit 1
assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "FAIL  c: boom"

case_begin "with TEST_TMP removed, x=\$(scratch_dir) stops the file before it uses x"
run_child "$(child 'case_begin c
rm -rf "$TEST_TMP"
x=$(scratch_dir)
echo "after [$x]"
mkdir -p "$x/sub"
finish')"
assert_exit 1
assert_stdout_not_contains "after"
assert_stderr_contains "FAIL  c: mktemp failed"
assert_cwd_empty

case_begin "with the abort ignored, x=\$(scratch_dir) is empty, not the FAIL message"
run_child "$(child "trap '' USR1
case_begin c
rm -rf \"\$TEST_TMP\"
x=\$(scratch_dir)
printf 'x=[%s]\\n' \"\$x\"")"
assert_eq "x=[]" "$STDOUT" "stdout"
assert_stdout_not_contains "FAIL"
assert_stderr_contains "FAIL  c: mktemp failed"
assert_cwd_empty

case_begin "\$(scratch_repo) with TEST_TMP removed runs no git in the working directory"
run_child "$(child 'case_begin c
rm -rf "$TEST_TMP"
r=$(scratch_repo)
echo "after [$r]"
finish')"
assert_exit 1
assert_stdout_not_contains "after"
assert_stderr_contains "FAIL  c: mktemp failed"
assert_cwd_empty

case_begin "a die nested in a wrapper's subshells stops the file too"
run_child "$(child 'case_begin c
rm -rf "$TEST_TMP"
wrap() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$d/x"
  echo "$d"
}
r=$(wrap)
echo "after [$r]"
mkdir -p "$r/sub"
finish')"
assert_exit 1
assert_stdout_not_contains "after"
assert_stderr_contains "FAIL  c: mktemp failed"
assert_cwd_empty

case_begin "run.sh prints and counts a die from the main shell"
run_suite "$(child 'case_begin c
die boom')"
assert_exit_nonzero
assert_stdout_contains "FAIL  c: boom"
assert_stdout_contains "failed: 1"
assert_stdout_not_contains "without reporting a failed case"

case_begin "run.sh prints and counts a die from \$(scratch_dir)"
run_suite "$(child 'case_begin c
rm -rf "$TEST_TMP"
x=$(scratch_dir)
echo "after [$x]"
finish')"
assert_exit_nonzero
assert_stdout_contains "FAIL  c: mktemp failed"
assert_stdout_contains "failed: 1"
assert_stdout_not_contains "after"
assert_stdout_not_contains "without reporting a failed case"
assert_stdout_not_contains "temp leak"

finish

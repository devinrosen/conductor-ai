#!/usr/bin/env bash
# scripts/check-script-size.sh (#4426) on made-up folders: 200 lines of code pass and 201 fail;
# blank and comment lines don't count; a listed script passes at its limit and fails one line
# above it; a listed script at 200 or less, or one that is gone, fails with the message to take
# it off the list; other files are ignored; a malformed list exits 2. Then the real repo, which
# must pass in under 5 seconds.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

CHECK="$REPO_ROOT/scripts/check-script-size.sh"

# check ARG... — run the check; set STDOUT (with stderr) and EXIT.
check() {
  STDOUT=$(bash "$CHECK" "$@" 2>&1)
  EXIT=$?
}

# write_script FILE N [EXTRA] — a bash script with N lines of code, plus EXTRA (default 0) each
# of blank, whitespace-only, comment and indented comment lines, and a shebang.
write_script() {
  local file=$1 n=$2 extra=${3:-0} i=0
  {
    echo '#!/usr/bin/env bash'
    while [ "$i" -lt "$n" ]; do
      echo "echo line $i"
      i=$((i + 1))
    done
    i=0
    while [ "$i" -lt "$extra" ]; do
      echo ''
      printf '   \t \n'
      echo "# a comment $i"
      echo "    # an indented comment $i"
      i=$((i + 1))
    done
  } > "$file"
}

# new_case — a fresh scripts folder in $DIR and an empty list at $LIST.
new_case() {
  local base
  base=$(scratch_dir)
  need_path "$base" "new_case: base"
  mkdir -p "$base/scripts"
  DIR="$base/scripts"
  LIST="$base/limits.txt"
  printf '# a header\n\n' > "$LIST"
}

case_begin "200 lines of code pass and 201 fail with the file, its size and the rule"
new_case
write_script "$DIR/ok.sh" 200
check "$DIR" "$LIST"
assert_exit 0
assert_eq "1 bash scripts, 0 listed, all within their limits" "$STDOUT" "output"
write_script "$DIR/long.sh" 201
check "$DIR" "$LIST"
assert_exit 1
assert_stdout_contains "long.sh: 201 lines of code, over the limit of 200"
assert_stdout_contains "pipeline/README.md#which-language-a-piece-belongs-in"
assert_stdout_not_contains "ok.sh"

case_begin "blank, whitespace-only and comment lines don't count"
new_case
write_script "$DIR/ok.sh" 200 50
check "$DIR" "$LIST"
assert_exit 0
write_script "$DIR/ok.sh" 201 50
check "$DIR" "$LIST"
assert_exit 1
assert_stdout_contains "ok.sh: 201 lines of code"

case_begin "a listed script passes at its limit and fails one line above it"
new_case
echo "big.sh 250" >> "$LIST"
write_script "$DIR/big.sh" 250 10
check "$DIR" "$LIST"
assert_exit 0
assert_eq "1 bash scripts, 1 listed, all within their limits" "$STDOUT" "output"
write_script "$DIR/big.sh" 251 10
check "$DIR" "$LIST"
assert_exit 1
assert_stdout_contains "big.sh: 251 lines of code, over its listed limit of 250"
assert_stdout_contains "never raised"

case_begin "a listed script at 200 or less fails with the message to take it off the list"
new_case
echo "big.sh 250" >> "$LIST"
write_script "$DIR/big.sh" 200
check "$DIR" "$LIST"
assert_exit 1
assert_stdout_contains "big.sh: 200 lines of code, 200 or less: take it off the list in scripts/script-size-limits.txt."

case_begin "a listed script that is gone fails"
new_case
echo "gone.sh 300" >> "$LIST"
write_script "$DIR/ok.sh" 10
check "$DIR" "$LIST"
assert_exit 1
assert_stdout_contains "gone.sh is on the list in scripts/script-size-limits.txt but doesn't exist: take it off the list."

case_begin "every violation is reported, not only the first"
new_case
echo "gone.sh 300" >> "$LIST"
write_script "$DIR/a.sh" 201
write_script "$DIR/b.sh" 202
check "$DIR" "$LIST"
assert_exit 1
assert_stdout_contains "a.sh: 201"
assert_stdout_contains "b.sh: 202"
assert_stdout_contains "gone.sh is on the list"

case_begin "files that aren't .sh are ignored"
new_case
write_script "$DIR/tool.py" 500
write_script "$DIR/notes.txt" 500
mkdir -p "$DIR/sub"
write_script "$DIR/sub/deep.sh" 500
check "$DIR" "$LIST"
assert_exit 0
assert_eq "0 bash scripts, 0 listed, all within their limits" "$STDOUT" "output"

case_begin "a malformed list, a missing folder or list and wrong usage exit 2"
new_case
write_script "$DIR/ok.sh" 10
echo "ok.sh" >> "$LIST"
check "$DIR" "$LIST"
assert_exit 2
assert_stdout_contains "line 3"
new_case
echo "ok.sh many" >> "$LIST"
check "$DIR" "$LIST"
assert_exit 2
new_case
echo "sub/ok.sh 300" >> "$LIST"
check "$DIR" "$LIST"
assert_exit 2
new_case
check "$DIR/missing" "$LIST"
assert_exit 2
check "$DIR" "$DIR/missing.txt"
assert_exit 2
check "$DIR" "$LIST" extra
assert_exit 2

case_begin "the check passes on this repo in under 5 seconds"
start=$(date +%s)
check
end=$(date +%s)
assert_exit 0
assert_stdout_contains "all within their limits"
if [ $((end - start)) -ge 5 ]; then
  fail "the check took $((end - start)) seconds"
fi

finish

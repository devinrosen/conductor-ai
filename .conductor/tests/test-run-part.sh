#!/usr/bin/env bash
# run.sh --part I/N (#4772): the files it would run are dealt into N parts one at a time in start
# order (SLOW_FIRST first, then file order), so each file is in exactly one part, the slow files
# are spread over the parts, and the deal is the same at any -j.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

RUN_SH="$TESTS_DIR/run.sh"
# Four names of run.sh's SLOW_FIRST, and six others.
SLOW="test-verify.sh test-submit-review.sh test-smoke-workflows.sh test-release-finish.sh"
PLAIN="test-a.sh test-b.sh test-c.sh test-d.sh test-e.sh test-f.sh"

# make_repo — a scratch repo whose .conductor/tests holds the SLOW and PLAIN files, each printing
# one PASS line; print its path.
make_repo() {
  local d f
  d=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$d/.conductor/tests"
  for f in $SLOW $PLAIN; do
    printf '#!/usr/bin/env bash\necho "PASS  %s"\n' "$f" > "$d/.conductor/tests/$f"
  done
  echo "$d"
}

# run_repo ARGS... — run run.sh capturing everything, so nested PASS/FAIL lines never reach our own output.
run_repo() {
  STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" "$@" 2>&1)
  EXIT=$?
}

# ran — the files of the last run, one per line, in the order it printed them.
ran() {
  printf '%s\n' "$STDOUT" | sed -n 's/^== //p'
}

# sorted WORDS... — the words one per line, sorted, duplicates kept.
sorted() {
  printf '%s\n' "$@" | LC_ALL=C sort
}

# slow_in LIST — how many SLOW files LIST (one per line) holds.
slow_in() {
  local f n=0
  for f in $SLOW; do
    printf '%s\n' "$1" | grep -qxF "$f" && n=$((n + 1))
  done
  echo "$n"
}

# parts N ARGS... — run parts 1/N to N/N with ARGS; each must pass. Set GOT to every file they
# ran, sorted with duplicates kept, and COUNTS to how many SLOW files each part ran.
parts() {
  local n=$1 i lists=""
  shift
  COUNTS=""
  i=1
  while [ "$i" -le "$n" ]; do
    run_repo --repo "$repo" --part "$i/$n" "$@"
    [ "$EXIT" -eq 0 ] || fail "--part $i/$n exited $EXIT: $STDOUT"
    lists="$lists$(ran)"$'\n'
    COUNTS="$COUNTS $(slow_in "$(ran)")"
    i=$((i + 1))
  done
  GOT=$(printf '%s' "$lists" | sed '/^$/d' | LC_ALL=C sort)
}

repo=$(make_repo)
# shellcheck disable=SC2086
all=$(sorted $SLOW $PLAIN)

case_begin "--part 1/1 runs every file"
run_repo --repo "$repo" --part 1/1
assert_exit 0
assert_eq "$all" "$(ran | LC_ALL=C sort)" "files of 1/1"
assert_stdout_contains "part 1/1: 10 of 10 test files"
assert_stdout_contains "passed: 10, failed: 0"

case_begin "--part 1/2 and 2/2 together hold every file exactly once"
parts 2
assert_eq "$all" "$GOT" "files of 1/2 and 2/2"

case_begin "--part 1/3, 2/3 and 3/3 together hold every file exactly once"
parts 3
assert_eq "$all" "$GOT" "files of 1/3 to 3/3"

case_begin "the SLOW_FIRST files are spread over the parts"
for n in 2 3; do
  parts "$n"
  # shellcheck disable=SC2086
  set -- $COUNTS
  min=$1 max=$1
  for c in "$@"; do
    [ "$c" -lt "$min" ] && min=$c
    [ "$c" -gt "$max" ] && max=$c
  done
  [ $((max - min)) -le 1 ] || fail "the slow files of $n parts are not spread:$COUNTS"
  [ "$min" -ge 1 ] || fail "a part of $n has no slow file:$COUNTS"
done

case_begin "a part holds the same files at -j 1 and -j 3"
for p in 1/2 2/2 2/3; do
  run_repo --repo "$repo" -j 1 --part "$p"
  assert_exit 0
  one=$(ran)
  run_repo --repo "$repo" --part "$p" -j 3
  assert_exit 0
  assert_eq "$one" "$(ran)" "files of $p at -j 1 and -j 3"
done

case_begin "with named files, the parts split exactly those files"
named="test-a.sh test-verify.sh test-c.sh test-release-finish.sh test-f.sh"
# shellcheck disable=SC2086
parts 2 $named
# shellcheck disable=SC2086
assert_eq "$(sorted $named)" "$GOT" "named files of 1/2 and 2/2"
# shellcheck disable=SC2086
run_repo --repo "$repo" --part 1/2 $named
assert_stdout_contains "part 1/2: 3 of 5 test files"

case_begin "an empty part runs nothing and passes"
run_repo --repo "$repo" --part 3/3 test-a.sh test-b.sh
assert_exit 0
assert_eq "" "$(ran)" "files of an empty part"
assert_stdout_contains "part 3/3: 0 of 2 test files"
assert_stdout_contains "passed: 0, failed: 0"

case_begin "without --part the run is whole, as before"
run_repo --repo "$repo"
assert_exit 0
assert_eq "$all" "$(ran | LC_ALL=C sort)" "files without --part"
printf '%s\n' "$STDOUT" | grep -q '^part ' && fail "a run without --part printed a part line: $STDOUT"
assert_stdout_contains "passed: 10, failed: 0"

case_begin "a wrong --part exits 2 with the usage line"
for bad in 0/2 3/2 x 1/0 /2 1/ 1/2/3 01/2 -1/2; do
  run_repo --repo "$repo" --part "$bad"
  [ "$EXIT" -eq 2 ] || fail "run.sh --part $bad exited $EXIT, want 2"
  case "$STDOUT" in *"usage: run.sh"*) ;; *) fail "run.sh --part $bad printed no usage: $STDOUT" ;; esac
  case "$STDOUT" in *"== "*) fail "run.sh --part $bad ran a file: $STDOUT" ;; esac
done
run_repo --repo "$repo" --part
assert_exit 2
assert_stdout_contains "usage: run.sh"

finish

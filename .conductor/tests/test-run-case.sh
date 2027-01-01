#!/usr/bin/env bash
# run.sh --case TEXT (#4784): only the cases whose name contains TEXT, as plain text, run; lib.sh
# skips the others with a DEBUG trap, keeping their definitions and assignments and ending their
# loops. A file without a match prints nothing, there is no passed/failed line, and the run ends with
# the `ran …` line, plus a hint when a case failed. Exit 2 on no match or with --part. Also run.sh's
# library rule: a test file that loads a library without `|| exit 1` fails, and a repo test warns.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

RUN_SH="$TESTS_DIR/run.sh"
LIB_SH="$TESTS_DIR/lib.sh"
RAN_TAIL='; the other cases were skipped'
HINT='a case can depend on an earlier one: run the whole file before you trust this failure'

# new_repo — a scratch repo with an empty .conductor/tests; print its path.
new_repo() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  need_path "$d" "new_repo: repo"
  mkdir -p "$d/.conductor/tests"
  echo "$d"
}

# add_test REPO NAME BODY — write REPO/.conductor/tests/NAME: it loads the real lib.sh, runs BODY
# and finishes.
add_test() {
  printf '#!/usr/bin/env bash\nset -uo pipefail\n# shellcheck source=/dev/null\nsource %q || exit 1\n%s\nfinish\n' \
    "$LIB_SH" "$3" > "$1/.conductor/tests/$2"
}

# run_repo ARGS... — run run.sh; set STDOUT, STDERR and EXIT, so nested PASS/FAIL lines never reach
# our own output.
run_repo() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# assert_no_count_line — the run printed no `passed: N, failed: M` line.
assert_no_count_line() {
  if printf '%s\n' "$STDOUT" | grep -E '^passed: [0-9]+, failed: [0-9]+$' >/dev/null; then
    fail "a --case run printed a passed/failed line: $STDOUT"
  fi
}

# last_lines N — the last N lines of STDOUT.
last_lines() { printf '%s\n' "$STDOUT" | tail -n "$1"; }

PASSING=$(new_repo)
add_test "$PASSING" test-one.sh 'case_begin "one"
case_begin "two"
case_begin "three"'
add_test "$PASSING" test-a.sh 'case_begin "a1 MATCH"
case_begin "a2 MATCH"
case_begin "a3"'
add_test "$PASSING" test-b.sh 'case_begin "b1"
case_begin "b2 MATCH"'
add_test "$PASSING" test-c.sh 'case_begin "c1"
case_begin "c2"'

case_begin "one match: only that case runs, and the ran line ends the output"
run_repo --repo "$PASSING" --case two test-one.sh
assert_exit 0
assert_eq "== test-one.sh
PASS  two
ran 1 case matching \"two\"$RAN_TAIL" "$STDOUT" "output"
assert_no_count_line

case_begin "several matches in two files: both run, and a file without a match prints nothing"
run_repo --repo "$PASSING" --case MATCH test-a.sh test-b.sh test-c.sh
assert_exit 0
assert_eq "== test-a.sh
PASS  a1 MATCH
PASS  a2 MATCH
== test-b.sh
PASS  b2 MATCH
ran 3 cases matching \"MATCH\"$RAN_TAIL" "$STDOUT" "output"
assert_stdout_not_contains "== test-c.sh"
assert_no_count_line

case_begin "with no file named, --case looks in every file"
run_repo --repo "$PASSING" --case MATCH
assert_exit 0
assert_stdout_contains "PASS  a1 MATCH"
assert_stdout_contains "PASS  b2 MATCH"
assert_stdout_not_contains "== test-one.sh"
assert_stdout_not_contains "== test-c.sh"
assert_eq "ran 3 cases matching \"MATCH\"$RAN_TAIL" "$(last_lines 1)" "last line"

case_begin "no match: exit 2 with no case matches"
run_repo --repo "$PASSING" --case zzz
assert_exit 2
assert_stderr_contains 'no case matches "zzz"'
assert_eq "" "$STDOUT" "stdout"

case_begin "--case with --part: exit 2, in either order"
run_repo --repo "$PASSING" --case two --part 1/2
assert_exit 2
assert_stderr_contains "error: --case can't be used with --part"
assert_stdout_not_contains "== "
run_repo --repo "$PASSING" --part 1/2 --case two
assert_exit 2
assert_stderr_contains "error: --case can't be used with --part"

case_begin "--case without TEXT or with an empty TEXT: exit 2 with the usage line"
run_repo --repo "$PASSING" --case
assert_exit 2
assert_stderr_contains "usage: run.sh [--repo DIR] [-j N] [--part I/N] [--case TEXT] [test files]"
run_repo --repo "$PASSING" --case "" test-one.sh
assert_exit 2
assert_stderr_contains "usage: run.sh"

case_begin "a failing case: exit 1, then the ran line and the hint as the very last line"
FAILING=$(new_repo)
add_test "$FAILING" test-fail.sh 'case_begin "ok case"
case_begin "bad case"
fail "boom"
case_begin "other"
fail "not run"'
run_repo --repo "$FAILING" --case case
assert_exit 1
assert_eq "== test-fail.sh
PASS  ok case
FAIL  bad case
      boom
ran 2 cases matching \"case\"$RAN_TAIL
$HINT" "$STDOUT" "output"
assert_eq "ran 2 cases matching \"case\"$RAN_TAIL
$HINT" "$(last_lines 2)" "last two lines"
assert_no_count_line
assert_stdout_not_contains "not run"

case_begin "a matching case that dies without a FAIL line counts as a failure, with the hint"
add_test "$FAILING" test-die.sh 'case_begin "dies here"
echo "${not_set_anywhere}"'
run_repo --repo "$FAILING" --case "dies here"
assert_exit 1
assert_stdout_contains "FAIL  test-die.sh: exited"
assert_eq "$HINT" "$(last_lines 1)" "last line"

case_begin "a file that exits non-zero before any case matched is reported, not skipped"
EARLY=$(new_repo)
add_test "$EARLY" test-early.sh 'echo "setup broke" >&2
exit 3
case_begin "never reached"'
run_repo --repo "$EARLY" --case "never reached"
assert_stdout_contains "== test-early.sh"
assert_stdout_contains "FAIL  test-early.sh: exited 3"
assert_exit 1

case_begin "TEXT is plain text, not a pattern"
PLAIN=$(new_repo)
add_test "$PLAIN" test-plain.sh 'case_begin "a*b"
case_begin "axxb"
case_begin "[ab]"
case_begin "a"'
run_repo --repo "$PLAIN" --case 'a*b'
assert_exit 0
assert_eq "== test-plain.sh
PASS  a*b
ran 1 case matching \"a*b\"$RAN_TAIL" "$STDOUT" "output of a*b"
run_repo --repo "$PLAIN" --case '[ab]'
assert_exit 0
assert_eq "== test-plain.sh
PASS  [ab]
ran 1 case matching \"[ab]\"$RAN_TAIL" "$STDOUT" "output of [ab]"

case_begin "a skipped case keeps its functions and assignments and runs none of its commands"
DEFS=$(new_repo)
add_test "$DEFS" test-defs.sh 'case_begin "makes things"
echo "SKIPPED COMMAND RAN"
helper() { echo helped; }
value=$(echo kept) other="two words"
export EXPORTED="exported value"
A=1 echo "SKIPPED PREFIXED COMMAND RAN"
( echo "SKIPPED SUBSHELL RAN" )
if true; then echo "SKIPPED IF RAN"; fi
case "x" in x) echo "SKIPPED CASE RAN" ;; esac
case_begin "uses things"
assert_eq helped "$(helper)" "helper"
assert_eq kept "$value" "value"
assert_eq "two words" "$other" "other"
assert_eq "exported value" "$EXPORTED" "EXPORTED"'
run_repo --repo "$DEFS" --case "uses things"
assert_exit 0
assert_eq "== test-defs.sh
PASS  uses things
ran 1 case matching \"uses things\"$RAN_TAIL" "$STDOUT" "output"
assert_stdout_not_contains "SKIPPED"

case_begin "a case in a for loop or in a wrapper function is found"
WRAP=$(new_repo)
add_test "$WRAP" test-wrap.sh 'start() { case_begin "$1"; STARTED=$1; }
case_begin "first"
for w in one two; do
  case_begin "loop $w"
  echo "loop body $w"
done
start "wrapped"
assert_eq wrapped "$STARTED" "STARTED"'
run_repo --repo "$WRAP" --case "loop two"
assert_exit 0
assert_stdout_contains "PASS  loop two"
assert_stdout_contains "loop body two"
assert_stdout_not_contains "loop body one"
run_repo --repo "$WRAP" --case wrapped
assert_exit 0
assert_stdout_contains "PASS  wrapped"

case_begin "the loops of a skipped case end, nested ones too"
LOOPS=$(new_repo)
add_test "$LOOPS" test-loops.sh 'case_begin "has loops"
n=0
while [ "$n" -lt 3 ]; do n=$((n + 1)); done
while IFS= read -r l; do echo "read $l"; done < <(printf "a\nb\n")
i=0
while :; do
  j=0
  while [ "$j" -lt 2 ]; do
    j=$((j + 1))
  done
  i=$((i + 1))
  [ "$i" -lt 2 ] || break
done
until [ "$n" -ge 6 ]; do n=$((n + 1)); done
while [ "$n" -lt 9 ]; do n=$((n + 1)); echo "one-line loop"; done
case_begin "after the loops"
echo "reached"'
out=$(scratch_dir)/out
env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" --repo "$LOOPS" --case "after the loops" >"$out" 2>&1 &
pid=$!
t=0
while kill -0 "$pid" 2>/dev/null && [ "$t" -lt 300 ]; do
  sleep 0.1
  t=$((t + 1))
done
if kill -0 "$pid" 2>/dev/null; then
  kill -TERM "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
  fail "a loop in a skipped case didn't end within 30 s: $(cat "$out")"
else
  wait "$pid"
  EXIT=$?
  STDOUT=$(cat "$out")
  assert_exit 0
  assert_stdout_contains "reached"
  assert_stdout_contains "PASS  after the loops"
  assert_stdout_not_contains "read a"
  assert_stdout_not_contains "one-line loop"
fi

case_begin "the library rule: a test file that loads a library without || exit 1 fails, is named and doesn't run"
rule=$(cd "$(scratch_dir)" && pwd)
printf '#!/usr/bin/env bash\nsource %q\ncase_begin "should not run"\nfinish\n' "$LIB_SH" > "$rule/test-no-exit.sh"
run_repo "$rule/test-no-exit.sh"
assert_exit 1
assert_stdout_contains "FAIL  test-no-exit.sh: loads a library without \`|| exit 1\`: source "
assert_stdout_not_contains "PASS  should not run"
assert_stdout_contains "passed: 0, failed: 1"
# A continued line is read as one, and a comment after the `|| exit 1` is fine.
printf '#!/usr/bin/env bash\nsource \\\n  %q || exit 1 # loaded\ncase_begin "runs"\nfinish\n' "$LIB_SH" > "$rule/test-exit.sh"
run_repo "$rule/test-exit.sh"
assert_exit 0
assert_stdout_contains "PASS  runs"
assert_stdout_not_contains "loads a library"

case_begin "the library rule: a repo test (--repo) that breaks it gets a WARN line and runs"
WARNED=$(new_repo)
printf '#!/usr/bin/env bash\nsource %q\ncase_begin "repo case"\nfinish\n' "$LIB_SH" > "$WARNED/.conductor/tests/test-old.sh"
run_repo --repo "$WARNED"
assert_exit 0
assert_stdout_contains "WARN  test-old.sh: loads a library without \`|| exit 1\`"
assert_stdout_contains "PASS  repo case"
assert_stdout_contains "passed: 1, failed: 0"

finish

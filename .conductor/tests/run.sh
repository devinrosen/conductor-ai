#!/usr/bin/env bash
# run.sh — run the pipeline script tests. See README.md.
#   .conductor/tests/run.sh                    # every test-*.sh, CPU-count files at a time
#   .conductor/tests/run.sh test-fmt-fix.sh    # named files only
#   .conductor/tests/run.sh --repo DIR [files] # a downstream repo's own tests (DIR/.conductor/tests)
#   .conductor/tests/run.sh -j 1               # one file at a time (-j N, -jN, --jobs N; or RUN_JOBS=N)
#   .conductor/tests/run.sh --part 1/2         # part 1 of 2 of the files it would run otherwise
#   .conductor/tests/run.sh --case TEXT [files] # only the cases whose name contains TEXT (#4784)
# Options come before the files, in any order. The job count is -j, then RUN_JOBS, then the CPU
# count; it is exported as RUN_JOBS, so a nested run.sh (test-pipeline-base.sh) runs as wide.
# Output is printed per file in file order as soon as that file and every one before it finished,
# so the log reads the same at any -j.
# With --part I/N (#4772) the files it would run are dealt into N parts one at a time in start
# order (SLOW_FIRST first, then file order), and part I runs: each file is in exactly one part,
# and the deal depends only on the file list, never on -j. A run without --part is whole.
# With --case TEXT (#4784) only the cases whose name contains TEXT, as plain text, run, in the files
# named or in all; lib.sh skips the others, and the file first moves to an empty folder outside any
# git repo. A file without a matching case prints nothing. There is no `passed: N, failed: M` line:
# the run ends with `ran N case(s) matching "TEXT"`, and when a case failed, with a hint that a case
# can depend on an earlier one, which was skipped. Exit 0 when every matching case passed, 1 when
# one failed, 2 when none matches or with --part. It is for working on a test: verify, the release
# and CI run whole files.
# A test file must load a library with `source … || exit 1` (#4784): one that can't load lib.sh
# would go on without die, scratch_dir or the git isolation, in the caller's checkout. A file
# whose column-0 `source`/`.` line of a lib.sh or lib-*.sh lacks it fails without running; a repo
# test (--repo) gets a WARN line and runs.
# Git in the tests reaches only local folders: GIT_ALLOW_PROTOCOL=file, like lib.sh.
# With --repo, CONDUCTOR_PIPELINE_BASE is this run.sh's own .conductor and CONDUCTOR_PIPELINE_REPO is
# DIR/.conductor, so repo tests load lib.sh from the base and repo scripts load base libraries
# through lib_path.
# Plain bash (3.2 compatible), jq, git and rustfmt, plus a conductor 0.29.0 or later for vc_load
# (VERIFY_CONFIG_CONDUCTOR, below; in conductor-ai run.sh builds it with cargo).
set -uo pipefail

usage() {
  echo "usage: run.sh [--repo DIR] [-j N] [--part I/N] [--case TEXT] [test files]" >&2
  exit 2
}
# valid_jobs N — N is a positive integer (no sign, no leading zero).
valid_jobs() {
  case "$1" in '' | *[!0-9]* | 0*) return 1 ;; esac
}

TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$TESTS_DIR/../.." && pwd)"
OWN_CONDUCTOR_DIR="$REPO_ROOT/.conductor"
repo_mode=0
repo_arg=""
jobs_arg=""
part_i=""
part_n=""
case_text=""
case_mode=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --repo)
      [ "$#" -ge 2 ] || usage
      repo_arg=$2 repo_mode=1
      shift 2
      ;;
    -j | --jobs)
      [ "$#" -ge 2 ] || usage
      jobs_arg=$2
      valid_jobs "$jobs_arg" || usage
      shift 2
      ;;
    -j*)
      jobs_arg=${1#-j}
      valid_jobs "$jobs_arg" || usage
      shift
      ;;
    --part)
      [ "$#" -ge 2 ] || usage
      case "$2" in */*) ;; *) usage ;; esac
      part_i=${2%%/*} part_n=${2#*/}
      valid_jobs "$part_i" || usage
      valid_jobs "$part_n" || usage
      [ "$part_i" -le "$part_n" ] || usage
      shift 2
      ;;
    --case)
      [ "$#" -ge 2 ] && [ -n "$2" ] || usage
      case_text=$2 case_mode=1
      shift 2
      ;;
    --)
      shift
      break
      ;;
    -*) usage ;;
    *) break ;;
  esac
done
if [ "$case_mode" -eq 1 ] && [ -n "$part_n" ]; then
  echo "error: --case can't be used with --part" >&2
  exit 2
fi
if [ "$repo_mode" -eq 1 ]; then
  [ -d "$repo_arg/.conductor/tests" ] || { echo "error: $repo_arg has no .conductor/tests" >&2; exit 2; }
  REPO_ROOT="$(cd "$repo_arg" && pwd)"
  TESTS_DIR="$REPO_ROOT/.conductor/tests"
fi
export TESTS_DIR REPO_ROOT SCRIPTS="$REPO_ROOT/.conductor/scripts"

if [ -n "$jobs_arg" ]; then
  jobs=$jobs_arg
elif [ -n "${RUN_JOBS:-}" ]; then
  valid_jobs "$RUN_JOBS" || { echo "error: RUN_JOBS must be a positive integer, got '$RUN_JOBS'" >&2; usage; }
  jobs=$RUN_JOBS
else
  jobs=$(getconf _NPROCESSORS_ONLN 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || nproc 2>/dev/null)
  valid_jobs "$jobs" || jobs=1
fi
export RUN_JOBS="$jobs"

# A run inside a workflow step must behave like a local one.
# (compgen, not a sed alternation: BSD sed on macOS doesn't take `\|` and would unset nothing.)
for v in $(compgen -e | grep -E '^(CONDUCTOR|FLOW)_[A-Za-z0-9_]*$' || true); do
  unset "$v"
done
unset BASE_BRANCH SCOPE SINCE PRIOR_CONTEXTS PRIOR_OUTPUT FMT_FIX_ALLOW_FAILURE
# A workflow step that runs this suite can have its own run's ID set; the cases that need no run ID
# would find it.
unset WORKFLOW_RUN_ID
# The engine gives every script step its script endings (#4162); the cases set their own.
unset RUNKON_SCRIPT_EXTENSIONS
# And its event command (#4616): a case's script must not report to the step that runs the suite.
unset RUNKON_EVENT RUNKON_EVENTS_FILE RUNKON_EVENTS_FORMAT
# verify.wf runs verify.sh per stage with these set (#4115, VERIFY_DEFER #4117); inside verify's
# test stage they would make every verify.sh case run one stage only.
unset VERIFY_STAGE VERIFY_SUMMARY VERIFY_DEFER VERIFY_BEFORE_PR
# acceptance-checks.sh's own env: it runs this suite as one of the checks, and MERGED_FROM would
# widen the change of the tests' scratch repos (#4364). SPLIT and CI_EVIDENCE would make the cases of
# the other parts fail or run one step only (#4400).
unset PART SPLIT CI_EVIDENCE MERGED_FROM EVIDENCE
# check-proof.sh's (#4365).
unset PROOF_TESTS DEVICE_PROOF_TESTS LINKED_ISSUES
# lib.sh's --case mode (#4784): only this run's own --case sets it.
unset RUN_CASE RUN_CASE_LOG
[ "$case_mode" -eq 0 ] || export RUN_CASE="$case_text"
if [ "$repo_mode" -eq 1 ]; then
  export CONDUCTOR_PIPELINE_BASE="$OWN_CONDUCTOR_DIR" CONDUCTOR_PIPELINE_REPO="$REPO_ROOT/.conductor"
fi

# vc_load (lib-verify-config.sh) reads .conductor/verify.toml with `conductor pipeline
# verify-config` (#3705), and aggregate-reviews.sh and hook-context.sh call `conductor pipeline
# review-state` and `hook-context` (#3707), all through lib-pipeline-conductor.sh. The tests
# put stub `conductor` and `cargo` commands first on PATH,
# so a real one is resolved here, once, and exported as an absolute VERIFY_CONFIG_CONDUCTOR:
# the caller's, else in conductor-ai this checkout's build (`cargo build --bin conductor`),
# else the installed `conductor`. A nested run.sh (test-pipeline-base.sh) inherits it.
if [ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ]; then
  if [ "$repo_mode" -eq 0 ] && [ -f "$REPO_ROOT/conductor-cli/Cargo.toml" ]; then
    if (cd "$REPO_ROOT" && cargo build -q --bin conductor); then
      vc_target=$(cd "$REPO_ROOT" && cargo metadata --no-deps --format-version 1 2>/dev/null | jq -r '.target_directory')
      VERIFY_CONFIG_CONDUCTOR="$vc_target/debug/conductor"
    else
      echo "warning: cargo build --bin conductor failed; the tests that load a verify.toml will fail" >&2
    fi
  else
    VERIFY_CONFIG_CONDUCTOR=$(command -v conductor 2>/dev/null || true)
  fi
fi
if [ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ]; then
  export VERIFY_CONFIG_CONDUCTOR
else
  echo "warning: no conductor found for VERIFY_CONFIG_CONDUCTOR; the tests that load a verify.toml or aggregate reviews will fail" >&2
fi
# Git in the tests reaches only local folders (#4784), as lib.sh sets too. After the build above,
# so cargo's own git fetches of dependencies aren't refused.
export GIT_ALLOW_PROTOCOL=file

# The whole run works in its own temp dir (#3687), and each test file in its own slot of it,
# slots/<n>/ (#3689): home/ is the file's CONDUCTOR_HOME, tmp/ its TMPDIR (so its TEST_TMP
# (lib.sh), every mktemp and every script under test land there), out its output and rc its
# exit code. The EXIT trap removes the run dir even when a test file is killed before its own
# trap runs. After the tests, anything a file left in its slot's tmp/ or in the run dir fails
# the run: leaked scratch dirs once piled up by the quarter million (scratch_dir registered
# them in a subshell), made the suite 6x slower and made bash's getcwd fallback, in a stub
# started from a deleted cwd, scan them all. A new pipeline-test* entry in the real temp dir
# fails the run too, but only when no other run.sh ran at the same time (#4223): each run logs
# `<pid> <run dir>` in pipeline-test-runs.log there, and a run that overlapped another prints
# such an entry as a WARN line instead, since it may be the other run's.
# A run stopped with INT or TERM (#3692) stops the running test files (the -j 1 child or the
# pool's scheduler, which stops its files), removes the run dir and exits 130 or 143. Test
# files never run in the foreground of run.sh, because bash runs a trap only after a
# foreground child exits.
ORIG_TMP=${TMPDIR:-/tmp}
ORIG_TMP=${ORIG_TMP%/}
tmp_before=$(find "$ORIG_TMP" -mindepth 1 -maxdepth 1 -name 'pipeline-test*' 2>/dev/null | sort)
RUN_TMP=$(mktemp -d "$ORIG_TMP/pipeline-test-run.XXXXXX") || { echo "error: mktemp failed" >&2; exit 2; }
export TMPDIR="$RUN_TMP"
# The run registry (#4223), shared by every run.sh on this temp dir: one `<pid> <run dir>` line
# per run. A run whose own line has a running run's line before it, or any line after it, or
# that can't find its own line, wasn't alone. Every race here (a lost append, a rotation, a
# reused pid) can only make a run think it wasn't alone: a warning, never a wrong failure.
RUNS_LOG="$ORIG_TMP/pipeline-test-runs.log"
echo "$$ $RUN_TMP" >>"$RUNS_LOG" 2>/dev/null
# own_run_line — the line number of this run's line in the registry, or nothing.
own_run_line() {
  awk -v d="$RUN_TMP" '{ i = index($0, " "); if (i > 0 && substr($0, i + 1) == d) { print NR; exit } }' \
    "$RUNS_LOG" 2>/dev/null
}
others_at_start=0
own_line=$(own_run_line)
if [ -n "$own_line" ]; then
  while read -r other_pid _; do
    [ -n "$other_pid" ] || continue
    # ps -p as well: kill -0 fails on another user's live process.
    if kill -0 "$other_pid" 2>/dev/null || ps -p "$other_pid" >/dev/null 2>&1; then
      others_at_start=1
      break
    fi
  done < <(head -n $((own_line - 1)) "$RUNS_LOG" 2>/dev/null)
fi
# Keep the registry small: past 1000 lines, keep the last 200 (after the check above, so a
# running run's line is never dropped before it is seen).
if [ "$(wc -l <"$RUNS_LOG" 2>/dev/null | tr -d ' ')" -gt 1000 ] 2>/dev/null; then
  tail -n 200 "$RUNS_LOG" >"$RUNS_LOG.$$" 2>/dev/null && mv -f "$RUNS_LOG.$$" "$RUNS_LOG" 2>/dev/null
  rm -f "$RUNS_LOG.$$" 2>/dev/null
fi
sched_pid=""
child=""
# tree_pids PID... — the PIDs and all their descendants, one per line.
tree_pids() {
  local p c
  for p in "$@"; do
    echo "$p"
    for c in $(pgrep -P "$p" 2>/dev/null); do tree_pids "$c"; done
  done
}
# kill_tree PID... — TERM the PIDs and every process under them. A test file's EXIT trap
# (lib.sh) makes its bash finish the command it is running before it acts on TERM, so
# signalling the file alone leaves it, and a nested suite it waits on (test-pipeline-base.sh),
# running after run.sh exits. The tree is frozen first (STOP), listed again (a stopped
# process can't start another), then sent TERM and CONT, so no process is missed by being
# reparented or started mid-way. It then waits for them to exit.
kill_tree() {
  local pids
  pids=$(tree_pids "$@" | sort -u)
  [ -n "$pids" ] || return 0
  # shellcheck disable=SC2086
  kill -STOP $pids 2>/dev/null
  pids=$(tree_pids $pids | sort -u)
  # shellcheck disable=SC2086
  kill -TERM $pids 2>/dev/null
  # shellcheck disable=SC2086
  kill -CONT $pids 2>/dev/null
  # Wait (up to 5s) until they have all exited: a test file's EXIT trap still removing its
  # TEST_TMP would race the run dir's removal and leave it behind.
  local n=0 p alive
  while [ "$n" -lt 50 ]; do
    alive=""
    for p in $pids; do kill -0 "$p" 2>/dev/null && { alive=1; break; }; done
    [ -n "$alive" ] || break
    sleep 0.1
    n=$((n + 1))
  done
}
# stop_children — stop the -j 1 test file or the pool's scheduler, with every process under
# them, and wait for them.
stop_children() {
  if [ -n "$child" ]; then
    kill_tree "$child"
    wait "$child" 2>/dev/null
    child=""
  fi
  if [ -n "$sched_pid" ] && kill -0 "$sched_pid" 2>/dev/null; then
    kill_tree "$sched_pid"
    wait "$sched_pid" 2>/dev/null
  fi
}
cleanup() {
  stop_children
  cd / || true
  [ -d "$RUN_TMP" ] || return 0
  chmod -R u+w "$RUN_TMP" 2>/dev/null
  rm -rf "$RUN_TMP" 2>/dev/null
}
# on_signal STATUS — stop the running test files, clean up and exit with STATUS.
on_signal() {
  trap '' INT TERM
  cleanup
  trap - EXIT
  exit "$1"
}
trap cleanup EXIT
trap 'on_signal 130' INT
trap 'on_signal 143' TERM

if [ "$#" -gt 0 ]; then
  files=()
  for f in "$@"; do
    case "$f" in /*) files+=("$f") ;; *) files+=("$TESTS_DIR/$(basename "$f")") ;; esac
  done
else
  files=("$TESTS_DIR"/test-*.sh)
fi

# The slowest files start first, so they don't trail at the end of a parallel run. Add a file
# here when it takes much longer than the rest; a name the run doesn't include is skipped.
SLOW_FIRST="test-pipeline-base.sh test-verify.sh test-verify-and-merge-post-verification.sh
  test-verify-and-merge-ready.sh test-verify-and-merge-merge-gate.sh test-verify-and-merge-prepared.sh
  test-submit-review.sh test-smoke-workflows.sh test-release-finish.sh"

# start_order — set order to the indexes of files in start order: the SLOW_FIRST files the run
# includes, in SLOW_FIRST order, then the rest in file order.
start_order() {
  local s f i
  local taken=()
  order=()
  for s in $SLOW_FIRST; do
    i=0
    for f in ${files[@]+"${files[@]}"}; do
      if [ -z "${taken[$i]:-}" ] && [ "$(basename "$f")" = "$s" ]; then
        order+=("$i")
        taken[$i]=1
      fi
      i=$((i + 1))
    done
  done
  i=0
  for f in ${files[@]+"${files[@]}"}; do
    [ -n "${taken[$i]:-}" ] || order+=("$i")
    i=$((i + 1))
  done
}

# --part I/N: deal the files round-robin in start order and keep part I's, in file order.
if [ -n "$part_n" ]; then
  start_order
  keep=()
  r=0
  for i in ${order[@]+"${order[@]}"}; do
    [ $((r % part_n)) -eq $((part_i - 1)) ] && keep[$i]=1
    r=$((r + 1))
  done
  all=${#files[@]}
  part_files=()
  i=0
  for f in ${files[@]+"${files[@]}"}; do
    [ -n "${keep[$i]:-}" ] && part_files+=("$f")
    i=$((i + 1))
  done
  files=(${part_files[@]+"${part_files[@]}"})
  echo "part $part_i/$part_n: ${#files[@]} of $all test files"
fi

# Scripts that read the conductor database (verify's schema tripwire, lib-branch-home.sh) must
# never see the real ~/.conductor (#3469). Each file's empty home means "no database"; a case
# that needs one sets CONDUCTOR_HOME itself.
mkdir -p "$RUN_TMP/slots"
i=0
for f in ${files[@]+"${files[@]}"}; do
  [ -f "$f" ] && mkdir -p "$RUN_TMP/slots/$i/home" "$RUN_TMP/slots/$i/tmp"
  i=$((i + 1))
done

# lib_rule FILE — print the first column-0 `source`/`.` line of a lib.sh or lib-*.sh in FILE that
# doesn't end in `|| exit 1` (a comment may follow), with backslash-continued lines joined (#4784).
lib_rule() {
  awk '
    { line = cont $0 }
    /\\$/ { cont = substr(line, 1, length(line) - 1); next }
    { cont = "" }
    line ~ /^(source|\.)[ \t]/ && line ~ /[^A-Za-z0-9_]lib(-[A-Za-z0-9_.-]+)?\.sh/ \
      && line !~ /\|\|[ \t]*exit[ \t]+1[ \t]*(#.*)?$/ { print line; exit }
  ' "$1" 2>/dev/null
}

# The library rule: refused[I] holds the line of a file that breaks it. Such a file doesn't run,
# but a repo test's (--repo) only gets a WARN line in its output.
refused=()
i=0
for f in ${files[@]+"${files[@]}"}; do
  if [ -f "$f" ]; then
    bad=$(lib_rule "$f")
    [ -z "$bad" ] || refused[$i]=$bad
  fi
  i=$((i + 1))
done
# lib_rule_line I — the FAIL or WARN line for file I's refused line.
lib_rule_line() {
  local kind=FAIL
  [ "$repo_mode" -eq 0 ] || kind=WARN
  echo "$kind  $(basename "${files[$1]}"): loads a library without \`|| exit 1\`: ${refused[$1]}"
}
# runs I — file I runs: it exists and the library rule doesn't stop it.
runs() {
  [ -f "${files[$1]}" ] && { [ -z "${refused[$1]:-}" ] || [ "$repo_mode" -eq 1 ]; }
}

# run_one I FILE — run one test file in its own bash, in slot I, and write its exit code
# (atomically: the printer waits for rc). With --case, RUN_CASE_LOG is the slot's cases file, one
# line per case that matched.
run_one() {
  local d="$RUN_TMP/slots/$1" rc
  if [ "$case_mode" -eq 1 ]; then
    RUN_CASE_LOG="$d/cases" CONDUCTOR_HOME="$d/home" TMPDIR="$d/tmp" bash "$2" >"$d/out" 2>&1
  else
    CONDUCTOR_HOME="$d/home" TMPDIR="$d/tmp" bash "$2" >"$d/out" 2>&1
  fi
  rc=$?
  echo "$rc" >"$d/rc.tmp" && mv "$d/rc.tmp" "$d/rc"
}

# The pool, for -j > 1: a background scheduler starts files in start order while fewer than
# $jobs run, polling with kill -0 (bash 3.2 has no wait -n). On TERM it stops the files it is
# running with every process under them (kill_tree).
if [ "$jobs" -gt 1 ]; then
  start_order
  (
    live=()
    kill_live() {
      [ "${#live[@]}" -eq 0 ] || kill_tree "${live[@]}"
      exit 143
    }
    trap kill_live TERM
    trap - EXIT INT
    for i in ${order[@]+"${order[@]}"}; do
      f=${files[$i]}
      runs "$i" || continue
      while :; do
        still=()
        for p in ${live[@]+"${live[@]}"}; do
          if kill -0 "$p" 2>/dev/null; then still+=("$p"); else wait "$p" 2>/dev/null; fi
        done
        live=(${still[@]+"${still[@]}"})
        [ "${#live[@]}" -lt "$jobs" ] && break
        sleep 0.1
      done
      run_one "$i" "$f" &
      live+=("$!")
    done
    wait
  ) &
  sched_pid=$!
fi

total_failed=0
total_passed=0
total_cases=0
i=0
for f in ${files[@]+"${files[@]}"}; do
  if [ ! -f "$f" ]; then
    echo "FAIL  $f: no such test file"
    total_failed=$((total_failed + 1))
    i=$((i + 1))
    continue
  fi
  if ! runs "$i"; then
    echo "== $(basename "$f")"
    lib_rule_line "$i"
    total_failed=$((total_failed + 1))
    i=$((i + 1))
    continue
  fi
  d="$RUN_TMP/slots/$i"
  if [ "$jobs" -eq 1 ]; then
    # In the background, so an INT or TERM trap runs at once (see the top).
    run_one "$i" "$f" &
    child=$!
    wait "$child"
    child=""
  else
    while [ ! -f "$d/rc" ] && kill -0 "$sched_pid" 2>/dev/null; do
      sleep 0.2
    done
  fi
  # With --case, a file without a matching case prints nothing, unless it failed first.
  if [ "$case_mode" -eq 1 ] && [ -f "$d/rc" ] && [ "$(cat "$d/rc")" = 0 ] && [ ! -s "$d/cases" ]; then
    i=$((i + 1))
    continue
  fi
  echo "== $(basename "$f")"
  [ -z "${refused[$i]:-}" ] || lib_rule_line "$i"
  if [ ! -f "$d/rc" ]; then
    echo "FAIL  $(basename "$f"): did not run (the scheduler stopped)"
    total_failed=$((total_failed + 1))
    i=$((i + 1))
    continue
  fi
  rc=$(cat "$d/rc")
  if [ "$case_mode" -eq 1 ]; then
    [ ! -f "$d/cases" ] || total_cases=$((total_cases + $(wc -l <"$d/cases" | tr -d " ")))
  fi
  cat "$d/out"
  p=$(grep -c '^PASS  ' "$d/out" || true)
  n=$(grep -c '^FAIL  ' "$d/out" || true)
  total_passed=$((total_passed + p))
  total_failed=$((total_failed + n))
  if [ "$rc" -ne 0 ] && [ "$n" -eq 0 ]; then
    echo "FAIL  $(basename "$f"): exited $rc without reporting a failed case"
    total_failed=$((total_failed + 1))
  fi
  i=$((i + 1))
done
[ -z "$sched_pid" ] || wait "$sched_pid" 2>/dev/null
sched_pid=""

# report_leaks LIST — print a `temp leak:` failure per entry (at most 20, then a count)
# and count one failure for the lot.
report_leaks() {
  [ -n "$1" ] || return 0
  local n
  n=$(printf '%s\n' "$1" | wc -l | tr -d ' ')
  printf '%s\n' "$1" | head -20 | while IFS= read -r e; do echo "FAIL  temp leak: $e"; done
  [ "$n" -gt 20 ] && echo "FAIL  temp leak: ... and $((n - 20)) more"
  total_failed=$((total_failed + 1))
}

# report_maybe_leaks LIST — print a `WARN  temp entry` line per entry (at most 20, then a
# count) and count no failure: another run.sh ran at the same time, so it may be that run's.
report_maybe_leaks() {
  [ -n "$1" ] || return 0
  local n w="WARN  temp entry, maybe another run's (another run.sh ran at the same time):"
  n=$(printf '%s\n' "$1" | wc -l | tr -d ' ')
  printf '%s\n' "$1" | head -20 | while IFS= read -r e; do echo "$w $e"; done
  [ "$n" -gt 20 ] && echo "$w ... and $((n - 20)) more"
  return 0
}

# Left by a test file (passing or failing) in its slot's tmp/ or beside the slot's own entries,
# named with the file; then anything else in the run dir.
leaks=""
i=0
for f in ${files[@]+"${files[@]}"}; do
  d="$RUN_TMP/slots/$i"
  if [ -d "$d" ]; then
    while IFS= read -r e; do
      [ -n "$e" ] && leaks="$leaks$e ($(basename "$f"))"$'\n'
    done < <({ find "$d" -mindepth 1 -maxdepth 1 ! -name home ! -name tmp ! -name out ! -name rc ! -name cases
      find "$d/tmp" -mindepth 1 -maxdepth 1; } 2>/dev/null | sort)
  fi
  i=$((i + 1))
done
report_leaks "$(printf '%s' "$leaks"; find "$RUN_TMP" -mindepth 1 -maxdepth 1 ! -path "$RUN_TMP/slots" 2>/dev/null | sort)"
# New in the real temp dir, from a test writing to a hard-coded path instead of $TMPDIR.
# Run dirs (ours and a concurrent run's in another worktree) and the run registry don't count.
# Such an entry fails the run only when this run was alone (#4223): its registry line was
# found, no run listed before it was running at its start and none started after it. Otherwise
# another run.sh shared this temp dir and may have made the entry, so it is a WARN line.
tmp_after=$(find "$ORIG_TMP" -mindepth 1 -maxdepth 1 -name 'pipeline-test*' \
  ! -name 'pipeline-test-run.*' ! -name 'pipeline-test-runs.log*' 2>/dev/null | sort)
new_entries=$(comm -13 <(printf '%s\n' "$tmp_before") <(printf '%s\n' "$tmp_after") | sed '/^$/d')
alone=0
own_line=$(own_run_line)
if [ "$others_at_start" -eq 0 ] && [ -n "$own_line" ] \
  && [ "$(wc -l <"$RUNS_LOG" 2>/dev/null | tr -d ' ')" = "$own_line" ]; then
  alone=1
fi
if [ "$alone" -eq 1 ]; then
  report_leaks "$new_entries"
else
  report_maybe_leaks "$new_entries"
fi

# With --case (#4784) there is no passed/failed line, so the run can't pass for a run of whole files.
if [ "$case_mode" -eq 1 ]; then
  if [ "$total_cases" -eq 0 ] && [ "$total_failed" -eq 0 ]; then
    echo "no case matches \"$case_text\"" >&2
    exit 2
  fi
  plural=s
  [ "$total_cases" -ne 1 ] || plural=""
  echo "ran $total_cases case$plural matching \"$case_text\"; the other cases were skipped"
  [ "$total_failed" -eq 0 ] && exit 0
  echo "a case can depend on an earlier one: run the whole file before you trust this failure"
  exit 1
fi
echo
echo "passed: $total_passed, failed: $total_failed"
[ "$total_failed" -eq 0 ]

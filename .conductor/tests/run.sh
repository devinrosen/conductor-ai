#!/usr/bin/env bash
# run.sh — run the pipeline script tests. See README.md.
#   .conductor/tests/run.sh                    # every test-*.sh
#   .conductor/tests/run.sh test-fmt-fix.sh    # named files only
#   .conductor/tests/run.sh --repo DIR [files] # a downstream repo's own tests (DIR/.conductor/tests)
# With --repo, CONDUCTOR_PIPELINE_BASE is this run.sh's own .conductor and CONDUCTOR_PIPELINE_REPO is
# DIR/.conductor, so repo tests load lib.sh from the base and repo scripts load base libraries
# through lib_path.
# Plain bash (3.2 compatible), jq, git and rustfmt; no other dependencies.
set -uo pipefail

TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$TESTS_DIR/../.." && pwd)"
OWN_CONDUCTOR_DIR="$REPO_ROOT/.conductor"
repo_mode=0
if [ "${1:-}" = "--repo" ]; then
  [ "$#" -ge 2 ] || { echo "usage: run.sh [--repo DIR] [test files]" >&2; exit 2; }
  [ -d "$2/.conductor/tests" ] || { echo "error: $2 has no .conductor/tests" >&2; exit 2; }
  REPO_ROOT="$(cd "$2" && pwd)"
  TESTS_DIR="$REPO_ROOT/.conductor/tests"
  repo_mode=1
  shift 2
fi
export TESTS_DIR REPO_ROOT SCRIPTS="$REPO_ROOT/.conductor/scripts"

# A run inside a workflow step must behave like a local one.
for v in $(env | sed -n 's/^\(\(CONDUCTOR\|FLOW\)_[A-Za-z0-9_]*\)=.*/\1/p'); do
  unset "$v"
done
unset BASE_BRANCH SCOPE SINCE PRIOR_CONTEXTS PRIOR_OUTPUT FMT_FIX_ALLOW_FAILURE
if [ "$repo_mode" -eq 1 ]; then
  export CONDUCTOR_PIPELINE_BASE="$OWN_CONDUCTOR_DIR" CONDUCTOR_PIPELINE_REPO="$REPO_ROOT/.conductor"
fi

# The whole run works in its own temp dir (#3687): TMPDIR points at it, so each test file's
# TEST_TMP (lib.sh), every mktemp and every script under test land inside it, and the EXIT
# trap removes it even when a test file is killed before its own trap runs. After the tests,
# anything a file left in it, or a new pipeline-test* entry in the real temp dir, fails the
# run: leaked scratch dirs once piled up by the quarter million (scratch_dir registered them
# in a subshell), made the suite 6x slower and made bash's getcwd fallback, in a stub started
# from a deleted cwd, scan them all. A run stopped with INT or TERM (#3692) stops the running
# test file, removes the run dir and exits 130 or 143: each test file runs in the background
# and run.sh waits for it, because bash runs a trap only after a foreground child exits.
ORIG_TMP=${TMPDIR:-/tmp}
ORIG_TMP=${ORIG_TMP%/}
tmp_before=$(find "$ORIG_TMP" -mindepth 1 -maxdepth 1 -name 'pipeline-test*' 2>/dev/null | sort)
RUN_TMP=$(mktemp -d "$ORIG_TMP/pipeline-test-run.XXXXXX") || { echo "error: mktemp failed" >&2; exit 2; }
export TMPDIR="$RUN_TMP"
child=""
cleanup_run_tmp() {
  cd / || true
  [ -d "$RUN_TMP" ] || return 0
  chmod -R u+w "$RUN_TMP" 2>/dev/null
  rm -rf "$RUN_TMP"
}
# on_signal STATUS — stop the running test file and the commands it started (TERM: a
# background child of a non-interactive shell ignores INT), wait for it, clean up and exit
# with STATUS.
on_signal() {
  trap '' INT TERM
  if [ -n "$child" ]; then
    pkill -TERM -P "$child" 2>/dev/null
    kill -TERM "$child" 2>/dev/null
    wait "$child" 2>/dev/null
  fi
  cleanup_run_tmp
  trap - EXIT
  exit "$1"
}
trap cleanup_run_tmp EXIT
trap 'on_signal 130' INT
trap 'on_signal 143' TERM

# Scripts that read the conductor database (verify's schema tripwire,
# lib-branch-home.sh) must never see the real ~/.conductor (#3469). An empty home
# means "no database"; a case that needs one sets CONDUCTOR_HOME itself.
CONDUCTOR_HOME=$(mktemp -d "$RUN_TMP/home.XXXXXX")
export CONDUCTOR_HOME

if [ "$#" -gt 0 ]; then
  files=()
  for f in "$@"; do
    case "$f" in /*) files+=("$f") ;; *) files+=("$TESTS_DIR/$(basename "$f")") ;; esac
  done
else
  files=("$TESTS_DIR"/test-*.sh)
fi

total_failed=0
total_passed=0
for f in "${files[@]}"; do
  if [ ! -f "$f" ]; then
    echo "FAIL  $f: no such test file"
    total_failed=$((total_failed + 1))
    continue
  fi
  echo "== $(basename "$f")"
  out=$(mktemp)
  # Each file runs in its own bash so state and cwd never leak between files.
  bash "$f" >"$out" 2>&1 &
  child=$!
  wait "$child"
  rc=$?
  child=""
  cat "$out"
  p=$(grep -c '^PASS  ' "$out" || true)
  n=$(grep -c '^FAIL  ' "$out" || true)
  rm -f "$out"
  total_passed=$((total_passed + p))
  total_failed=$((total_failed + n))
  if [ "$rc" -ne 0 ] && [ "$n" -eq 0 ]; then
    echo "FAIL  $(basename "$f"): exited $rc without reporting a failed case"
    total_failed=$((total_failed + 1))
  fi
done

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

# Left in the run dir by a test file (passing or failing).
report_leaks "$(find "$RUN_TMP" -mindepth 1 -maxdepth 1 ! -path "$CONDUCTOR_HOME" 2>/dev/null | sort)"
# New in the real temp dir, from a test writing to a hard-coded path instead of $TMPDIR.
# Run dirs (ours and a concurrent run's in another worktree) don't count.
tmp_after=$(find "$ORIG_TMP" -mindepth 1 -maxdepth 1 -name 'pipeline-test*' \
  ! -name 'pipeline-test-run.*' 2>/dev/null | sort)
report_leaks "$(comm -13 <(printf '%s\n' "$tmp_before") <(printf '%s\n' "$tmp_after") | sed '/^$/d')"

echo
echo "passed: $total_passed, failed: $total_failed"
[ "$total_failed" -eq 0 ]

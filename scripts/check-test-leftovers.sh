#!/usr/bin/env bash
# Fail when the tests leave SQLite's side files (*-wal, *-shm) in the temp folder
# (docs/development.md, "Test isolation", #4357).
#
# Usage: scripts/check-test-leftovers.sh [--runner nextest|cargo-test] [-p CRATE]...
#        scripts/check-test-leftovers.sh --scan DIR
#   Without --scan it runs the tests (the whole suite, or the crates given with -p) with TMPDIR set
#   to an empty folder, then counts what is left in it. --scan only counts, at any depth of DIR.
#   Each test process works in a ct-* folder of its own, whose .conductor-test file names the test
#   (conductor_core::test_helpers, #4431): the check prints that name next to each leftover, and
#   the names of all of them under "Left by:".
# Exit: 0 nothing left, 1 leftovers, 2 the check couldn't run (a usage error, failing tests, a
# folder it can't read).
set -uo pipefail

usage() {
  echo "usage: $0 [--runner nextest|cargo-test] [-p CRATE]..." >&2
  echo "       $0 --scan DIR" >&2
  exit 2
}

# test_of DIR PATH: the test named in the nearest .conductor-test above PATH (relative to DIR,
# starting with ./), up to DIR itself. Prints nothing when there is none.
test_of() {
  local dir="$1" d="${2%/*}"
  while :; do
    if [ -f "$dir/$d/.conductor-test" ]; then
      head -n 1 "$dir/$d/.conductor-test"
      return
    fi
    [ "$d" = . ] && return
    d="${d%/*}"
  done
}

# scan DIR: print the count, the first paths with the test that left each, and the tests that
# left them, when there are any. Returns 0, 1 or 2 like the script.
scan() {
  local dir="$1" list wal shm size path name names="" outside=0 n=0
  if [ ! -d "$dir" ]; then
    echo "error: test leftovers: no such folder: $dir" >&2
    return 2
  fi
  # `ls -n` gives the size in column 5 with both BSD and GNU tools; `stat` differs between them.
  if ! list=$(cd "$dir" && find . -type f \( -name '*-wal' -o -name '*-shm' \) -exec ls -ln {} +); then
    echo "error: test leftovers: could not search $dir" >&2
    return 2
  fi
  wal=$(printf '%s\n' "$list" | grep -c -e '-wal$')
  shm=$(printf '%s\n' "$list" | grep -c -e '-shm$')
  size=$(printf '%s\n' "$list" | awk '{ s += $5 } END {
    if (s >= 1048576) printf "%.1f MB", s / 1048576
    else if (s >= 1024) printf "%.1f KB", s / 1024
    else printf "%d bytes", s }')
  if [ $((wal + shm)) -eq 0 ]; then
    echo "test leftovers: 0 -wal and 0 -shm files"
    return 0
  fi
  echo "error: test leftovers: $wal -wal and $shm -shm files ($size)"
  while IFS= read -r path; do
    name=$(test_of "$dir" "$path")
    if [ -n "$name" ]; then
      names="$names$name"$'\n'
    else
      outside=$((outside + 1))
    fi
    n=$((n + 1))
    [ "$n" -le 20 ] || continue
    if [ -n "$name" ]; then
      echo "  ${path#./}  (test: $name)"
    else
      echo "  ${path#./}"
    fi
  done < <(printf '%s\n' "$list" | awk '{ sub(/^.* \.\//, "./"); print }')
  [ $((wal + shm)) -le 20 ] || echo "  ... and $((wal + shm - 20)) more"
  if [ -z "$names" ]; then
    echo "Left by: no test's folder (made outside a test process)"
  else
    echo "Left by:"
    printf '%s' "$names" | sort -u | sed 's/^/  /'
    [ "$outside" -eq 0 ] || echo "  and $outside files outside any test's folder"
  fi
  echo "A test deleted its database while something still used it: a connection, a thread or a"
  echo "process the test started. The .conductor-test file in the leftover's ct-* folder names the"
  echo "test. Get the database from test_helpers::TestDb and keep it until the last connection"
  echo "closes, or wait for the process to end: docs/development.md, \"Test isolation\"."
  return 1
}

if [ "${1:-}" = --scan ]; then
  [ $# -eq 2 ] && [ -n "$2" ] || usage
  scan "$2"
  exit $?
fi

runner=nextest
select=()
while [ $# -gt 0 ]; do
  [ $# -ge 2 ] || usage
  case "$1" in
    --runner) runner="$2" ;;
    -p) select+=(-p "$2") ;;
    *) usage ;;
  esac
  shift 2
done
case "$runner" in
  nextest) run=(cargo nextest run) ;;
  cargo-test) run=(cargo test) ;;
  *) usage ;;
esac
[ ${#select[@]} -gt 0 ] || select=(--workspace)

cd "$(dirname "$0")/.." || exit 2
target=$(cargo metadata --no-deps --format-version 1 | jq -r .target_directory)
if [ -z "$target" ] || [ "$target" = null ]; then
  echo "error: test leftovers: cannot read the target directory from cargo metadata" >&2
  exit 2
fi
out="$target/test-leftovers"
mkdir -p "$out" || exit 2
log="$out/$runner.log"
# macOS's TMPDIR ends in a slash; keep it out of the path, or tests that compare paths see "T//x".
# Without a TMPDIR, Linux's /dev/shm: on a disk, waiting for each database write makes the suite
# many times slower, and tests with a time limit of their own then fail.
base="${TMPDIR:-}"
if [ -z "$base" ]; then
  if [ -d /dev/shm ] && [ -w /dev/shm ]; then base=/dev/shm; else base=/tmp; fi
fi
base="${base%/}"
tmp=$(mktemp -d "${base:-/}/test-leftovers.XXXXXX") || exit 2
trap 'rm -rf "$tmp"' EXIT

echo "Running ${run[*]} ${select[*]} with an empty TMPDIR (log: $log)"
# Every test runs, also after a failure, so that the counts are of the whole suite.
tests=0
TMPDIR="$tmp" "${run[@]}" "${select[@]}" --no-fail-fast >"$log" 2>&1 || tests=$?
[ "$tests" -eq 0 ] || tail -n 60 "$log"
scan "$tmp"
status=$?
if [ "$tests" -ne 0 ]; then
  echo "error: test leftovers: the tests failed, so the counts may be incomplete (log: $log)" >&2
  exit 2
fi
exit "$status"

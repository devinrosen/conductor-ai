#!/usr/bin/env bash
# Run the tests with their SQL recorded, then check the query plan of every recorded statement
# (docs/development.md, "Query plan check").
#
# Usage: scripts/check-query-plans.sh [-p CRATE]...
#   Without -p it runs the whole suite, and an exception that matches no recorded statement is an
#   error. With -p it tests those crates only and leaves that check out.
# Exit: 0 every plan passes, 1 a violation or a stale exception, 2 the check couldn't run (a usage
# error, failing tests or a failed build).
set -uo pipefail

usage() {
  echo "usage: $0 [-p CRATE]..." >&2
  exit 2
}

select=()
has_core=false
while [ $# -gt 0 ]; do
  [ "$1" = -p ] && [ $# -ge 2 ] || usage
  select+=(-p "$2")
  [ "$2" = conductor-core ] && has_core=true
  shift 2
done
full=()
if [ ${#select[@]} -eq 0 ]; then
  select=(--workspace)
  full=(--full)
  has_core=true
fi

cd "$(dirname "$0")/.." || exit 2
target=$(cargo metadata --no-deps --format-version 1 | jq -r .target_directory)
if [ -z "$target" ] || [ "$target" = null ]; then
  echo "error: check-query-plans: cannot read the target directory from cargo metadata" >&2
  exit 2
fi
out="$target/query-plans"
mkdir -p "$out" || exit 2
records=$(mktemp -d "${TMPDIR:-/tmp}/check-query-plans.XXXXXX") || exit 2
trap 'rm -rf "$records"' EXIT

echo "Running the tests with their SQL recorded (log: $out/nextest.log)"
if ! CONDUCTOR_SQL_RECORD_DIR="$records" cargo nextest run "${select[@]}" >"$out/nextest.log" 2>&1; then
  tail -n 60 "$out/nextest.log"
  echo "error: check-query-plans: the tests failed, so the plans were not checked (log: $out/nextest.log)" >&2
  exit 2
fi

# The tests of conductor-core build the binary too. Otherwise build it with the same packages, so
# that few crates are compiled again.
if [ "$has_core" = false ]; then
  cargo build "${select[@]}" -p conductor-core --features conductor-core/test-helpers \
    --bin check-query-plans || exit 2
fi

# The check finds the exceptions and the sources from the current folder, the repository root.
# "${full[@]+…}": bash 3.2 (macOS) treats an empty array as unset under `set -u`.
"$target/debug/check-query-plans" --records "$records" \
  --report "$out/report.txt" ${full[@]+"${full[@]}"}
status=$?
[ "$status" -eq 2 ] || echo "Full report: $out/report.txt"
exit "$status"

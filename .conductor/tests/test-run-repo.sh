#!/usr/bin/env bash
# run.sh --repo DIR (#3595): a downstream repo's own fixture tests run on the base's harness,
# loading lib.sh and base libraries from the base through CONDUCTOR_PIPELINE_BASE.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

RUN_SH="$TESTS_DIR/run.sh"

# make_repo [fail] — a scratch repo with one script and one test; print its path.
make_repo() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$d/.conductor/scripts" "$d/.conductor/tests"
  cat > "$d/.conductor/scripts/x.sh" <<'EOF2'
#!/usr/bin/env bash
set -u
# shellcheck source=/dev/null
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=/dev/null
source "$(lib_path lib-diff-range.sh)"
type resolve_diff_range >/dev/null && echo "loaded base lib"
EOF2
  cat > "$d/.conductor/tests/test-x.sh" <<EOF2
#!/usr/bin/env bash
set -uo pipefail
# shellcheck source=/dev/null
source "\$(d=\$(dirname "\$0"); [ -f "\$d/lib.sh" ] && echo "\$d/lib.sh" \\
  || echo "\${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/tests/lib.sh")"
case_begin "repo script loads a base library"
run_script x.sh
assert_exit 0
assert_stdout_contains "loaded base lib"
case_begin "forced result"
$([ "${1:-}" = fail ] && echo 'fail "forced"' || echo ':')
finish
EOF2
  echo "$d"
}

# run_repo ARGS... — run run.sh capturing everything, so nested PASS/FAIL lines never reach our own output.
run_repo() {
  STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" "$@" 2>&1)
  EXIT=$?
}

case_begin "a repo test runs with the base's lib.sh and libraries"
repo=$(make_repo)
run_repo --repo "$repo"
assert_exit 0
assert_stdout_contains "passed: 2, failed: 0"

case_begin "a named file resolves under the repo's tests"
repo=$(make_repo)
run_repo --repo "$repo" test-x.sh
assert_exit 0
assert_stdout_contains "== test-x.sh"

case_begin "a failing repo test makes run.sh fail"
repo=$(make_repo fail)
run_repo --repo "$repo"
assert_exit_nonzero
assert_stdout_contains "failed: 1"

case_begin "--repo on a dir without .conductor/tests fails"
run_repo --repo "$(scratch_dir)"
assert_exit_nonzero
assert_stdout_contains "no .conductor/tests"

case_begin "without --repo the pipeline variables stay unset"
t=$(scratch_dir)
cat > "$t/test-env.sh" <<'EOF2'
#!/usr/bin/env bash
[ -z "${CONDUCTOR_PIPELINE_BASE:-}" ] && [ -z "${CONDUCTOR_PIPELINE_REPO:-}" ] && echo "PASS  unset" || echo "FAIL  set"
EOF2
run_repo "$t/test-env.sh"
EXIT=$?
assert_exit 0
assert_stdout_contains "passed: 1, failed: 0"

case_begin "run.sh stopped with TERM stops the test, removes its run dir and exits 143 (#3692)"
repo=$(make_repo)
tmp=$(cd "$(scratch_dir)" && pwd)
marker="$tmp/started"
# Ends on its own after about 5s, so a run.sh that ignores TERM can't hang the suite.
cat > "$repo/.conductor/tests/test-slow.sh" <<EOF2
#!/usr/bin/env bash
touch "$marker"
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do sleep 0.25; done
echo "PASS  slow"
EOF2
env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO TMPDIR="$tmp" \
  bash "$RUN_SH" --repo "$repo" test-slow.sh >"$tmp/out" 2>&1 &
pid=$!
n=0
while [ ! -e "$marker" ] && [ "$n" -lt 100 ]; do sleep 0.1; n=$((n + 1)); done
[ -e "$marker" ] || fail "the repo test never started"
kill -TERM "$pid" 2>/dev/null
wait "$pid"
EXIT=$?
assert_exit 143
left=$(find "$tmp" -mindepth 1 -maxdepth 1 -name 'pipeline-test-run.*')
[ -z "$left" ] || fail "run dir left behind: $left"
grep 'PASS  slow' "$tmp/out" >/dev/null && fail "the test file ran to the end: $(cat "$tmp/out")"

finish

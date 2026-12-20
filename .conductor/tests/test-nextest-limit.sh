#!/usr/bin/env bash
# .config/nextest.toml's time limit (#4131), with the real nextest: a scratch crate gets a copy
# of the file with a 1-second period, so a test that sleeps forever is stopped after 5 seconds.
# Also checks nextest_failing (lib-test-when.sh) against nextest's real output, so a status
# label that a later nextest renames fails here. Skipped without `cargo nextest`; CI has it.
set -uo pipefail
source "$(dirname "$0")/lib.sh"
# shellcheck source=../scripts/lib-test-when.sh
source "$SCRIPTS/lib-test-when.sh"

CONFIG="$REPO_ROOT/.config/nextest.toml"

case_begin "the limit is 60 seconds slow, stopped after 5 periods"
grep -qxF 'slow-timeout = { period = "60s", terminate-after = 5 }' "$CONFIG" \
  || fail "no such slow-timeout in $CONFIG"
case_end

if ! cargo nextest --version >/dev/null 2>&1; then
  echo "skipped: cargo nextest is not installed, so the limit was not run"
  finish
fi

case_begin "a test that sleeps forever is stopped and named, and the other tests run"
crate=$(scratch_dir)
mkdir -p "$crate/src" "$crate/.config"
sed 's/period = "60s"/period = "1s"/' "$CONFIG" > "$crate/.config/nextest.toml"
cmp -s "$CONFIG" "$crate/.config/nextest.toml" && fail "the period was not shortened"
cat > "$crate/Cargo.toml" <<'TOML'
[package]
name = "limit-scratch"
version = "0.0.0"
edition = "2021"

[workspace]
TOML
cat > "$crate/src/lib.rs" <<'RS'
#[test]
fn a_hangs() {
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

#[test]
fn b_aborts() {
    std::process::abort();
}

#[test]
fn c_fails() {
    panic!("expected");
}

#[test]
fn d_passes() {}

#[test]
fn e_passes() {}
RS
log="$crate/nextest.log"
# One test at a time, so the tests after a_hangs only run because it was stopped.
EXIT=0
(cd "$crate" && cargo nextest run --no-fail-fast --test-threads 1 --color never \
  --target-dir "$crate/target") > "$log" 2>&1 < /dev/null || EXIT=$?
[ "$EXIT" -ne 0 ] || fail "nextest passed with a hanging test"
for t in d_passes e_passes; do
  grep -qE "^ *PASS \[.*limit-scratch $t\$" "$log" || fail "$t did not run"
done
expected='limit-scratch a_hangs (timed out)
limit-scratch b_aborts (SIGABRT)
limit-scratch c_fails'
assert_eq "$expected" "$(nextest_failing "$log")" "failing tests"
# nextest's own count: `5 tests run: 2 passed, 2 failed, 1 timed out, 0 skipped`.
counted=$(grep -E '^ *Summary \[' "$log" | grep -oE '[0-9]+ (failed|timed out)' | awk '{ n += $1 } END { print n + 0 }')
assert_eq 3 "$counted" "tests nextest counts as failed"
if [ "$CASE_FAILED" -eq 0 ]; then
  echo "      nextest, with a 1-second period:"
  grep -E '^ *(PASS|FAIL|SLOW|TERMINATING|TIMEOUT|SIG[A-Z]+|Summary) \[' "$log" | sed 's/^/      /'
else
  sed 's/^/      /' "$log"
fi

finish

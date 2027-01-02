#!/usr/bin/env bash
# .config/nextest.toml's time limit (#4131), with the real nextest: a scratch crate gets a copy
# of the file with a 1-second period, so a test that sleeps forever is stopped after 5 seconds.
# Also checks nextest_failing (lib-test-when.sh) against nextest's real output, so a status
# label that a later nextest renames fails here, and scripts/passed-tests.py against the ci
# profile's JUnit file (#4364). Skipped without `cargo nextest`; CI has it.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
# shellcheck source=../scripts/lib-test-when.sh
source "$SCRIPTS/lib-test-when.sh" || exit 1

CONFIG="$REPO_ROOT/.config/nextest.toml"

case_begin "the limit is 60 seconds slow, stopped after 5 periods"
grep -qxF 'slow-timeout = { period = "60s", terminate-after = 5 }' "$CONFIG" \
  || fail "no such slow-timeout in $CONFIG"
case_end

# CI runs the tests in three partitions, and the Test job joins their JUnit files (#4419). Each
# test is in one file only; one fails in partition 2 and one is skipped.
case_begin "passed-tests.py joins three partitions' JUnit files (#4419)"
parts=$(scratch_dir)
cat > "$parts/1.xml" <<'XML'
<testsuites><testsuite name="core">
<testcase classname="conductor-core" name="a::one"/>
<testcase classname="conductor-core" name="a::two"/>
</testsuite></testsuites>
XML
cat > "$parts/2.xml" <<'XML'
<testsuites><testsuite name="core">
<testcase classname="conductor-core" name="b::three"><failure message="boom"/></testcase>
<testcase classname="conductor-cli" name="b::four"/>
</testsuite></testsuites>
XML
cat > "$parts/3.xml" <<'XML'
<testsuites><testsuite name="server">
<testcase classname="conductor-server" name="c::five"/>
<testcase classname="conductor-server" name="c::six"><skipped/></testcase>
</testsuite></testsuites>
XML
out=$(python3 -I "$REPO_ROOT/scripts/passed-tests.py" "$parts/lists" "$parts/1.xml" "$parts/2.xml" "$parts/3.xml") \
  || fail "passed-tests.py failed on three partitions' files"
assert_eq "4 tests passed, 1 failed" "$out" "summary line"
assert_eq "conductor-cli b::four
conductor-core a::one
conductor-core a::two
conductor-server c::five" "$(cat "$parts/lists/passed-tests.txt")" "passed tests"
assert_eq "conductor-core b::three" "$(cat "$parts/lists/failed-tests.txt")" "failed tests"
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
  --profile ci --target-dir "$crate/target") > "$log" 2>&1 < /dev/null || EXIT=$?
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

# CI's test partitions run with the ci profile; the Test job makes the passed-tests artifact of
# their JUnit files, which acceptance-checks.sh takes tests from.
case_begin "the ci profile's JUnit file gives the passed and failed tests (#4364)"
lists="$crate/lists"
python3 -I "$REPO_ROOT/scripts/passed-tests.py" "$lists" "$crate/target/nextest/ci/junit.xml" >/dev/null \
  || fail "passed-tests.py failed on nextest's JUnit file"
assert_eq "limit-scratch d_passes
limit-scratch e_passes" "$(cat "$lists/passed-tests.txt")" "passed tests"
assert_eq "limit-scratch a_hangs
limit-scratch b_aborts
limit-scratch c_fails" "$(cat "$lists/failed-tests.txt")" "failed tests"

case_begin "passed-tests.py writes no list from a file it can't read (#4364)"
echo '<testsuites><testcase' > "$crate/broken.xml"
python3 -I "$REPO_ROOT/scripts/passed-tests.py" "$crate/none" "$crate/target/nextest/ci/junit.xml" "$crate/broken.xml" \
  >/dev/null 2>&1 && fail "a broken file passed"
[ ! -e "$crate/none" ] || fail "lists were written although one file is unreadable"

finish

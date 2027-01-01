#!/usr/bin/env bash
# scripts/prune-cargo-target.sh (#3685) against a scratch cargo target dir: which build units
# it deletes, dry-run, the age setting and the skip while a build holds debug/.cargo-lock.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v perl >/dev/null 2>&1 || die "perl is required"

PRUNE="$REPO_ROOT/scripts/prune-cargo-target.sh"
OLD=202001010000 # touch -t stamp, years old
H_OLD=1111111111111111
H_NEW=2222222222222222
H_MIX=3333333333333333

# old FILE... — backdate each path's mtime.
old() {
  touch -t "$OLD" "$@" || die "touch -t failed"
}

# new_target — a scratch target dir with an old unit (deps, build, .fingerprint), a recent
# unit, a mixed unit (old rlib, recent fingerprint), old unhashed entries, an old top-level
# binary and an old release/ unit; print its path.
new_target() {
  local t d
  t=$(scratch_dir)
  d="$t/debug"
  mkdir -p "$d/deps" "$d/build/old-crate-$H_OLD/out" "$d/.fingerprint/old-crate-$H_OLD" \
    "$d/.fingerprint/new_crate-$H_NEW" "$d/.fingerprint/mix-$H_MIX" "$d/build/plain-dir" \
    "$t/release/deps" || die "mkdir failed"
  echo x > "$d/deps/libold_crate-$H_OLD.rlib"
  echo x > "$d/deps/libold_crate-$H_OLD.rmeta"
  echo x > "$d/deps/old_crate-$H_OLD.d"
  echo x > "$d/build/old-crate-$H_OLD/out/gen.rs"
  echo x > "$d/.fingerprint/old-crate-$H_OLD/lib-old_crate"
  echo x > "$d/deps/libnew_crate-$H_NEW.rlib"
  echo x > "$d/.fingerprint/new_crate-$H_NEW/lib-new_crate"
  echo x > "$d/deps/libmix-$H_MIX.rlib"
  echo x > "$d/.fingerprint/mix-$H_MIX/lib-mix"
  echo x > "$d/deps/plain.txt"
  echo x > "$d/conductor-tui"
  echo x > "$t/release/deps/libold_crate-$H_OLD.rlib"
  : > "$d/.cargo-lock"
  old "$d/deps/libold_crate-$H_OLD.rlib" "$d/deps/libold_crate-$H_OLD.rmeta" \
    "$d/deps/old_crate-$H_OLD.d" "$d/build/old-crate-$H_OLD/out/gen.rs" \
    "$d/build/old-crate-$H_OLD/out" "$d/build/old-crate-$H_OLD" \
    "$d/.fingerprint/old-crate-$H_OLD/lib-old_crate" "$d/.fingerprint/old-crate-$H_OLD" \
    "$d/deps/libmix-$H_MIX.rlib" "$d/deps/plain.txt" "$d/build/plain-dir" \
    "$d/conductor-tui" "$t/release/deps/libold_crate-$H_OLD.rlib"
  echo "$t"
}

# run_prune [ENV=VAL...] -- [ARGS...] — run the prune with the given environment and
# arguments; set STDOUT, STDERR and EXIT.
run_prune() {
  local envs=() errf
  while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
    envs+=("$1")
    shift
  done
  [ "$#" -gt 0 ] && shift
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(env ${envs[@]+"${envs[@]}"} bash "$PRUNE" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# listing DIR — every path under DIR, relative and sorted.
listing() {
  (cd "$1" && find . -mindepth 1 -print | LC_ALL=C sort)
}

# assert_old_unit_present T — fail unless the old unit's entries are still there.
assert_old_unit_present() {
  local d="$1/debug"
  [ -e "$d/deps/libold_crate-$H_OLD.rlib" ] || fail "old rlib deleted"
  [ -d "$d/build/old-crate-$H_OLD" ] || fail "old build dir deleted"
  [ -d "$d/.fingerprint/old-crate-$H_OLD" ] || fail "old fingerprint deleted"
}

case_begin "deletes only the old unit, keeps recent, mixed, unhashed, binaries and release/"
t=$(new_target)
d="$t/debug"
run_prune -- --target-dir "$t"
assert_exit 0
for p in "deps/libold_crate-$H_OLD.rlib" "deps/libold_crate-$H_OLD.rmeta" "deps/old_crate-$H_OLD.d" \
  "build/old-crate-$H_OLD" ".fingerprint/old-crate-$H_OLD"; do
  [ ! -e "$d/$p" ] || fail "old entry kept: $p"
done
for p in "deps/libnew_crate-$H_NEW.rlib" ".fingerprint/new_crate-$H_NEW" "deps/libmix-$H_MIX.rlib" \
  ".fingerprint/mix-$H_MIX" "deps/plain.txt" "build/plain-dir" "conductor-tui" ".cargo-lock"; do
  [ -e "$d/$p" ] || fail "entry deleted: $p"
done
[ -e "$t/release/deps/libold_crate-$H_OLD.rlib" ] || fail "release/ entry deleted"
assert_stdout_contains "Pruned 5 build artifacts older than 14 days"
assert_stdout_contains "freed "
assert_stdout_contains "old_crate"
assert_stdout_not_contains "new_crate"

case_begin "a second run finds nothing to prune"
run_prune -- --target-dir "$t"
assert_exit 0
assert_stdout_contains "nothing older than 14 days to prune"

case_begin "every unit older than the cutoff: all of them are pruned (no recent build)"
t=$(new_target)
d="$t/debug"
# Age everything, so the list of recently used hashes is empty.
# shellcheck disable=SC2046
old $(find "$t" -mindepth 1 -print)
run_prune -- --target-dir "$t"
assert_exit 0
for p in "deps/libold_crate-$H_OLD.rlib" "build/old-crate-$H_OLD" ".fingerprint/old-crate-$H_OLD" \
  "deps/libnew_crate-$H_NEW.rlib" ".fingerprint/new_crate-$H_NEW" "deps/libmix-$H_MIX.rlib" \
  ".fingerprint/mix-$H_MIX"; do
  [ ! -e "$d/$p" ] || fail "old entry kept: $p"
done
for p in "deps/plain.txt" "build/plain-dir" "conductor-tui" ".cargo-lock"; do
  [ -e "$d/$p" ] || fail "entry deleted: $p"
done
[ -e "$t/release/deps/libold_crate-$H_OLD.rlib" ] || fail "release/ entry deleted"
assert_stdout_contains "Pruned 9 build artifacts older than 14 days"

case_begin "--dry-run deletes nothing and says what it would prune"
t=$(new_target)
before=$(listing "$t")
run_prune -- --target-dir "$t" --dry-run
assert_exit 0
assert_eq "$before" "$(listing "$t")" "tree"
assert_stdout_contains "Would prune 5 build artifacts"

case_begin "CARGO_TARGET_DIR picks the target dir"
t=$(new_target)
run_prune CARGO_TARGET_DIR="$t" --
assert_exit 0
[ ! -e "$t/debug/deps/libold_crate-$H_OLD.rlib" ] || fail "old rlib kept"
assert_stdout_contains "Pruned 5"

case_begin "CONDUCTOR_CARGO_PRUNE_DAYS=0 and =off prune nothing and print nothing"
t=$(new_target)
before=$(listing "$t")
for v in 0 off; do
  run_prune CONDUCTOR_CARGO_PRUNE_DAYS="$v" -- --target-dir "$t"
  assert_exit 0
  assert_eq "" "$STDOUT" "stdout for $v"
done
assert_eq "$before" "$(listing "$t")" "tree"

case_begin "an invalid age exits 2 and deletes nothing"
t=$(new_target)
before=$(listing "$t")
run_prune CONDUCTOR_CARGO_PRUNE_DAYS=soon -- --target-dir "$t"
assert_exit 2
assert_stderr_contains "soon"
run_prune -- --target-dir "$t" --days -3
assert_exit 2
assert_eq "$before" "$(listing "$t")" "tree"

case_begin "--days beats CONDUCTOR_CARGO_PRUNE_DAYS"
t=$(new_target)
run_prune CONDUCTOR_CARGO_PRUNE_DAYS=0 -- --target-dir "$t" --days 30
assert_exit 0
assert_stdout_contains "older than 30 days"
[ ! -e "$t/debug/deps/libold_crate-$H_OLD.rlib" ] || fail "old rlib kept"
# A huge age keeps everything.
t=$(new_target)
run_prune CONDUCTOR_CARGO_PRUNE_DAYS=7 -- --target-dir "$t" --days 100000
assert_exit 0
assert_stdout_contains "nothing older than 100000 days"
assert_old_unit_present "$t"

case_begin "a target dir without debug/ exits 0 silently"
t=$(scratch_dir)
mkdir -p "$t/release"
run_prune -- --target-dir "$t"
assert_exit 0
assert_eq "" "$STDOUT" "stdout"
run_prune -- --target-dir "$t/missing"
assert_exit 0
assert_eq "" "$STDOUT" "stdout"

case_begin "a build holding debug/.cargo-lock makes the prune skip"
t=$(new_target)
before=$(listing "$t")
ready="$TEST_TMP/lock-ready"
rm -f "$ready"
perl -MFcntl=:flock -e '
  open(my $fh, ">>", $ARGV[0]) or die;
  flock($fh, LOCK_EX) or die;
  open(my $r, ">", $ARGV[1]) or die; close $r;
  sleep 30;
' "$t/debug/.cargo-lock" "$ready" &
holder=$!
for _ in $(seq 1 100); do
  [ -e "$ready" ] && break
  sleep 0.1
done
[ -e "$ready" ] || fail "lock holder never got the lock"
run_prune -- --target-dir "$t"
kill "$holder" 2>/dev/null
wait "$holder" 2>/dev/null
assert_exit 0
assert_stdout_contains "in use by a cargo build; skipping prune"
assert_eq "$before" "$(listing "$t")" "tree"

case_begin "the lock is released after the prune, so the next run prunes"
run_prune -- --target-dir "$t"
assert_exit 0
assert_stdout_contains "Pruned 5"

finish

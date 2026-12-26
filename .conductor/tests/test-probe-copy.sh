#!/usr/bin/env bash
# verify-acceptance's warm probes (#4194), with the real cargo: the steps the brief gives for
# a probe that needs a changed tree. A scratch repo holds a cargo workspace whose `app` crate
# depends on library crates kept outside the checkout (stand-ins for registry crates, so no
# network). After a cold build, a probe worktree is added with `git worktree add --detach`,
# the [acceptance] probe_copy folders are copied in with the brief's platform command, `app`
# is edited and the probe is built. Prints the cold and probe `Compiling` counts. Skipped
# without cargo; CI has it. Builds a cargo fixture, so the pipeline base leaves it out. The
# fixture's files are dated years back before the cold build, so a clock that steps back
# can't make cargo think they changed after it (#4468).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

if ! command -v cargo >/dev/null 2>&1; then
  echo "skipped: cargo is not installed, so no probe was built"
  finish
fi

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.37.3 or later"
# shellcheck source=../scripts/lib-verify-config.sh
source "$SCRIPTS/lib-verify-config.sh"

# The fixture's own target/ in each tree, whatever the developer's environment says.
unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR
export CARGO_TERM_COLOR=never CARGO_TERM_PROGRESS_WHEN=never

LIBS="lib1 lib2 lib3 lib4 lib5"

# touch -t stamp, years old. Cargo rebuilds a path crate whose sources are newer than its last
# build; a clock that steps back between writing a file and building it makes a fresh file look
# newer, and the probe would rebuild the outside crates (#4468).
OLD=202001010000

# The crates outside the checkout, at one absolute path both trees name.
EXTERNAL=$(scratch_dir)
for l in $LIBS; do
  mkdir -p "$EXTERNAL/$l/src"
  printf '[package]\nname = "%s"\nversion = "0.1.0"\nedition = "2021"\n' "$l" > "$EXTERNAL/$l/Cargo.toml"
  printf 'pub fn value() -> u32 {\n    %s\n}\n' "${l#lib}" > "$EXTERNAL/$l/src/lib.rs"
done
find "$EXTERNAL" -type f -exec touch -t "$OLD" {} + || die "touch -t failed"

# new_fixture CONFIG — a committed cargo workspace with .conductor/verify.toml holding CONFIG
# (no file for NONE); sets REPO.
new_fixture() {
  REPO=$(scratch_repo)
  mkdir -p "$REPO/app/src" "$REPO/.conductor"
  printf '[workspace]\nmembers = ["app"]\nresolver = "2"\n' > "$REPO/Cargo.toml"
  {
    printf '[package]\nname = "app"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n'
    for l in $LIBS; do printf '%s = { path = "%s" }\n' "$l" "$EXTERNAL/$l"; done
  } > "$REPO/app/Cargo.toml"
  {
    printf 'pub fn total() -> u32 {\n    0'
    for l in $LIBS; do printf ' + %s::value()' "$l"; done
    printf '\n}\n'
  } > "$REPO/app/src/lib.rs"
  printf 'target/\n' > "$REPO/.gitignore"
  [ "$1" = NONE ] || printf '%s\n' "$1" > "$REPO/.conductor/verify.toml"
  (cd "$REPO" && cargo generate-lockfile --offline -q) || die "cargo generate-lockfile failed"
  git -C "$REPO" add -A
  git -C "$REPO" commit -q -m fixture
  find "$REPO" -path "$REPO/.git" -prune -o -type f -exec touch -t "$OLD" {} + \
    || die "touch -t failed"
}

# tree_snapshot DIR — one sorted `<path> <size> <mtime>` line per file under DIR, to compare a
# tree before and after without comparing against the clock.
tree_snapshot() {
  {
    find "$1" -type f -exec stat -c '%n %s %.9Y' {} + 2>/dev/null \
      || find "$1" -type f -exec stat -f '%N %z %Fm' {} +
  } | LC_ALL=C sort
}

# compiling DIR — build DIR offline; print the number of crates cargo compiled.
compiling() {
  local log
  log=$(cd "$1" && cargo build --offline 2>&1) || die "cargo build in $1 failed: $log"
  printf '%s\n' "$log" | grep -c '^ *Compiling '
}

# probe_copy SRC DST — the brief's copy: an APFS clone on macOS, else a reflink where the
# filesystem has one, else a plain copy; -p keeps the output's modification times.
probe_copy() {
  mkdir -p "$(dirname "$2")"
  if [ "$(uname)" = Darwin ]; then
    cp -c -R -p "$1" "$2"
  else
    cp -R -p --reflink=auto "$1" "$2" 2>/dev/null || { rm -rf "$2"; cp -R -p "$1" "$2"; }
  fi
}

# probe — the brief's steps from $REPO, after its cold build: add a detached worktree under
# $TMPDIR, copy each listed path that exists, edit app, build. Sets PROBE_COUNT, PROBE_LOG
# and PROBE_COPIED, then removes the worktree and its temp dir.
probe() {
  local parent tree p
  parent=$(mktemp -d "${TMPDIR:-/tmp}/probe.XXXXXX") || die "mktemp failed"
  tree="$parent/tree"
  git -C "$REPO" worktree add -q --detach "$tree" HEAD || die "git worktree add failed"
  (
    cd "$REPO" || exit 1
    vc_load || { echo "vc_load: $VC_ERROR" >&2; exit 1; }
    printf '%s\n' "$VC_ACCEPTANCE_PROBE_COPY"
  ) > "$parent/list" || die "could not read [acceptance] probe_copy"
  PROBE_COPIED=""
  while IFS= read -r p; do
    [ -n "$p" ] && [ -e "$REPO/$p" ] || continue
    probe_copy "$REPO/$p" "$tree/$p" || die "copy of $p failed"
    PROBE_COPIED="$PROBE_COPIED$p "
  done < "$parent/list"
  printf 'pub fn probe() -> u32 {\n    total() + 1\n}\n' >> "$tree/app/src/lib.rs"
  PROBE_LOG=$(cd "$tree" && cargo build --offline 2>&1) || die "probe build failed: $PROBE_LOG"
  PROBE_COUNT=$(printf '%s\n' "$PROBE_LOG" | grep -c '^ *Compiling ')
  git -C "$REPO" worktree remove --force "$tree"
  rm -rf "$parent"
  git -C "$REPO" worktree prune
}

case_begin "with probe_copy = [\"target\"] the probe reuses the outside crates and rebuilds app"
new_fixture '[acceptance]
probe_copy = ["target"]'
cold=$(compiling "$REPO")
assert_eq 6 "$cold" "cold Compiling lines"
tree_snapshot "$REPO/target" > "$TEST_TMP/target-before"
grep -q "^$REPO/target/[^ ]* [0-9]* [0-9.]*$" "$TEST_TMP/target-before" \
  || die "the snapshot of the repo's own target is empty or not stat output: $(head -n 3 "$TEST_TMP/target-before")"
probe
echo "cold=$cold probe=$PROBE_COUNT"
assert_eq "target " "$PROBE_COPIED" "copied paths"
[ "$PROBE_COUNT" -lt "$cold" ] || fail "the probe compiled $PROBE_COUNT crates, not fewer than the cold $cold"
grep -q '^ *Compiling app ' <<< "$PROBE_LOG" || fail "app was not recompiled after the edit: $PROBE_LOG"
grep -q '^ *Compiling lib' <<< "$PROBE_LOG" && fail "an outside crate was recompiled: $PROBE_LOG"
changed=$(tree_snapshot "$REPO/target" | LC_ALL=C comm -13 "$TEST_TMP/target-before" - | head -n 5)
assert_eq "" "$changed" "files the probe changed in the repo's own target"
assert_eq 1 "$(git -C "$REPO" worktree list | wc -l | tr -d ' ')" "worktrees after cleanup"
assert_eq "" "$(git -C "$REPO" status --porcelain)" "the repo's working tree"

case_begin "without the setting nothing is copied and the probe builds cold"
new_fixture NONE
cold=$(compiling "$REPO")
probe
assert_eq "" "$PROBE_COPIED" "copied paths"
assert_eq "$cold" "$PROBE_COUNT" "probe Compiling lines"
assert_eq 1 "$(git -C "$REPO" worktree list | wc -l | tr -d ' ')" "worktrees after cleanup"

case_begin "a listed path that is missing is skipped"
new_fixture '[acceptance]
probe_copy = ["build/DerivedData", "target"]'
cold=$(compiling "$REPO")
probe
assert_eq "target " "$PROBE_COPIED" "copied paths"
[ "$PROBE_COUNT" -lt "$cold" ] || fail "the probe compiled $PROBE_COUNT crates, not fewer than the cold $cold"

finish

#!/usr/bin/env bash
# verify-acceptance's warm probes (#4194, #4563), with the real cargo and the real probe-copy.sh,
# the script the brief runs for a probe that needs a changed tree. A scratch repo holds a cargo
# workspace whose `app` crate depends on library crates kept outside the checkout (stand-ins for
# registry crates, so no network). After a cold build, a probe worktree is added with
# `git worktree add --detach`, probe-copy.sh warms it from [acceptance] probe_copy, `app` is
# edited and the probe is built. Prints the cold and probe `Compiling` counts.
# probe-copy.sh copies only by clone. Stand-in `cp` commands put first on PATH cover what the
# test's file system may not offer: one that drops the clone option and copies plainly (used
# only when the real cp can't clone here, as on ext4), one that refuses the option, and one
# that clones the one-file check but fails partway through a folder.
# Skipped without cargo; CI has it. Builds a cargo fixture, so the pipeline base leaves it out.
# The fixture's files are dated years back before the cold build, so a clock that steps back
# can't make cargo think they changed after it (#4468).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

if ! command -v cargo >/dev/null 2>&1; then
  echo "skipped: cargo is not installed, so no probe was built"
  finish
fi

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.37.3 or later"
# shellcheck source=../scripts/lib-verify-config.sh
source "$SCRIPTS/lib-verify-config.sh" || exit 1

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

# rel_snapshot DIR — one sorted `<relative path> <size> <mtime in seconds>` line per file under
# DIR, to compare two trees' files and modification times.
rel_snapshot() {
  (
    cd "$1" || exit 1
    find . -type f -exec stat -c '%n %s %Y' {} + 2>/dev/null \
      || find . -type f -exec stat -f '%N %z %m' {} +
  ) | LC_ALL=C sort
}

# The stand-in cp commands, each named cp in a folder of its own. Each logs its arguments to
# $CP_LOG, and ends by running the real cp without -c and --reflink=*:
#   clone    copies plainly, as if it had cloned
#   refuse   refuses -c and --reflink=* like a cp that doesn't know them
#   nospace  fails a clone with a full-disk error, not an unsupported one
#   partway  passes the one-file clone check; a -R copy copies one file, then fails
REAL_CP=$(command -v cp) || die "no cp on PATH"
CP_LOG="$TEST_TMP/cp-log"
export REAL_CP CP_LOG
STANDINS=$(scratch_dir)
for mode in clone refuse partway nospace; do
  mkdir -p "$STANDINS/$mode"
  printf '#!/usr/bin/env bash\nMODE=%s\n' "$mode" > "$STANDINS/$mode/cp"
  cat >> "$STANDINS/$mode/cp" <<'S'
printf '%s\n' "$*" >> "$CP_LOG"
args=()
clone=0
tree=0
for a in "$@"; do
  case "$a" in
    -c | --reflink=*) clone=1 ;;
    -R) tree=1; args+=("$a") ;;
    *) args+=("$a") ;;
  esac
done
if [ "$MODE" = refuse ] && [ "$clone" = 1 ]; then
  echo "cp: unrecognized option '--reflink=always'" >&2
  exit 1
fi
if [ "$MODE" = nospace ] && [ "$clone" = 1 ]; then
  echo "cp: error writing '$*': No space left on device" >&2
  exit 1
fi
if [ "$MODE" = partway ] && [ "$tree" = 1 ]; then
  n=${#args[@]}
  src=${args[$((n - 2))]}
  dst=${args[$((n - 1))]}
  mkdir -p "$dst" || exit 1
  f=$(cd "$src" && find . -type f | head -n 1)
  if [ -n "$f" ]; then
    mkdir -p "$dst/$(dirname "$f")" && "$REAL_CP" -p "$src/$f" "$dst/$f" \
      && echo "partial $dst/$f" >> "$CP_LOG"
  fi
  echo "cp: error writing '$dst/$f': No space left on device" >&2
  exit 1
fi
exec "$REAL_CP" ${args[@]+"${args[@]}"}
S
  chmod +x "$STANDINS/$mode/cp"
done

# Whether the real cp clones from this test's files into a probe's temp folder: if it can't, the
# clone stand-in takes its place in the cases that need a clone.
clone_src=$(scratch_dir)
clone_dst=$(mktemp -d "${TMPDIR:-/tmp}/probe-clone-check.XXXXXX") || die "mktemp failed"
echo check > "$clone_src/f"
if [ "$(uname)" = Darwin ]; then clone_flag=-c; else clone_flag=--reflink=always; fi
if cp "$clone_flag" "$clone_src/f" "$clone_dst/f" 2>/dev/null; then
  CLONE_CP=""
  echo "the real cp clones here"
else
  CLONE_CP="$STANDINS/clone"
  echo "the real cp can't clone here: the clone stand-in copies plainly in its place"
fi
rm -rf "$clone_dst"

# probe [CP_DIR] — the brief's steps from $REPO, after its cold build: add a detached worktree
# under $TMPDIR, run probe-copy.sh (with CP_DIR first on PATH, when given), edit app, build.
# Sets COPY_OUT, COPY_ERR and COPY_EXIT (the script's), PROBE_HAS_TARGET (0 or 1),
# $TEST_TMP/probe-target (rel_snapshot of the probe's target before its build, empty without
# one), LEFTOVER (clone-check files left in the probe or the repo), PROBE_COUNT and PROBE_LOG,
# then removes the worktree and its temp dir.
probe() {
  local parent tree path_env="$PATH"
  parent=$(mktemp -d "${TMPDIR:-/tmp}/probe.XXXXXX") || die "mktemp failed"
  tree="$parent/tree"
  git -C "$REPO" worktree add -q --detach "$tree" HEAD || die "git worktree add failed"
  [ -z "${1:-}" ] || path_env="$1:$PATH"
  : > "$CP_LOG"
  COPY_OUT=$(PATH="$path_env" bash "$SCRIPTS/probe-copy.sh" "$REPO" "$tree" 2> "$parent/err")
  COPY_EXIT=$?
  COPY_ERR=$(cat "$parent/err")
  rm -f "$parent/err"
  if [ -e "$tree/target" ]; then
    PROBE_HAS_TARGET=1
    rel_snapshot "$tree/target" > "$TEST_TMP/probe-target"
  else
    PROBE_HAS_TARGET=0
    : > "$TEST_TMP/probe-target"
  fi
  LEFTOVER=$(find "$tree" "$REPO" -maxdepth 1 -name '.probe-copy-clone.*')
  printf 'pub fn probe() -> u32 {\n    total() + 1\n}\n' >> "$tree/app/src/lib.rs"
  PROBE_LOG=$(cd "$tree" && cargo build --offline 2>&1) || die "probe build failed: $PROBE_LOG"
  PROBE_COUNT=$(printf '%s\n' "$PROBE_LOG" | grep -c '^ *Compiling ')
  git -C "$REPO" worktree remove --force "$tree"
  rm -rf "$parent"
  git -C "$REPO" worktree prune
}

# assert_exit_of_copy CODE — probe-copy.sh's exit in the last probe.
assert_exit_of_copy() {
  [ "$COPY_EXIT" -eq "$1" ] || fail "probe-copy.sh exit: expected $1, got $COPY_EXIT; stderr: $COPY_ERR"
}

# assert_clean — the probe is gone, and the repo has no change and no clone-check file.
assert_clean() {
  assert_eq "" "$LEFTOVER" "clone-check files left in the probe or the repo"
  assert_eq 1 "$(git -C "$REPO" worktree list | wc -l | tr -d ' ')" "worktrees after cleanup"
  assert_eq "" "$(git -C "$REPO" status --porcelain)" "the repo's working tree"
}

NOT_COPIED="probe-copy: target not copied: this file system can't clone, so the probe builds from nothing"

case_begin "with a clone the listed target is copied with its modification times, and the probe rebuilds only app"
new_fixture '[acceptance]
probe_copy = ["target"]'
cold=$(compiling "$REPO")
assert_eq 6 "$cold" "cold Compiling lines"
tree_snapshot "$REPO/target" > "$TEST_TMP/target-before"
grep -q "^$REPO/target/[^ ]* [0-9]* [0-9.]*$" "$TEST_TMP/target-before" \
  || die "the snapshot of the repo's own target is empty or not stat output: $(head -n 3 "$TEST_TMP/target-before")"
rel_snapshot "$REPO/target" > "$TEST_TMP/repo-target"
probe "$CLONE_CP"
echo "cold=$cold probe=$PROBE_COUNT"
assert_exit_of_copy 0
assert_eq "probe-copy: target cloned" "$COPY_OUT" "probe-copy.sh output"
[ -z "$CLONE_CP" ] || grep -q -- '-R -p --reflink=always\|-c -R -p' "$CP_LOG" \
  || fail "probe-copy.sh made no clone of the folder: $(cat "$CP_LOG")"
[ -s "$TEST_TMP/probe-target" ] || fail "the probe has no target after the copy"
diff_lines=$(diff "$TEST_TMP/repo-target" "$TEST_TMP/probe-target" | head -n 5)
assert_eq "" "$diff_lines" "files, sizes and modification times that differ between the repo's target and the probe's"
assert_eq 1 "$PROBE_COUNT" "probe Compiling lines"
grep -q '^ *Compiling app ' <<< "$PROBE_LOG" || fail "app was not recompiled after the edit: $PROBE_LOG"
grep -q '^ *Compiling lib' <<< "$PROBE_LOG" && fail "an outside crate was recompiled: $PROBE_LOG"
changed=$(tree_snapshot "$REPO/target" | LC_ALL=C comm -13 "$TEST_TMP/target-before" - | head -n 5)
assert_eq "" "$changed" "files the probe changed in the repo's own target"
assert_clean

case_begin "without a clone nothing is copied, the line is printed, the exit is 0 and the probe builds cold"
new_fixture '[acceptance]
probe_copy = ["target"]'
cold=$(compiling "$REPO")
probe "$STANDINS/refuse"
assert_exit_of_copy 0
assert_eq "$NOT_COPIED" "$COPY_OUT" "probe-copy.sh output"
assert_eq "" "$COPY_ERR" "probe-copy.sh stderr"
assert_eq 0 "$PROBE_HAS_TARGET" "a target in the probe"
assert_eq 1 "$(grep -c . "$CP_LOG")" "cp calls (the one-file clone check only)"
assert_eq "$cold" "$PROBE_COUNT" "probe Compiling lines"
assert_clean

case_begin "a clone check that fails for another reason than the file system says why"
new_fixture '[acceptance]
probe_copy = ["target"]'
cold=$(compiling "$REPO")
probe "$STANDINS/nospace"
assert_exit_of_copy 0
case "$COPY_OUT" in
  "$NOT_COPIED (the clone check failed: cp: error writing"*"No space left on device)") ;;
  *) fail "probe-copy.sh output: $COPY_OUT" ;;
esac
assert_eq 0 "$PROBE_HAS_TARGET" "a target in the probe"
assert_clean

case_begin "a clone check whose temp file can't be made says why"
new_fixture '[acceptance]
probe_copy = ["target"]'
BADMK="$(scratch_dir)"
printf '#!/usr/bin/env bash\ncase "$*" in *.probe-copy-clone.*) echo "mktemp: failed to create file: Read-only file system" >&2; exit 1 ;; esac\nexec %s "$@"\n' "$(command -v mktemp)" > "$BADMK/mktemp"
chmod +x "$BADMK/mktemp"
cold=$(compiling "$REPO")
probe "$BADMK"
assert_exit_of_copy 0
assert_eq "$NOT_COPIED (the clone check failed: mktemp: failed to create file: Read-only file system)" "$COPY_OUT" "probe-copy.sh output"
assert_eq 0 "$PROBE_HAS_TARGET" "a target in the probe"
assert_clean

case_begin "when the clone fails partway nothing of the path is left in the probe"
new_fixture '[acceptance]
probe_copy = ["target"]'
cold=$(compiling "$REPO")
probe "$STANDINS/partway"
assert_exit_of_copy 0
grep -q '^partial ' "$CP_LOG" || fail "the stand-in copied nothing before it failed: $(cat "$CP_LOG")"
case "$COPY_OUT" in
  "probe-copy: target not copied: the clone failed partway, so the probe builds it from nothing (cp: error writing"*) ;;
  *) fail "probe-copy.sh output: $COPY_OUT" ;;
esac
assert_eq 0 "$PROBE_HAS_TARGET" "a target in the probe"
assert_eq "$cold" "$PROBE_COUNT" "probe Compiling lines"
assert_clean

case_begin "without the setting nothing is copied, cp isn't called and the probe builds cold"
new_fixture NONE
cold=$(compiling "$REPO")
probe "$STANDINS/refuse"
assert_exit_of_copy 0
assert_eq "" "$COPY_OUT" "probe-copy.sh output"
assert_eq "" "$(cat "$CP_LOG")" "cp calls"
assert_eq 0 "$PROBE_HAS_TARGET" "a target in the probe"
assert_eq "$cold" "$PROBE_COUNT" "probe Compiling lines"
assert_clean

case_begin "a listed path that is missing is skipped"
new_fixture '[acceptance]
probe_copy = ["build/DerivedData", "target"]'
cold=$(compiling "$REPO")
probe "$CLONE_CP"
assert_exit_of_copy 0
assert_eq "probe-copy: target cloned" "$COPY_OUT" "probe-copy.sh output"
assert_eq 1 "$PROBE_HAS_TARGET" "a target in the probe"
[ "$PROBE_COUNT" -lt "$cold" ] || fail "the probe compiled $PROBE_COUNT crates, not fewer than the cold $cold"
assert_clean

case_begin "probe-copy.sh refuses wrong usage with exit 2"
PATH="$STANDINS/refuse:$PATH" bash "$SCRIPTS/probe-copy.sh" "$TEST_TMP" > /dev/null 2>&1
assert_eq 2 "$?" "exit with one argument"
PATH="$STANDINS/refuse:$PATH" bash "$SCRIPTS/probe-copy.sh" "$TEST_TMP" "$TEST_TMP/none" > /dev/null 2>&1
assert_eq 2 "$?" "exit with a probe that isn't a folder"

finish

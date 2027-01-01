#!/usr/bin/env bash
# paired-start-switch.sh (#4389): the switch to the library's release branch. A lock with only the
# library's entries changed is accepted and committed; one where another package moved is refused
# with the files put back; an added package is allowed and listed; a second run, and a second dry
# run, change nothing. `cargo` and `gh` are stubs; git is real. Not in the pipeline base, like the
# script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

export GH_RETRY_DELAYS=0

SHA=abcdefabcdefabcdefabcdefabcdefabcdefabcd
CRATES_IO="registry+https://github.com/rust-lang/crates.io-index"
TAG_SOURCE="git+https://github.com/acme/runkon?tag=runkon-flow-v0.26.0-alpha#0123456"
BRANCH_SOURCE="git+https://github.com/acme/runkon?branch=release%2F0.27.0-alpha#$SHA"

BIN=$(scratch_dir)
# cargo: `metadata --locked` refuses while $STUB_DIR/refuse_locked exists; `metadata` without it
# copies next.lock over Cargo.lock, as a resolve would, and lets --locked pass from then on.
cat > "$BIN/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $*" >> "$STUB_DIR/calls"
[ "$CONDUCTOR_HOME" != "$REAL_HOME" ] || { echo "cargo stub: the real CONDUCTOR_HOME" >&2; exit 1; }
case "$*" in
  "metadata --locked --format-version 1")
    [ ! -f "$STUB_DIR/refuse_locked" ] || { echo "error: the lock file Cargo.lock needs to be updated" >&2; exit 101; } ;;
  "metadata --format-version 1")
    [ ! -f "$STUB_DIR/next.lock" ] || cp "$STUB_DIR/next.lock" Cargo.lock
    rm -f "$STUB_DIR/refuse_locked" ;;
  *) echo "cargo stub: unexpected call: $*" >&2; exit 1 ;;
esac
echo '{}'
STUB
cat > "$BIN/gh" <<STUB
#!/usr/bin/env bash
echo "gh \$*" >> "\$STUB_DIR/calls"
case "\$*" in
  "api repos/acme/runkon/commits/release%2F0.27.0-alpha --jq .sha") echo $SHA ;;
  *) echo "gh stub: unexpected call: \$*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/cargo" "$BIN/gh"

ROOT_TOML='[workspace]
members = ["core"]

[workspace.package]
version = "0.45.1"
'
CORE_TOML='[package]
name = "core"

[dependencies]
runkon-flow = { version = "0.26.0-alpha", features = ["sqlite"] }
runkon-sql-check = { version = "0.26.0-alpha", optional = true }
windows-sys = "0.52"

[dev-dependencies]
runkon-test-support = { git = "https://github.com/acme/runkon", tag = "runkon-flow-v0.26.0-alpha" }'

# base_lock — the lock on main: two crates.io runkon crates, a tag copy of runkon-sql-check that
# runkon-test-support brought in, and one other package.
base_lock() {
  cat <<LOCK
version = 4

[[package]]
name = "core"
version = "0.1.0"
dependencies = [
 "runkon-flow",
 "runkon-sql-check 0.26.0-alpha (registry+https://github.com/rust-lang/crates.io-index)",
 "runkon-test-support",
 "windows-sys",
]

[[package]]
name = "runkon-flow"
version = "0.26.0-alpha"
source = "$CRATES_IO"
checksum = "f1"

[[package]]
name = "runkon-sql-check"
version = "0.26.0-alpha"
source = "$CRATES_IO"
checksum = "s1"

[[package]]
name = "runkon-sql-check"
version = "0.26.0-alpha"
source = "$TAG_SOURCE"

[[package]]
name = "runkon-test-support"
version = "0.26.0-alpha"
source = "$TAG_SOURCE"
dependencies = [
 "runkon-sql-check 0.26.0-alpha (git+https://github.com/acme/runkon?tag=runkon-flow-v0.26.0-alpha)",
]

[[package]]
name = "windows-sys"
version = "${1:-0.52.0}"
source = "$CRATES_IO"
checksum = "${2:-w1}"
LOCK
}
# switched_lock [WINDOWS_VERSION WINDOWS_SUM] — the lock after the switch: the library's packages
# on the branch with no checksum, one runkon-sql-check, and windows-sys as it was.
switched_lock() {
  cat <<LOCK
version = 4

[[package]]
name = "core"
version = "0.1.0"
dependencies = [
 "runkon-flow",
 "runkon-sql-check",
 "runkon-test-support",
 "windows-sys",
]

[[package]]
name = "runkon-flow"
version = "0.26.0-alpha"
source = "$BRANCH_SOURCE"

[[package]]
name = "runkon-sql-check"
version = "0.26.0-alpha"
source = "$BRANCH_SOURCE"

[[package]]
name = "runkon-test-support"
version = "0.26.0-alpha"
source = "$BRANCH_SOURCE"
dependencies = [
 "runkon-sql-check",
]

[[package]]
name = "windows-sys"
version = "${1:-0.52.0}"
source = "$CRATES_IO"
checksum = "${2:-w1}"
LOCK
}

setup() {
  local seed
  STUB_DIR=$(scratch_dir)
  REAL_HOME=$(scratch_dir)
  export STUB_DIR REAL_HOME
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  git -C "$ORIGIN" symbolic-ref HEAD refs/heads/main
  seed=$(scratch_repo)
  printf '%s' "$ROOT_TOML" > "$seed/Cargo.toml"
  mkdir -p "$seed/core"
  printf '%s\n' "$CORE_TOML" > "$seed/core/Cargo.toml"
  base_lock > "$seed/Cargo.lock"
  git -C "$seed" add -A && git -C "$seed" commit -q -m init
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" push -q origin main main:release/0.46.0 2>/dev/null || die "push failed"
  WT=$(scratch_dir)
  git clone -q "$ORIGIN" "$WT" 2>/dev/null || die "clone failed"
  cd "$WT" || die "cd failed"
  git checkout -q -b chore/paired-start-0.46.0 origin/release/0.46.0
  BASE_SHA=$(git rev-parse HEAD)
}
switch() { # [ENV=VAL...]
  run_script paired-start-switch.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$REAL_HOME" LIBRARY=runkon \
    LIBRARY_VERSION=0.27.0-alpha LIBRARY_REPO=acme/runkon HOST_VERSION=0.46.0 DRY_RUN=false "$@"
}
commits() { git rev-list --count "$BASE_SHA..HEAD"; }

case_begin "step 3: a lock with only the library's entries changed is accepted and committed"
setup
switch
assert_exit 0
assert_eq 1 "$(commits)" "commits"
assert_eq "build: take runkon from its release/0.27.0-alpha branch" "$(git log -1 --format=%s)" "subject"
assert_eq "$(switched_lock)" "$(cat Cargo.lock)" "Cargo.lock"
assert_eq "" "$(git status --porcelain)" "the worktree"
assert_jq ".paired_library_sha == \"$SHA\" and .paired_lock_added == \"\""
grep -xF '[patch.crates-io]' Cargo.toml >/dev/null || fail "no [patch.crates-io] in Cargo.toml"
for crate in runkon-flow runkon-sql-check; do
  grep -xF "$crate = { git = \"https://github.com/acme/runkon\", branch = \"release/0.27.0-alpha\" }" Cargo.toml >/dev/null \
    || fail "no patch entry for $crate: $(cat Cargo.toml)"
done
grep -F 'runkon-test-support =' Cargo.toml >/dev/null && fail "runkon-test-support is patched, but it isn't on crates.io"
grep -F "# runkon's unreleased 0.27.0-alpha" Cargo.toml >/dev/null || fail "the section has no comment"
grep -xF 'runkon-test-support = { git = "https://github.com/acme/runkon", branch = "release/0.27.0-alpha" }' core/Cargo.toml >/dev/null \
  || fail "runkon-test-support isn't on the branch: $(cat core/Cargo.toml)"
grep -xF 'runkon-flow = { version = "0.26.0-alpha", features = ["sqlite"] }' core/Cargo.toml >/dev/null \
  || fail "a version requirement changed: $(cat core/Cargo.toml)"
assert_eq 0 "$(grep -c '^cargo metadata --format-version 1$' "$STUB_DIR/calls")" "unlocked resolves"
grep -F 'cargo update' "$STUB_DIR/calls" >/dev/null && fail "cargo update ran"

case_begin "step 3: a lock where another package moved is refused, with the files put back"
setup
touch "$STUB_DIR/refuse_locked"
switched_lock 0.52.1 w2 > "$STUB_DIR/next.lock"
switch
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: Cargo.lock changed packages that aren't runkon's: windows-sys"
assert_eq 0 "$(commits)" "commits"
assert_eq "" "$(git status --porcelain)" "the worktree"

case_begin "step 3: a package that a library crate on the branch needs is allowed, and listed"
setup
touch "$STUB_DIR/refuse_locked"
{ switched_lock; printf '\n[[package]]\nname = "socket2"\nversion = "0.5.7"\nsource = "%s"\nchecksum = "k1"\n' "$CRATES_IO"; } \
  > "$STUB_DIR/next.lock"
switch
assert_exit 0
assert_eq 1 "$(commits)" "commits"
assert_jq '.paired_lock_added == "socket2 0.5.7"'
assert_context_contains "cargo resolved the lock once, without --locked"
git log -1 --format=%b | grep -F "socket2 0.5.7" >/dev/null || fail "the commit doesn't list the added package"

case_begin "step 3: a library package left on another source is refused"
setup
touch "$STUB_DIR/refuse_locked"
switched_lock | sed "s|$BRANCH_SOURCE|$TAG_SOURCE|" > "$STUB_DIR/next.lock"
switch
assert_exit 1
assert_stderr_contains "runkon-flow comes from $TAG_SOURCE, not from runkon's release/0.27.0-alpha"
assert_eq "" "$(git status --porcelain)" "the worktree"

case_begin "step 3: a lock cargo can't resolve is refused, with the files put back"
setup
touch "$STUB_DIR/refuse_locked"
printf '#!/usr/bin/env bash\necho "error: failed to select a version" >&2\nexit 101\n' > "$STUB_DIR/broken"
chmod +x "$STUB_DIR/broken"
switch PAIRED_CARGO="$STUB_DIR/broken"
assert_exit 1
assert_stderr_contains "cargo metadata can't resolve the workspace with runkon from release/0.27.0-alpha: error: failed to select a version"
assert_eq "" "$(git status --porcelain)" "the worktree"

case_begin "step 3: a second run changes nothing"
setup
switch
assert_exit 0
HEAD1=$(git rev-parse HEAD)
LOCK1=$(cat Cargo.lock)
switch
assert_exit 0
assert_eq "$HEAD1" "$(git rev-parse HEAD)" "HEAD after the second run"
assert_eq "$LOCK1" "$(cat Cargo.lock)" "Cargo.lock after the second run"
assert_eq "" "$(git status --porcelain)" "the worktree"
assert_context_contains "HEAD already takes runkon from release/0.27.0-alpha"
assert_jq ".paired_library_sha == \"$SHA\""

case_begin "step 3: a dry run edits without a commit, and a second dry run writes the same bytes"
setup
switch CONDUCTOR_DRY_RUN=true
assert_exit 0
assert_eq 0 "$(commits)" "commits"
assert_eq "$(switched_lock)" "$(cat Cargo.lock)" "Cargo.lock"
assert_context_contains "[dry run]"
DIFF1=$(git diff)
switch CONDUCTOR_DRY_RUN=true
assert_exit 0
assert_eq "$DIFF1" "$(git diff)" "the edits after a second dry run"
switch
assert_exit 0
assert_eq 1 "$(commits)" "commits after a real run that follows the dry runs"
assert_eq "" "$(git status --porcelain)" "the worktree"

case_begin "step 3: other uncommitted changes refuse before anything is written"
setup
echo x >> core/other.rs && git add core/other.rs && git commit -q -m other && BASE_SHA=$(git rev-parse HEAD)
echo y >> core/other.rs
switch
assert_exit 1
assert_stderr_contains "uncommitted changes besides the manifests and Cargo.lock: core/other.rs"
assert_eq "$(base_lock)" "$(cat Cargo.lock)" "Cargo.lock"

finish

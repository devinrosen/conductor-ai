#!/usr/bin/env bash
# The last steps of paired-release (#4288): paired-unpatch.sh (the manifest edits, the lock it
# accepts and refuses, its PR), paired-unpatch-merge.sh and paired-host-release.sh (one release run,
# however often it is resumed). `cargo`, `gh` and `conductor` are stubs; git is real. Not in the
# pipeline base, like the scripts.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"
export GH_RETRY_DELAYS=0 GIT_PUSH_RETRY_DELAYS=""

CRATES_IO="registry+https://github.com/rust-lang/crates.io-index"
TAG_SOURCE="git+https://github.com/acme/runkon?tag=runkon-flow-v0.24.0-alpha#abc"
BRANCH_SOURCE="git+https://github.com/acme/runkon?branch=release%2F0.24.0-alpha#abc"
OTHER_TAG_SOURCE="git+https://github.com/acme/runkon?tag=runkon-flow-v0.23.0-alpha#abc"
OTHER_REPO_SOURCE="git+https://github.com/other/runkon?tag=runkon-flow-v0.24.0-alpha#abc"

# lock_file RUNKON_VERSION FLOW_SOURCE SUPPORT_SOURCE [SERDE_VERSION] — a Cargo.lock.
lock_file() {
  printf 'version = 4\n'
  printf '\n[[package]]\nname = "host"\nversion = "0.41.0"\ndependencies = [\n "serde",\n]\n'
  printf '\n[[package]]\nname = "runkon-flow"\nversion = "%s"\nsource = "%s"\n' "$1" "$2"
  printf '\n[[package]]\nname = "runkon-pool"\nversion = "%s"\nsource = "%s"\n' "$1" "${POOL_SOURCE:-$2}"
  printf '\n[[package]]\nname = "runkon-test-support"\nversion = "%s"\nsource = "%s"\n' "$1" "$3"
  printf '\n[[package]]\nname = "serde"\nversion = "%s"\nsource = "%s"\nchecksum = "s%s"\n' "${4:-1.0.0}" "$CRATES_IO" "${4:-1.0.0}"
}

# lock_package NAME VERSION SOURCE — one [[package]] of a Cargo.lock, to append to one.
lock_package() {
  printf '\n[[package]]\nname = "%s"\nversion = "%s"\nsource = "%s"\n' "$1" "$2" "$3"
}

BIN=$(scratch_dir)
# cargo: `update` copies next.lock over Cargo.lock, after failing as often as update_fails says;
# bad_build and bad_clippy make those two fail. Anything else, a test run included, is unexpected.
cat > "$BIN/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $*" >> "$STUB_DIR/calls"
case "$*" in
  "build --workspace" | "clippy --workspace --all-targets -- -D warnings")
    [ ! -f "$STUB_DIR/bad_$1" ] || { echo "error: $1 broke" >&2; exit 101; }
    exit 0 ;;
  "update "*) ;;
  *) echo "cargo stub: unexpected call: $*" >&2; exit 1 ;;
esac
n=$(cat "$STUB_DIR/update_fails" 2>/dev/null || echo 0)
if [ "$n" -gt 0 ]; then
  echo $((n - 1)) > "$STUB_DIR/update_fails"
  echo "error: failed to select a version for the requirement runkon-flow" >&2
  exit 101
fi
cp "$STUB_DIR/next.lock" Cargo.lock
STUB
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
echo "gh $*" >> "$STUB_DIR/calls"
case "$*" in
  "pr list --repo acme/host --head chore/runkon-0.24.0-alpha --base release/0.42.0 --state open "*)
    cat "$STUB_DIR/open.json" 2>/dev/null || echo '[]' ;;
  "pr list "*"--state merged "*) cat "$STUB_DIR/merged.json" 2>/dev/null || echo '[]' ;;
  "pr create "*)
    while [ $# -gt 0 ]; do
      [ "$1" != --body-file ] || cp "$2" "$STUB_DIR/body"
      shift
    done
    echo '[{"number": 77, "url": "https://example.test/77", "headRefOid": ""}]' > "$STUB_DIR/open.json" ;;
  "pr view 77 --repo acme/host --json state,headRefOid") cat "$STUB_DIR/pr.json" ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
cat > "$BIN/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $*" >> "$STUB_DIR/calls"
db="$CONDUCTOR_HOME/conductor.db"
case "$*" in
  "worktree create host "*" --from release/0.42.0")
    path="$STUB_DIR/$4"
    git -C "$HOST" worktree add -q -b "chore/${4#chore-}" "$path" origin/release/0.42.0 >&2 || exit 1
    sqlite3 "$db" "INSERT INTO worktrees VALUES ('w', 'r1', '$4', '$path', 'active')" ;;
  "workflow run release host chore-release-0.42.0 --input version=0.42.0 --background" | \
  "workflow run release host chore-release-0.42.0 --input version=0.42.0 --input local_suite=true --background")
    env | grep -E '^(CONDUCTOR_)?LOCAL_SUITE=' >> "$STUB_DIR/leaked"
    sqlite3 "$db" "INSERT INTO workflow_runs VALUES ('01HOSTRUN000', 'running')"
    echo 01HOSTRUN000 ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/cargo" "$BIN/gh" "$BIN/conductor"

root_manifest() {
  cat <<'TOML'
[workspace]
members = ["core"]

[workspace.package]
version = "0.41.0"

# runkon's unreleased 0.24.0-alpha.
# Removed again before the release.
[patch.crates-io]
runkon-flow = { git = "https://github.com/acme/runkon", branch = "release/0.24.0-alpha" }
runkon-pool = { git = "https://github.com/acme/runkon", branch = "release/0.24.0-alpha" }

# The profile's own comment.
[profile.dev]
debug = 1
TOML
}

setup() {
  local seed
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  git -C "$ORIGIN" symbolic-ref HEAD refs/heads/main
  seed=$(scratch_repo)
  commit_file "$seed" a.txt a init
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" checkout -q -b release/0.42.0
  mkdir -p "$seed/core"
  root_manifest > "$seed/Cargo.toml"
  cat > "$seed/core/Cargo.toml" <<'TOML'
[package]
name = "core"

[dependencies]
runkon-flow = { version = "0.23.0-alpha", features = ["sqlite"] }
runkon-pool = "0.23.0-alpha"
serde = { version = "1", features = ["derive"] }

[features]
openapi = ["runkon-flow/utoipa"]

[dev-dependencies]
runkon-flow = { version = "0.23.0-alpha", features = ["test-utils"] }
runkon-test-support = { git = "https://github.com/acme/runkon", branch = "release/0.24.0-alpha" }
TOML
  lock_file 0.23.0-alpha "$BRANCH_SOURCE" "$BRANCH_SOURCE" > "$seed/Cargo.lock"
  git -C "$seed" add -A
  git -C "$seed" commit -q -m "build: patch"
  git -C "$seed" push -q origin main release/0.42.0 2>/dev/null || die "push failed"
  SEED="$seed"
  HOST=$(scratch_dir)
  export HOST
  git clone -q -b release/0.42.0 "$ORIGIN" "$HOST" 2>/dev/null || die "clone failed"
  cd "$HOST" || die "cd failed"
  HOME_DIR=$(scratch_dir)
  DB="$HOME_DIR/conductor.db"
  sqlite3 "$DB" "CREATE TABLE repos (id TEXT, slug TEXT, local_path TEXT, remote_url TEXT);
    INSERT INTO repos VALUES ('r1', 'host', '$HOST', 'https://github.com/acme/host');
    CREATE TABLE worktrees (id TEXT, repo_id TEXT, slug TEXT, path TEXT, status TEXT);
    CREATE TABLE workflow_runs (id TEXT, status TEXT);" || die "sqlite3 failed"
  UNPATCH="$STUB_DIR/chore-runkon-0.24.0-alpha"
  lock_file 0.24.0-alpha "$CRATES_IO" "$TAG_SOURCE" > "$STUB_DIR/next.lock"
}

unpatch() { # [ENV=VAL...]
  run_script paired-unpatch.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$HOME_DIR" LIBRARY=runkon \
    LIBRARY_VERSION=0.24.0-alpha LIBRARY_REPO=acme/runkon LIBRARY_SHA=1234567890abcdef \
    HOST_VERSION=0.42.0 HOST_REPO=acme/host HOST_SLUG=host WORKFLOW_RUN_ID=01RUNID DRY_RUN=false \
    PAIRED_INDEX_DELAYS="0 0" "$@"
}
calls() {
  touch "$STUB_DIR/calls"
  grep -c -- "$1" "$STUB_DIR/calls" || true
}
# assert_nothing_opened — no PR, no branch on origin, and the worktree's files put back.
assert_nothing_opened() {
  assert_eq 0 "$(calls '^gh pr create')" "PRs opened"
  assert_eq "" "$(git -C "$ORIGIN" branch --list 'chore/*')" "branches pushed"
  [ ! -d "$UNPATCH" ] || assert_eq "" "$(git -C "$UNPATCH" status --porcelain)" "files changed"
}

# ---------------------------------------------------------------- paired-unpatch.sh

case_begin "unpatch: the PR takes the library from crates.io, and nothing else changes"
setup
unpatch
assert_exit 0
assert_jq '.paired_pr_number == "77" and .paired_pr_merged == "false"'
assert_jq ".paired_unpatch_path == \"$UNPATCH\""
assert_jq ".paired_pr_head == \"$(git -C "$ORIGIN" rev-parse refs/heads/chore/runkon-0.24.0-alpha 2>/dev/null)\""
assert_eq "build: take runkon 0.24.0-alpha from crates.io and drop the release-branch patch" \
  "$(git -C "$UNPATCH" log -1 --format=%s)" "commit subject"
assert_eq "Cargo.lock Cargo.toml core/Cargo.toml" \
  "$(git -C "$UNPATCH" show --name-only --format= HEAD | LC_ALL=C sort | tr '\n' ' ' | sed 's/ $//')" "files in the commit"
grep -F "Build and clippy passed; this PR's CI runs the tests." "$STUB_DIR/body" >/dev/null \
  || fail "the PR body doesn't say what ran"
assert_eq "cargo build --workspace
cargo clippy --workspace --all-targets -- -D warnings" "$(grep '^cargo ' "$STUB_DIR/calls" | grep -v '^cargo update')" "checks on this machine"
grep -F "acme/runkon@1234567890ab" "$STUB_DIR/body" >/dev/null || fail "the PR body lacks the integration status"
grep -xF "cargo update -p runkon-flow -p runkon-pool -p runkon-test-support" "$STUB_DIR/calls" >/dev/null \
  || fail "cargo update didn't name the library's crates only: $(grep '^cargo' "$STUB_DIR/calls")"

case_begin "unpatch: the root manifest loses the patch and its comment, and nothing else"
expected='[workspace]
members = ["core"]

[workspace.package]
version = "0.41.0"

# The profile'\''s own comment.
[profile.dev]
debug = 1'
assert_eq "$expected" "$(cat "$UNPATCH/Cargo.toml")" "Cargo.toml"

case_begin "unpatch: every requirement is raised and test-support is pinned to the tag"
expected='[package]
name = "core"

[dependencies]
runkon-flow = { version = "0.24.0-alpha", features = ["sqlite"] }
runkon-pool = "0.24.0-alpha"
serde = { version = "1", features = ["derive"] }

[features]
openapi = ["runkon-flow/utoipa"]

[dev-dependencies]
runkon-flow = { version = "0.24.0-alpha", features = ["test-utils"] }
runkon-test-support = { git = "https://github.com/acme/runkon", tag = "runkon-flow-v0.24.0-alpha" }'
assert_eq "$expected" "$(cat "$UNPATCH/core/Cargo.toml")" "core/Cargo.toml"

case_begin "unpatch: a resume reuses the commit, the passed build and clippy, and the PR"
unpatch
assert_exit 0
assert_jq '.paired_pr_number == "77"'
assert_context_contains "Build and clippy passed; this PR's CI runs the tests."
assert_eq 1 "$(calls '^gh pr create')" "PRs opened"
assert_eq 1 "$(calls '^cargo build')" "builds"
assert_eq 1 "$(calls '^cargo clippy')" "clippy runs"
assert_eq 1 "$(calls '^cargo update')" "updates"
assert_eq 1 "$(calls '^conductor worktree create')" "worktrees made"

case_begin "unpatch: a moved package that isn't the library's refuses"
setup
lock_file 0.24.0-alpha "$CRATES_IO" "$TAG_SOURCE" 1.0.1 > "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: cargo update changed packages that aren't runkon's in Cargo.lock: serde"
assert_nothing_opened

case_begin "unpatch: an added package refuses"
setup
printf '\n[[package]]\nname = "zlib"\nversion = "1.0.0"\nsource = "%s"\nchecksum = "z"\n' "$CRATES_IO" >> "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "in Cargo.lock: zlib"
assert_nothing_opened

case_begin "unpatch: a lock that takes a library crate from git refuses"
setup
POOL_SOURCE="$BRANCH_SOURCE" lock_file 0.24.0-alpha "$CRATES_IO" "$TAG_SOURCE" > "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "runkon-pool comes from $BRANCH_SOURCE, not from crates.io"
assert_nothing_opened

case_begin "unpatch: a lock at another library version refuses"
setup
lock_file 0.23.0-alpha "$CRATES_IO" "$TAG_SOURCE" > "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "runkon-flow is at 0.23.0-alpha, not 0.24.0-alpha"
assert_nothing_opened

case_begin "unpatch: test-support on the branch instead of the tag refuses"
setup
lock_file 0.24.0-alpha "$CRATES_IO" "$BRANCH_SOURCE" > "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "not from the tag runkon-flow-v0.24.0-alpha"
assert_nothing_opened

case_begin "unpatch: a library crate from crates.io and from the release tag is accepted"
setup
lock_package runkon-sql-check 0.24.0-alpha "$CRATES_IO" >> "$STUB_DIR/next.lock"
lock_package runkon-sql-check 0.24.0-alpha "$TAG_SOURCE" >> "$STUB_DIR/next.lock"
unpatch
assert_exit 0
assert_jq '.paired_pr_number == "77"'
assert_eq 1 "$(calls '^gh pr create')" "PRs opened"
grep -F '`runkon-sql-check`' "$STUB_DIR/body" >/dev/null || fail "the PR body doesn't name the tag copy"

case_begin "unpatch: a library crate only from the release tag refuses"
setup
lock_package runkon-sql-check 0.24.0-alpha "$TAG_SOURCE" >> "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "runkon-sql-check comes from $TAG_SOURCE, not from crates.io"
assert_nothing_opened

case_begin "unpatch: a second copy from a branch, another tag or another repo refuses"
for source in "$BRANCH_SOURCE" "$OTHER_TAG_SOURCE" "$OTHER_REPO_SOURCE"; do
  setup
  lock_package runkon-sql-check 0.24.0-alpha "$CRATES_IO" >> "$STUB_DIR/next.lock"
  lock_package runkon-sql-check 0.24.0-alpha "$source" >> "$STUB_DIR/next.lock"
  unpatch
  assert_exit 1
  assert_stderr_contains "runkon-sql-check comes from $source, not from crates.io"
  assert_nothing_opened
done

case_begin "unpatch: a second copy from the release tag at another version refuses"
setup
lock_package runkon-sql-check 0.24.0-alpha "$CRATES_IO" >> "$STUB_DIR/next.lock"
lock_package runkon-sql-check 0.23.0-alpha "$TAG_SOURCE" >> "$STUB_DIR/next.lock"
unpatch
assert_exit 1
assert_stderr_contains "runkon-sql-check is at 0.23.0-alpha, not 0.24.0-alpha"
assert_nothing_opened

case_begin "unpatch: a patch of another crate refuses"
setup
root_manifest | sed 's|^runkon-pool = .*|serde = { git = "https://github.com/acme/serde" }|' > "$SEED/Cargo.toml"
git -C "$SEED" commit -q -am "build: another patch"
git -C "$SEED" push -q origin release/0.42.0 2>/dev/null || die "push failed"
unpatch
assert_exit 1
assert_stderr_contains "Cargo.toml patches more than runkon's crates (serde)"
assert_nothing_opened

case_begin "unpatch: cargo update waits for the crates.io index, then gives up"
setup
echo 2 > "$STUB_DIR/update_fails"
unpatch
assert_exit 0
assert_eq 3 "$(calls '^cargo update')" "updates"
setup
echo 9 > "$STUB_DIR/update_fails"
unpatch
assert_exit 1
assert_stderr_contains "cargo update of runkon's crates failed: error: failed to select a version"
assert_nothing_opened

case_begin "unpatch: a failed build or clippy opens no PR, and runs again on a resume"
for check in build clippy; do
  setup
  touch "$STUB_DIR/bad_$check"
  unpatch
  assert_exit 1
  assert_stderr_contains "error: $check broke"
  assert_stderr_contains "$check failed with runkon 0.24.0-alpha from crates.io"
  assert_eq 0 "$(calls '^gh pr create')" "PRs opened"
  assert_eq "" "$(git -C "$ORIGIN" branch --list 'chore/*')" "branches pushed"
  rm "$STUB_DIR/bad_$check"
  unpatch
  assert_exit 0
  assert_eq 2 "$(calls "^cargo $check")" "$check runs"
done

case_begin "unpatch: a release branch already on the published crates has nothing to merge"
setup
unpatch
git -C "$ORIGIN" update-ref refs/heads/release/0.42.0 refs/heads/chore/runkon-0.24.0-alpha
echo '[{"number": 77}]' > "$STUB_DIR/merged.json"
unpatch
assert_exit 0
assert_jq '.paired_pr_merged == "true" and .paired_pr_number == "77"'
assert_eq 1 "$(calls '^gh pr create')" "PRs opened"

case_begin "unpatch: a dry run does nothing"
setup
unpatch CONDUCTOR_DRY_RUN=true
assert_exit 0
assert_jq '.paired_pr_merged == "true"'
[ ! -f "$STUB_DIR/calls" ] || fail "called something: $(cat "$STUB_DIR/calls")"

# ---------------------------------------------------------------- paired-unpatch-merge.sh

# merge_scripts — a copy of the script beside stubs of the two base scripts it runs.
merge_scripts() {
  MERGE_DIR=$(scratch_dir)
  cp "$SCRIPTS/lib-path.sh" "$SCRIPTS/lib-gh-retry.sh" "$SCRIPTS/lib-paired-release.sh" \
    "$SCRIPTS/paired-unpatch-merge.sh" "$MERGE_DIR/"
  cat > "$MERGE_DIR/wait-for-pr-checks.sh" <<'STUB'
echo "wait $PR_NUMBER $ON_FAIL" >> "$STUB_DIR/calls"
[ ! -f "$STUB_DIR/moved" ] || { echo "FLOW_STOP: not merged: PR head moved" >&2; exit 1; }
[ ! -f "$STUB_DIR/no_output" ] || exit 0
out='{"markers": ["checks_green"], "context": "required checks green on 1234567"}'
[ ! -f "$STUB_DIR/bad_ci" ] || out='{"markers": ["checks_failed"], "context": "required check failing on 1234567: Test", "failed_checks": "Test"}'
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$out"
STUB
  cat > "$MERGE_DIR/squash-merge.sh" <<'STUB'
echo "merge $PR_NUMBER $HEAD_SHA $BASE_BRANCH [$LINKED_ISSUES] $DRY_RUN" >> "$STUB_DIR/calls"
STUB
}
HEAD40=1234567890123456789012345678901234567890
merge() { # [ENV=VAL...]
  SCRIPTS="$MERGE_DIR" run_script paired-unpatch-merge.sh PATH="$BIN:$PATH" PR_NUMBER=77 PR_HEAD="$HEAD40" \
    PR_MERGED=false UNPATCH_PATH="$HOST" HOST_VERSION=0.42.0 HOST_REPO=acme/host DRY_RUN=false "$@"
}
merge_scripts

case_begin "unpatch-merge: waits for CI, then squash-merges at the pushed head"
setup
echo '{"state": "OPEN", "headRefOid": "'"$HEAD40"'"}' > "$STUB_DIR/pr.json"
merge
assert_exit 0
assert_eq "wait 77 report
merge 77 $HEAD40 release/0.42.0 [] false" "$(grep -E '^(wait|merge) ' "$STUB_DIR/calls")" "calls"

case_begin "unpatch-merge: failing CI stops with its reason and merges nothing"
setup
echo '{"state": "OPEN", "headRefOid": "'"$HEAD40"'"}' > "$STUB_DIR/pr.json"
touch "$STUB_DIR/bad_ci"
merge
assert_exit 1
last=$(printf '%s\n' "$STDERR" | tail -n 1)
for want in "FLOW_STOP: paired release: PR #77 was not merged: required check failing on 1234567: Test." \
            "Fix the cause" "--from-step paired-unpatch" "a plain resume"; do
  case "$last" in *"$want"*) ;; *) fail "the last line lacks [$want]: $last" ;; esac
done
assert_eq 0 "$(calls '^merge ')" "merges"

case_begin "unpatch-merge: the wait's own refusal passes through, and an unreadable result merges nothing"
setup
echo '{"state": "OPEN", "headRefOid": "'"$HEAD40"'"}' > "$STUB_DIR/pr.json"
touch "$STUB_DIR/moved"
merge
assert_exit 1
assert_eq "FLOW_STOP: not merged: PR head moved" "$(printf '%s\n' "$STDERR" | tail -n 1)" "last line"
rm "$STUB_DIR/moved"
touch "$STUB_DIR/no_output"
merge
assert_exit 1
assert_stderr_contains "could not read the result of the wait"
assert_eq 0 "$(calls '^merge ')" "merges"

case_begin "unpatch-merge: a PR merged before, or nothing to merge, passes"
setup
echo '{"state": "MERGED", "headRefOid": "'"$HEAD40"'"}' > "$STUB_DIR/pr.json"
merge UNPATCH_PATH=/nonexistent
assert_exit 0
assert_context_contains "already merged"
merge PR_NUMBER="" PR_HEAD="" PR_MERGED=true
assert_exit 0
assert_eq 0 "$(calls '^merge ')" "merges"

# ---------------------------------------------------------------- paired-host-release.sh

host_release() { # [ENV=VAL...]
  run_script paired-host-release.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$HOME_DIR" HOST_SLUG=host \
    HOST_VERSION=0.42.0 DRY_RUN=false "$@"
}
set_run() { sqlite3 "$DB" "UPDATE workflow_runs SET status = '$1'" || die "sqlite3 failed"; }

case_begin "host-release: starts the host's release once"
setup
host_release
assert_exit 0
assert_context_contains "Started the release of 0.42.0: run 01HOSTRUN000 in chore-release-0.42.0"
host_release
assert_exit 0
assert_context_contains "already running (run 01HOSTRUN000, running)"
set_run completed
host_release
assert_exit 0
assert_context_contains "has completed (run 01HOSTRUN000)"
assert_eq 1 "$(calls '^conductor workflow run ')" "runs started"

case_begin "host-release: a failed run refuses with the resume command"
set_run failed
host_release
assert_exit 1
assert_stderr_contains "conductor workflow resume 01HOSTRUN000"
assert_eq 1 "$(calls '^conductor workflow run ')" "runs started"

case_begin "host-release: a cancelled run is started again, in the same worktree"
sqlite3 "$DB" "UPDATE workflow_runs SET id = '01CANCELLED0', status = 'cancelled'"
echo 01CANCELLED0 > "$HOST/.git/paired-host-release"
host_release
assert_exit 0
assert_eq 2 "$(calls '^conductor workflow run ')" "runs started"
assert_eq 1 "$(calls '^conductor worktree create')" "worktrees made"

case_begin "host-release: local_suite reaches the started release only when set, as an input (#4368)"
for value in "" false '{{local_suite}}'; do
  setup
  host_release LOCAL_SUITE="$value"
  assert_exit 0
  assert_eq 0 "$(calls 'local_suite')" "local_suite inputs for '$value'"
done
setup
host_release LOCAL_SUITE=true CONDUCTOR_LOCAL_SUITE=true
assert_exit 0
assert_eq 1 "$(calls '--input local_suite=true --background')" "local_suite inputs"
assert_eq "" "$(cat "$STUB_DIR/leaked")" "this run's variables in the started run"
wf="$REPO_ROOT/.conductor/workflows/paired-release.wf"
grep -E '^ +local_suite boolean$' "$wf" >/dev/null || fail "paired-release has no local_suite input"
grep -F 'LOCAL_SUITE = "{{local_suite}}"' "$wf" >/dev/null || fail "paired-host-release doesn't get local_suite"

case_begin "host-release: a dry run starts nothing"
setup
host_release CONDUCTOR_DRY_RUN=true
assert_exit 0
[ ! -f "$STUB_DIR/calls" ] || fail "called something: $(cat "$STUB_DIR/calls")"

finish

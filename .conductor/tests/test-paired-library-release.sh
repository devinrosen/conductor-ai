#!/usr/bin/env bash
# paired-library-release.sh (#4288): the allow list the library's own check reads is in place before
# its release run starts, and what each state of an earlier run leads to. `gh` and `conductor` are
# stubs; git is real. Not in the pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"
export GH_RETRY_DELAYS=0

BIN=$(scratch_dir)
# gh: `release view` finds the release when a `published` file is there (a `draft` file: as a draft).
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  "release view runkon-flow-v0.24.0-alpha --repo acme/runkon "*)
    if [ -f "$STUB_DIR/gh_error" ]; then echo "gh stub: HTTP 401" >&2; exit 1; fi
    if [ -f "$STUB_DIR/published" ]; then echo false
    elif [ -f "$STUB_DIR/draft" ]; then echo true
    else echo "release not found" >&2; exit 1
    fi ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
# conductor: `worktree create` makes the git worktree and its row; `workflow run` records what the
# allow file held at that moment in `seen`; `workflow wait` exits with the codes in `wait_codes`,
# one per call, then ends the run in the state `end` names (completed by default, which publishes).
cat > "$BIN/conductor" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$STUB_DIR/calls"
db="$CONDUCTOR_HOME/conductor.db"
case "$*" in
  "worktree create runkon chore-release-0.24.0-alpha --from release/0.24.0-alpha")
    git -C "$LIB" worktree add -q -b chore/release-0.24.0-alpha "$STUB_DIR/wt" origin/release/0.24.0-alpha >&2 || exit 1
    sqlite3 "$db" "INSERT INTO worktrees VALUES ('w1', 'r1', 'chore-release-0.24.0-alpha', '$STUB_DIR/wt', 'active')" ;;
  "workflow run release runkon chore-release-0.24.0-alpha --input version=0.24.0-alpha --background")
    [ ! -f "$STUB_DIR/start_error" ] || { echo "Error: usage admission refused" >&2; exit 71; }
    [ -z "${ALLOW_UNVALIDATED+set}" ] || { echo "ALLOW_UNVALIDATED leaked into the run" >&2; exit 1; }
    allow="$(git -C "$STUB_DIR/wt" rev-parse --absolute-git-dir)/release-allow-unvalidated"
    if [ -f "$allow" ]; then cat "$allow"; else echo "(no file)"; fi > "$STUB_DIR/seen"
    sqlite3 "$db" "INSERT INTO workflow_runs VALUES ('01NEWRUN0000', 'running')"
    echo 01NEWRUN0000 ;;
  "workflow wait "*" --through-gates --json")
    code=$(head -n 1 "$STUB_DIR/wait_codes" 2>/dev/null)
    if [ -n "$code" ]; then
      sed 1d "$STUB_DIR/wait_codes" > "$STUB_DIR/wait_codes.new"
      mv "$STUB_DIR/wait_codes.new" "$STUB_DIR/wait_codes"
      exit "$code"
    fi
    end=$(cat "$STUB_DIR/end" 2>/dev/null || echo completed)
    sqlite3 "$db" "UPDATE workflow_runs SET status = '$end' WHERE id = '$3'"
    [ "$end" = completed ] || exit 1
    [ -f "$STUB_DIR/unpublished" ] || touch "$STUB_DIR/published" ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh" "$BIN/conductor"

setup() {
  local seed
  STUB_DIR=$(scratch_dir)
  seed=$(scratch_repo)
  commit_file "$seed" a.txt a init
  git -C "$seed" checkout -q -b release/0.24.0-alpha
  commit_file "$seed" a.txt b "feat: a feature"
  SHA=$(git -C "$seed" rev-parse HEAD)
  LIB_SEED="$seed"
  LIB=$(scratch_dir)
  git clone -q "$seed" "$LIB" 2>/dev/null || die "clone failed"
  export STUB_DIR LIB
  HOME_DIR=$(scratch_dir)
  DB="$HOME_DIR/conductor.db"
  sqlite3 "$DB" "CREATE TABLE repos (id TEXT, slug TEXT, local_path TEXT, remote_url TEXT);
    INSERT INTO repos VALUES ('r1', 'runkon', '$LIB', 'https://github.com/acme/runkon');
    CREATE TABLE worktrees (id TEXT, repo_id TEXT, slug TEXT, path TEXT, status TEXT);
    CREATE TABLE workflow_runs (id TEXT, status TEXT);" || die "sqlite3 failed"
  WT=$(scratch_repo)
  commit_file "$WT" a.txt a init
  cd "$WT" || die "cd failed"
  RECORD="$WT/.git/paired-library-release"
}

release() { # [ENV=VAL...]
  run_script paired-library-release.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$HOME_DIR" LIBRARY=runkon \
    LIBRARY_VERSION=0.24.0-alpha LIBRARY_REPO=acme/runkon LIBRARY_PATH="$LIB" LIBRARY_SHA="$SHA" \
    ALLOW_UNVALIDATED="" DRY_RUN=false PAIRED_POLL_SECONDS=0 "$@"
}
# recorded STATUS [SHA] — an earlier run of this step started 01OLDRUN0000, now in STATUS.
recorded() {
  echo "01OLDRUN0000 ${2:-$SHA}" > "$RECORD"
  sqlite3 "$DB" "INSERT INTO workflow_runs VALUES ('01OLDRUN0000', '$1')" || die "sqlite3 failed"
}
runs_started() {
  touch "$STUB_DIR/calls"
  grep -c '^workflow run ' "$STUB_DIR/calls" || true
}

case_begin "the allow list is in the library worktree before its run starts"
setup
release ALLOW_UNVALIDATED="#12, 13"
assert_exit 0
assert_eq "$(printf '12\n13')" "$(cat "$STUB_DIR/seen")" "the file when the run started"
assert_context_contains "Released runkon 0.24.0-alpha (runkon-flow-v0.24.0-alpha) with its own release workflow, run 01NEWRUN0000"
assert_eq "01NEWRUN0000 $SHA" "$(cat "$RECORD")" "record"

case_begin "an empty list removes a leftover file before the run starts"
setup
git -C "$LIB" worktree add -q -b chore/release-0.24.0-alpha "$STUB_DIR/wt" origin/release/0.24.0-alpha 2>/dev/null || die "worktree add failed"
sqlite3 "$DB" "INSERT INTO worktrees VALUES ('w1', 'r1', 'chore-release-0.24.0-alpha', '$STUB_DIR/wt', 'active')"
leftover="$(git -C "$STUB_DIR/wt" rev-parse --absolute-git-dir)/release-allow-unvalidated"
echo 99 > "$leftover"
release
assert_exit 0
assert_eq "(no file)" "$(cat "$STUB_DIR/seen")" "the file when the run started"
[ ! -e "$leftover" ] || fail "the leftover file is still there"
grep '^worktree create' "$STUB_DIR/calls" >/dev/null && fail "made a second worktree"

case_begin "a published library is not released again"
setup
touch "$STUB_DIR/published"
release
assert_exit 0
assert_context_contains "already published"
[ ! -f "$STUB_DIR/calls" ] || fail "called conductor: $(cat "$STUB_DIR/calls")"

case_begin "a draft release is not published"
setup
touch "$STUB_DIR/draft"
release
assert_exit 0
assert_eq 1 "$(runs_started)" "runs started"

case_begin "an unreadable release state fails before a run starts"
setup
touch "$STUB_DIR/gh_error"
release
assert_exit 1
assert_stderr_contains "could not read the GitHub release"
[ ! -f "$STUB_DIR/calls" ] || fail "called conductor: $(cat "$STUB_DIR/calls")"

case_begin "a failed library run fails here, with how to resume it"
setup
echo failed > "$STUB_DIR/end"
release
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: runkon's release run 01NEWRUN0000 ended failed"
assert_stderr_contains "conductor workflow resume 01NEWRUN0000"

case_begin "a stall waits again"
setup
printf '3\n3\n' > "$STUB_DIR/wait_codes"
release
assert_exit 0
assert_eq 3 "$(grep -c '^workflow wait ' "$STUB_DIR/calls")" "waits"

case_begin "a wait that keeps failing by itself gives up without ending the run"
setup
printf '1\n1\n1\n1\n1\n1\n' > "$STUB_DIR/wait_codes"
release
assert_exit 1
assert_stderr_contains "keeps failing (exit 1, run running)"

case_begin "resume: an active run for the same commit is waited for, not started again"
setup
recorded waiting
release
assert_exit 0
assert_eq 0 "$(runs_started)" "runs started"
assert_context_contains "run 01OLDRUN0000"

case_begin "resume: a completed run goes on"
setup
recorded completed
release
assert_exit 0
assert_eq 0 "$(runs_started)" "runs started"

case_begin "resume: a failed or stopped run refuses and names the resume command"
for s in failed stopped needs_resume; do
  setup
  recorded "$s"
  release
  assert_exit 1
  assert_stderr_contains "conductor workflow resume 01OLDRUN0000"
  assert_eq 0 "$(runs_started)" "runs started for $s"
done

case_begin "resume: a cancelled run is started again"
setup
recorded cancelled
release
assert_exit 0
assert_eq 1 "$(runs_started)" "runs started"
assert_eq "01NEWRUN0000 $SHA" "$(cat "$RECORD")" "record"

case_begin "an active run for an earlier commit refuses"
setup
recorded running 1111111111111111111111111111111111111111
release
assert_exit 1
assert_stderr_contains "for the earlier commit 111111111111 is still running"
assert_eq 0 "$(runs_started)" "runs started"

case_begin "a library head that moved since integration refuses"
setup
commit_file "$LIB_SEED" a.txt c "feat: too late"
release
assert_exit 1
assert_stderr_contains "which integration tested"
[ ! -f "$STUB_DIR/calls" ] || fail "called conductor: $(cat "$STUB_DIR/calls")"

case_begin "a version commit on top of the tested commit is not a move"
setup
commit_file "$LIB_SEED" a.txt c "release: 0.24.0-alpha"
release
assert_exit 0
assert_eq 1 "$(runs_started)" "runs started"

case_begin "a run that can't start is an error, with nothing recorded"
setup
touch "$STUB_DIR/start_error"
release
assert_exit 1
assert_stderr_contains "exit 71"
[ ! -e "$RECORD" ] || fail "recorded a run that didn't start"

case_begin "a completed run without a published release refuses"
setup
touch "$STUB_DIR/unpublished"
release
assert_exit 1
assert_stderr_contains "isn't published"

case_begin "a dry run starts nothing"
setup
release CONDUCTOR_DRY_RUN=true
assert_exit 0
assert_context_contains "[dry run]"
[ ! -f "$STUB_DIR/calls" ] || fail "called conductor: $(cat "$STUB_DIR/calls")"

finish

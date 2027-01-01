#!/usr/bin/env bash
# paired-start-database.sh (#4389): the build on the library's branch opens a copy of a small live
# database. A raised schema version passes and is reported; a changed row count, a lowered version
# or a failed open refuses. The live database is never changed: its checksum and mtime stay. The
# build is a stub (PAIRED_CONDUCTOR_BIN) that changes the copy as told. Not in the pipeline base,
# like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"

# mtime FILE — seconds since the epoch, on Linux and macOS.
mtime() { stat -c %Y "$1" 2>/dev/null || stat -f %m "$1"; }

BIN=$(scratch_dir)
# The build: `repo list` opens $CONDUCTOR_HOME/conductor.db and does what $STUB_DIR says.
cat > "$BIN/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $* home=$CONDUCTOR_HOME db=${CONDUCTOR_DB_PATH:-}" >> "$STUB_DIR/calls"
[ "$*" = "repo list" ] || { echo "conductor stub: unexpected call: $*" >&2; exit 1; }
[ ! -f "$STUB_DIR/cant_open" ] || { echo "Error: migration 13 failed" >&2; exit 1; }
db="$CONDUCTOR_HOME/conductor.db"
sqlite3 "$db" "PRAGMA journal_mode = WAL; INSERT INTO runkon_queue_schema_versions VALUES (12);" > /dev/null
[ ! -f "$STUB_DIR/delete_ticket" ] || sqlite3 "$db" "DELETE FROM tickets WHERE id = 't1'"
[ ! -f "$STUB_DIR/lower" ] || sqlite3 "$db" "UPDATE _conductor_meta SET value = '4' WHERE key = 'schema_version'"
STUB
chmod +x "$BIN/conductor"

setup() {
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  LIVE=$(scratch_conductor_home 5 11)
  sqlite3 "$LIVE/conductor.db" "CREATE TABLE workflow_runs (id TEXT); INSERT INTO workflow_runs VALUES ('r1'), ('r2');
    CREATE TABLE workflow_run_steps (id TEXT); INSERT INTO workflow_run_steps VALUES ('s1'), ('s2'), ('s3');
    CREATE TABLE runkon_queue_items (id TEXT); INSERT INTO runkon_queue_items VALUES ('q1');
    CREATE TABLE tickets (id TEXT); INSERT INTO tickets VALUES ('t1'), ('t2');" || die "sqlite3 failed"
  touch -t 202001010000 "$LIVE/conductor.db"
  SUM=$(cksum < "$LIVE/conductor.db")
  MTIME=$(mtime "$LIVE/conductor.db")
  WT=$(scratch_repo)
  commit_file "$WT" a.txt a init
  cd "$WT" || die "cd failed"
}
database() { # [ENV=VAL...]
  run_script paired-start-database.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$LIVE" CONDUCTOR_DB_PATH="" \
    PAIRED_CONDUCTOR_BIN="$BIN/conductor" DRY_RUN=false "$@"
}
assert_live_unchanged() {
  assert_eq "$SUM" "$(cksum < "$LIVE/conductor.db")" "the live database's checksum"
  assert_eq "$MTIME" "$(mtime "$LIVE/conductor.db")" "the live database's mtime"
  assert_eq "11" "$(sqlite3 -readonly "$LIVE/conductor.db" 'SELECT MAX(version) FROM runkon_queue_schema_versions')" "the live queue schema"
  assert_eq "2" "$(sqlite3 -readonly "$LIVE/conductor.db" 'SELECT count(*) FROM tickets')" "the live tickets"
}

case_begin "step 7: a raised schema version passes and is reported, and the live database is unchanged"
setup
database
assert_exit 0
assert_jq '.paired_schema_raised == "runkon-queue schema 11 to 12"'
assert_jq '.paired_db_result | test("quick_check ok; the row counts are unchanged \\(workflow_runs 2, workflow_run_steps 3, runkon_queue_items 1, tickets 2\\)")'
assert_live_unchanged
grep -F "home=$LIVE " "$STUB_DIR/calls" >/dev/null && fail "the build opened the live home"
grep -E 'db=.+$' "$STUB_DIR/calls" >/dev/null && fail "the build got a CONDUCTOR_DB_PATH: $(cat "$STUB_DIR/calls")"

case_begin "step 7: a changed row count refuses, and the live database is unchanged"
setup
touch "$STUB_DIR/delete_ticket"
database
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: the build on the library's branch changed a copy of the live database: the row count of tickets changed from 2 to 1"
assert_live_unchanged

case_begin "step 7: a schema version that went down refuses"
setup
touch "$STUB_DIR/lower"
database
assert_exit 1
assert_stderr_contains "_conductor_meta went down from 5 to 4"
assert_live_unchanged

case_begin "step 7: a build that can't open the copy refuses"
setup
touch "$STUB_DIR/cant_open"
database
assert_exit 1
assert_stderr_contains "can't open a copy of the live database"
assert_live_unchanged

case_begin "step 7: a resume on the same commit reuses the result, and a new commit checks again"
setup
database
assert_exit 0
: > "$STUB_DIR/calls"
database
assert_exit 0
assert_jq '.paired_schema_raised == "runkon-queue schema 11 to 12"'
assert_context_contains "checked on this commit before"
assert_eq "" "$(cat "$STUB_DIR/calls")" "builds run on a resume"
commit_file "$WT" b.txt b next
touch "$STUB_DIR/delete_ticket"
database
assert_exit 1
assert_stderr_contains "the row count of tickets changed from 2 to 1"

finish

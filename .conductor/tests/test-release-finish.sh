#!/usr/bin/env bash
# scripts/release/finish.sh's pull-and-re-exec (#3381), against a scratch origin and clone.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v jq >/dev/null 2>&1 || die "jq is required"
command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"

# finish.sh runs with a scratch HOME (FHOME, new per clone), and none of the developer's conductor
# settings, so its backup never reads or writes the real ~/.conductor (#4698), and no CARGO_HOME,
# so the TUI it backs up and removes is the scratch home's ~/.cargo/bin/conductor-tui.
unset CONDUCTOR_HOME CONDUCTOR_DB_PATH FINISH_BACKUP_DIR FINISH_BACKUP_KEEP CARGO_HOME

FINISH="$REPO_ROOT/scripts/release/finish.sh"
NEW_MARKER='NEW finish.sh args=$* reexec=${FINISH_SH_REEXEC:-}'

# gh stub: auth status succeeds, repo view prints a name, everything else fails.
STUB=$(scratch_dir)
cat > "$STUB/gh" <<'STUBEOF'
#!/bin/sh
case "$1 $2" in
  "auth status") exit 0 ;;
  "repo view") echo owner/scratch; exit 0 ;;
esac
exit 1
STUBEOF
chmod +x "$STUB/gh"

# new_clone — bare origin plus a clone on main holding finish.sh; cd into the clone.
new_clone() {
  local base
  base=$(scratch_dir)
  git init -q --bare "$base/origin.git" >/dev/null 2>&1 || die "git init --bare failed"
  git -C "$base/origin.git" symbolic-ref HEAD refs/heads/main
  git clone -q "$base/origin.git" "$base/clone" >/dev/null 2>&1 || die "git clone failed"
  clone="$base/clone"
  git -C "$clone" symbolic-ref HEAD refs/heads/main
  git -C "$clone" config commit.gpgsign false
  git -C "$clone" config core.hooksPath /dev/null
  mkdir -p "$clone/scripts/release"
  cp "$FINISH" "$clone/scripts/release/finish.sh"
  cp "$REPO_ROOT/scripts/release/move-server.sh" "$clone/scripts/release/move-server.sh"
  cp "$REPO_ROOT/scripts/release/lib-finish-backup.sh" "$clone/scripts/release/lib-finish-backup.sh"
  mkdir -p "$clone/.conductor/scripts"
  cp "$REPO_ROOT/.conductor/scripts/lib-version.sh" "$clone/.conductor/scripts/lib-version.sh"
  cp "$REPO_ROOT/.conductor/scripts/lib-branch-home.sh" "$clone/.conductor/scripts/lib-branch-home.sh"
  FHOME=$(scratch_dir)
  git -C "$clone" add -A
  git -C "$clone" commit -q -m init
  git -C "$clone" push -q origin main >/dev/null 2>&1 || die "git push failed"
  cd "$clone" || die "cd failed"
}

# push_to_origin PATH CONTENT MSG — commit a change to origin/main through the clone,
# then rewind the clone so it is behind origin.
push_to_origin() {
  local keep
  keep=$(git -C "$clone" rev-parse HEAD)
  commit_file "$clone" "$1" "$2" "$3"
  git -C "$clone" push -q origin main >/dev/null 2>&1 || die "git push failed"
  git -C "$clone" reset -q --hard "$keep"
}

new_script() { printf '#!/usr/bin/env bash\necho "%s"\n' "$NEW_MARKER"; }

run_finish() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(HOME="$FHOME" PATH="$STUB:$PATH" bash "$clone/scripts/release/finish.sh" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

unset FINISH_SH_REEXEC

case_begin "changed on origin: pulls, then re-execs the new copy with the same args"
new_clone
push_to_origin scripts/release/finish.sh "$(new_script)" "change finish.sh"
run_finish 0.9.9
assert_exit 0
assert_stdout_contains "finish.sh changed in the pull"
assert_stdout_contains "NEW finish.sh args=0.9.9 reexec=1"
assert_eq "$(git rev-parse origin/main)" "$(git rev-parse HEAD)" "HEAD after pull"

case_begin "unchanged: pulls, no re-exec, continues to step 1"
new_clone
push_to_origin other.txt "x" "unrelated"
run_finish 0.9.9
assert_exit 1
assert_stdout_not_contains "finish.sh changed in the pull"
assert_stdout_contains "Step 1"
assert_stderr_contains "no 'release: 0.9.9' commit"
assert_eq "$(git rev-parse origin/main)" "$(git rev-parse HEAD)" "HEAD after pull"

case_begin "--dry-run: reports the re-exec, doesn't pull or exec"
new_clone
push_to_origin scripts/release/finish.sh "$(new_script)" "change finish.sh"
head=$(git rev-parse HEAD)
run_finish --dry-run 0.9.9
assert_stdout_contains "would run: git pull --ff-only origin main"
assert_stdout_contains "would re-exec the updated script"
assert_stdout_not_contains "NEW finish.sh"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"

case_begin "--dry-run: no re-exec line when the script is unchanged"
new_clone
push_to_origin other.txt "x" "unrelated"
run_finish --dry-run 0.9.9
assert_stdout_contains "would run: git pull --ff-only origin main"
assert_stdout_not_contains "would re-exec"

case_begin "FINISH_SH_REEXEC set: doesn't exec again, carries on"
new_clone
push_to_origin scripts/release/finish.sh "$(new_script)" "change finish.sh"
FINISH_SH_REEXEC=1 run_finish 0.9.9
assert_exit 1
assert_stdout_not_contains "NEW finish.sh"
assert_stdout_contains "changed again after a re-exec"
assert_stderr_contains "no 'release: 0.9.9' commit"

# --- Release assets and the base fetch --------------------------------------------------
# A fuller stub set: gh knows the release, its assets (GH_ASSETS) and a milestone in the state
# MS_STATE (default closed);
# claude reports the plugin at 0.9.9; conductor logs its arguments to $CALLS (and exits
# CONDUCTOR_RC), except the read-only `dev processes --json` (prints $PROCESSES_FILE when it
# exists, else $PROCESSES_JSON, default []), `queue status --json` (prints, in turn, the files
# 1.json, 2.json, ... of $QUEUE_SEQ_DIR and then its last one again, else $QUEUE_JSON, default
# an idle, unpaused queue with no runner) and `workflow active --json` (prints, in turn, the files
# 1.json, 2.json, ... of $ACTIVE_SEQ_DIR and then its last one again, else $ACTIVE_JSON, default
# no runs; with ACTIVE_RC set and not 0 it prints nothing and exits ACTIVE_RC), which log to
# $CALLS.probe. So do `--version` (prints `conductor 0.9.8`) and,
# with STUB_MIGRATION_FAIL=1 once install-cli ran, `queue status --json` printing a migration
# error and exiting 42 (#4548). So does `server status --json`: it prints
# $AGENT_JSON (default: not installed), or $AGENT_AFTER, when set, once another `server` command
# ran, and exits AGENT_STATUS_RC; `server key list --json` logs to $CALLS.probe and prints
# $KEYS_JSON (default: one key in use); the other `server` calls log to $CALLS and exit AGENT_RC. The
# other `queue` calls log to $CALLS and exit
# PAUSE_RC (pause), RESUME_RC (resume), QUEUE_RUN_RC (run) or 0. With RUNNER_AGENT_DIR set, the
# queue runner's launchd agent is installed (#4597): `queue stop` logs `runner stopped` to
# $CALLS.runner, and `queue run` logs `runner build V` there, V being the build in
# $RUNNER_AGENT_DIR/installed, which the install-cli.sh stub sets to 0.9.9: launchd starts the
# agent's program, the installed conductor. `tickets sync` logs to $CALLS
# and exits TICKETS_SYNC_RC (not CONDUCTOR_RC, which the base fetch shares). ps answers
# `-o tty= -p PID` with $FAKE_TTY (empty: no tty) and passes anything else to /bin/ps; tmux
# answers `list-panes` with $TMUX_PANES and fails otherwise, so no case can reach a real tmux
# server and the location text is the same everywhere. launchctl answers `list` with
# $LAUNCHCTL_LIST and logs anything else to $CALLS. systemctl, always on PATH so no case can reach
# a real systemd: `--user show` logs to $CALLS.probe, prints $UNIT_SHOW (or $UNIT_SHOW_AFTER,
# when set, once a restart succeeded) and exits UNIT_SHOW_RC; `--user restart` logs to $CALLS
# and exits UNIT_RESTART_RC, and on success copies $PROCESSES_AFTER, when set, over
# $PROCESSES_FILE, so the new process shows up; anything else logs to $CALLS. FINISH_PROC_ROOT
# is an empty stand-in for /proc, so no case reads the real one (#4644).
RSTUB=$(scratch_dir)
cat > "$RSTUB/gh" <<'STUBEOF'
#!/bin/sh
case "$1 $2" in
  "auth status") exit 0 ;;
  "repo view") echo owner/scratch; exit 0 ;;
  "release view")
    case "$*" in
      *"--json assets"*) for a in $GH_ASSETS; do echo "$a"; done; exit 0 ;;
      *"--json url"*) echo https://example.test/release; exit 0 ;;
      *) exit 0 ;;
    esac ;;
  api*) printf '[{"title":"0.9.9","state":"%s","number":1,"open_issues":0}]\n' "${MS_STATE:-closed}"; exit 0 ;;
  "run list") printf '[{"databaseId":7,"headSha":"%s","createdAt":"2026-01-01T00:00:00Z"}]\n' "${RUN_SHA:-none}"; exit 0 ;;
  "run watch") exit 0 ;;
esac
exit 1
STUBEOF
cat > "$RSTUB/claude" <<'STUBEOF'
#!/bin/sh
case "$*" in
  "plugin list --json") echo '[{"id":"conductor@conductor-ai","version":"0.9.9"}]' ;;
esac
exit 0
STUBEOF
cat > "$RSTUB/conductor" <<'STUBEOF'
#!/bin/sh
case "$*" in
  "dev processes --json")
    echo "conductor $*" >> "$CALLS.probe"
    if [ -n "${PROCESSES_FILE:-}" ] && [ -f "$PROCESSES_FILE" ]; then
      cat "$PROCESSES_FILE"
    else
      echo "${PROCESSES_JSON:-[]}"
    fi
    exit 0 ;;
  "--version")
    echo "conductor $*" >> "$CALLS.probe"
    echo "conductor 0.9.8 (abc1234 2026-12-01T00:00:00Z)"
    exit 0 ;;
  "queue status --json")
    echo "conductor $*" >> "$CALLS.probe"
    if [ "${STUB_MIGRATION_FAIL:-0}" = 1 ] && grep -qx install-cli "$CALLS" 2>/dev/null; then
      echo "Error: schema error: migration 117 added 38 foreign key violation(s); rolled back" >&2
      exit 42
    fi
    if [ -n "${QUEUE_SEQ_DIR:-}" ]; then
      n=$(cat "$QUEUE_SEQ_DIR/n" 2>/dev/null || echo 0)
      n=$((n + 1))
      echo "$n" > "$QUEUE_SEQ_DIR/n"
      while [ "$n" -gt 1 ] && [ ! -f "$QUEUE_SEQ_DIR/$n.json" ]; do n=$((n - 1)); done
      cat "$QUEUE_SEQ_DIR/$n.json"
    elif [ -n "${QUEUE_JSON:-}" ]; then
      echo "$QUEUE_JSON"
    else
      echo '{"in_flight":false,"runner":{"pause":null,"running":false},"items":[]}'
    fi
    exit 0 ;;
  "server status --json")
    echo "conductor $*" >> "$CALLS.probe"
    if [ -n "${AGENT_AFTER:-}" ] && grep -q "^conductor server " "$CALLS" 2>/dev/null; then
      echo "$AGENT_AFTER"
    elif [ -n "${AGENT_JSON:-}" ]; then
      echo "$AGENT_JSON"
    else
      echo '{"installed":false}'
    fi
    exit "${AGENT_STATUS_RC:-0}" ;;
  "server key list --json")
    echo "conductor $*" >> "$CALLS.probe"
    one_key='{"keys":[{"id":"01J00000000000000000000000","name":"iPhone","role":"person","created_at":"2026-01-01T00:00:00Z","last_used_at":null,"revoked_at":null}]}'
    echo "${KEYS_JSON:-$one_key}"
    exit 0 ;;
  "server "*)
    echo "conductor $*" >> "$CALLS"
    exit "${AGENT_RC:-0}" ;;
  "workflow active --json")
    echo "conductor $*" >> "$CALLS.probe"
    if [ "${ACTIVE_RC:-0}" != 0 ]; then exit "$ACTIVE_RC"; fi
    if [ -n "${ACTIVE_SEQ_DIR:-}" ]; then
      n=$(cat "$ACTIVE_SEQ_DIR/n" 2>/dev/null || echo 0)
      n=$((n + 1))
      echo "$n" > "$ACTIVE_SEQ_DIR/n"
      while [ "$n" -gt 1 ] && [ ! -f "$ACTIVE_SEQ_DIR/$n.json" ]; do n=$((n - 1)); done
      cat "$ACTIVE_SEQ_DIR/$n.json"
    elif [ -n "${ACTIVE_JSON:-}" ]; then
      echo "$ACTIVE_JSON"
    else
      echo '{"runs":[],"pending_usage_resumes":[]}'
    fi
    exit 0 ;;
  "tickets sync "*)
    echo "conductor $*" >> "$CALLS"
    exit "${TICKETS_SYNC_RC:-0}" ;;
  "queue "*)
    echo "conductor $*" >> "$CALLS"
    case "$2" in
      pause)
        if [ -n "${BACKUP_PROBE:-}" ]; then
          if [ -d "$BACKUP_PROBE" ]; then echo yes; else echo no; fi >> "$CALLS.backup-at-pause"
        fi
        exit "${PAUSE_RC:-0}" ;;
      resume) exit "${RESUME_RC:-0}" ;;
      stop)
        if [ -n "${RUNNER_AGENT_DIR:-}" ]; then echo "runner stopped" >> "$CALLS.runner"; fi
        exit 0 ;;
      run)
        if [ -n "${RUNNER_AGENT_DIR:-}" ] && [ "${QUEUE_RUN_RC:-0}" = 0 ]; then
          echo "runner build $(cat "$RUNNER_AGENT_DIR/installed")" >> "$CALLS.runner"
        fi
        exit "${QUEUE_RUN_RC:-0}" ;;
    esac
    exit 0 ;;
esac
echo "conductor $*" >> "$CALLS"
exit "${CONDUCTOR_RC:-0}"
STUBEOF
cat > "$RSTUB/tmux" <<'STUBEOF'
#!/bin/sh
if [ "$1" = list-panes ] && [ -n "${TMUX_PANES:-}" ]; then
  printf '%s\n' "$TMUX_PANES"
  exit 0
fi
exit 1
STUBEOF
cat > "$RSTUB/launchctl" <<'STUBEOF'
#!/bin/sh
if [ "$1" = list ]; then
  printf 'PID\tStatus\tLabel\n%s\n' "${LAUNCHCTL_LIST:-}"
  exit 0
fi
echo "launchctl $*" >> "$CALLS"
STUBEOF
cat > "$RSTUB/ps" <<'STUBEOF'
#!/bin/sh
if [ "$1 $2 $3" = "-o tty= -p" ]; then
  printf '%s\n' "${FAKE_TTY:-}"
  exit 0
fi
exec /bin/ps "$@"
STUBEOF
cat > "$RSTUB/systemctl" <<'STUBEOF'
#!/bin/sh
case "$1 $2" in
  "--user show")
    echo "systemctl $*" >> "$CALLS.probe"
    if [ -n "${UNIT_SHOW_AFTER:-}" ] && [ -f "$CALLS.unit-restarted" ]; then
      printf '%s\n' "$UNIT_SHOW_AFTER"
    else
      printf '%s\n' "${UNIT_SHOW:-}"
    fi
    exit "${UNIT_SHOW_RC:-0}" ;;
  "--user restart")
    echo "systemctl $*" >> "$CALLS"
    rc=${UNIT_RESTART_RC:-0}
    if [ "$rc" = 0 ]; then
      : > "$CALLS.unit-restarted"
      if [ -n "${PROCESSES_AFTER:-}" ]; then cp "$PROCESSES_AFTER" "$PROCESSES_FILE"; fi
    fi
    exit "$rc" ;;
esac
echo "systemctl $*" >> "$CALLS"
exit 0
STUBEOF
# The backup (#4698). An installed TUI is put in the scratch home's ~/.cargo/bin by install_tui.
# sqlite3 runs the real one ($REAL_SQLITE3), but with SQLITE_BACKUP_FAIL=1 a `.backup` fails and
# with SQLITE_QUICK_CHECK_FAIL=1 a quick_check reports a corrupt page. Like macOS's sqlite3, a
# `-readonly` open of a database in WAL mode (header byte 18 is 2) with no -shm file fails with
# "unable to open database file (14)"; Linux's sqlite3 opens it (#4813). With
# SQLITE_READONLY_FAIL=1 every `-readonly` open of a trial copy (/.trial-) fails. On its first call after
# $BACKUP_PROBE/conductor.db exists, it writes that file's cksum to $CALLS.backup-sum: that is
# before the trial, which only copies the backup. df prints a `df -Pk` table
# with $DF_AVAIL_KB free when it is set, else runs the real df ($REAL_DF).
REAL_SQLITE3=$(command -v sqlite3)
REAL_DF=$(command -v df) || die "df not found"
export REAL_SQLITE3 REAL_DF
cat > "$RSTUB/sqlite3" <<'STUBEOF'
#!/bin/sh
if [ -n "${BACKUP_PROBE:-}" ] && [ -f "$BACKUP_PROBE/conductor.db" ] && [ ! -f "$CALLS.backup-sum" ]; then
  cksum < "$BACKUP_PROBE/conductor.db" > "$CALLS.backup-sum"
fi
if [ "${1:-}" = -readonly ]; then
  case "${SQLITE_READONLY_FAIL:-0}:${2:-}" in
    1:*/.trial-*)
      echo "Error: unable to open database \"$2\": unable to open database file" >&2
      exit 1 ;;
  esac
  if [ "$(od -An -tu1 -j18 -N1 "${2:-}" 2>/dev/null | tr -d ' ')" = 2 ] && [ ! -e "$2-shm" ]; then
    echo "Parse error in 3rd command line argument: unable to open database file (14)" >&2
    exit 1
  fi
fi
case "$*" in
  *".backup "*)
    if [ "${SQLITE_BACKUP_FAIL:-0}" = 1 ]; then echo "Error: disk I/O error" >&2; exit 1; fi ;;
  *quick_check*)
    if [ "${SQLITE_QUICK_CHECK_FAIL:-0}" = 1 ]; then
      printf '*** in database main ***\nPage 3: btreeInitPage() returns error code 11\n'
      exit 0
    fi ;;
esac
exec "$REAL_SQLITE3" "$@"
STUBEOF
cat > "$RSTUB/df" <<'STUBEOF'
#!/bin/sh
if [ -n "${DF_AVAIL_KB:-}" ]; then
  echo "Filesystem 1024-blocks Used Available Capacity Mounted on"
  echo "/dev/test 100000000 1 $DF_AVAIL_KB 1% /"
  exit 0
fi
exec "$REAL_DF" "$@"
STUBEOF
# The new build that `install-cli.sh --root DIR` puts in DIR/bin: `pipeline schema-versions`
# prints $NEW_SCHEMAS (default: conductor's schema 5, the seeded database's); `queue status
# --json` logs its CONDUCTOR_HOME, whether CONDUCTOR_DB_PATH is set and whether the install ran
# yet to $CALLS.trial, then fails with a migration error when TRIAL_FAIL=1, else sets the
# database in its CONDUCTOR_HOME to the versions in $NEW_SCHEMAS (a stand-in migration: a runkon
# table it lacks is made) and puts it in WAL mode, as the real build does.
NEW_BUILD_STUB="$RSTUB/new-build-conductor"
export NEW_BUILD_STUB
cat > "$NEW_BUILD_STUB" <<'STUBEOF'
#!/bin/sh
case "$*" in
  "pipeline schema-versions")
    if [ "${SCHEMAS_FAIL:-0}" = 1 ]; then echo "error: unrecognized subcommand 'schema-versions'" >&2; exit 2; fi
    if [ -n "${NEW_SCHEMAS:-}" ]; then printf '%s\n' "$NEW_SCHEMAS"; else printf 'conductor\t_conductor_meta\t5\n'; fi
    exit 0 ;;
  "queue status --json")
    if grep -qx install-cli "$CALLS" 2>/dev/null; then when=after-install; else when=before-install; fi
    echo "home=$CONDUCTOR_HOME db_path=${CONDUCTOR_DB_PATH-unset} $when" >> "$CALLS.trial"
    if [ "${TRIAL_FAIL:-0}" = 1 ]; then
      echo "Error: schema error: migration 6 failed: FOREIGN KEY constraint failed" >&2
      exit 42
    fi
    to=$(printf '%s\n' "${NEW_SCHEMAS:-}" | awk -F '\t' '$1 == "conductor" { print $3 }')
    [ -z "$to" ] || sqlite3 "$CONDUCTOR_HOME/conductor.db" "UPDATE _conductor_meta SET value = '$to' WHERE key = 'schema_version'"
    printf '%s\n' "${NEW_SCHEMAS:-}" | awk -F '\t' 'NF == 3 && $1 != "conductor" { print $2, $3 }' \
      | while read -r table version; do
          sqlite3 "$CONDUCTOR_HOME/conductor.db" "CREATE TABLE IF NOT EXISTS $table (version INTEGER PRIMARY KEY);
            INSERT OR IGNORE INTO $table VALUES ($version)" < /dev/null
        done
    sqlite3 "$CONDUCTOR_HOME/conductor.db" "PRAGMA journal_mode = WAL" > /dev/null < /dev/null
    echo '{}'
    exit 0 ;;
esac
exit 1
STUBEOF
chmod +x "$RSTUB/gh" "$RSTUB/claude" "$RSTUB/conductor" "$RSTUB/tmux" "$RSTUB/launchctl" "$RSTUB/ps" "$RSTUB/systemctl" \
  "$RSTUB/sqlite3" "$RSTUB/df" "$NEW_BUILD_STUB"
EMPTY_PROC=$(scratch_dir)
export FINISH_PROC_ROOT="$EMPTY_PROC"
ASSETS="conductor-pipeline-base-0.9.9.tar.gz conductor-pipeline-base-0.9.9.tar.gz.sha256"

# install-cli.sh stub: logs `install-cli` and exits INSTALL_CLI_RC, recording whether
# $BACKUP_PROBE exists then in $CALLS.backup-at-install, and installs 0.9.9 as the build of the
# runner's agent when RUNNER_AGENT_DIR is set. With --root DIR it logs `install-cli --root`, puts
# the new build's stub in DIR/bin and exits PREBUILD_RC.
write_install_stub() {
  cat > install-cli.sh <<'STUBEOF'
#!/bin/sh
if [ "${1:-}" = --root ]; then
  echo "install-cli --root" >> "$CALLS"
  mkdir -p "$2/bin" && cp "$NEW_BUILD_STUB" "$2/bin/conductor"
  exit "${PREBUILD_RC:-0}"
fi
echo install-cli >> "$CALLS"
if [ -n "${BACKUP_PROBE:-}" ]; then
  if [ -d "$BACKUP_PROBE" ]; then echo yes; else echo no; fi >> "$CALLS.backup-at-install"
fi
if [ -n "${RUNNER_AGENT_DIR:-}" ] && [ "${INSTALL_CLI_RC:-0}" = 0 ]; then
  echo 0.9.9 > "$RUNNER_AGENT_DIR/installed"
fi
exit "${INSTALL_CLI_RC:-0}"
STUBEOF
  chmod +x install-cli.sh
}

# new_release_clone — new_clone plus the install-cli.sh stub and a pushed `release: 0.9.9`
# commit tagged v0.9.9, so step 1 sees an already released version.
new_release_clone() {
  new_clone
  write_install_stub
  git add -A
  git commit -q -m "install stub"
  commit_file "$clone" release.txt x "release: 0.9.9"
  git tag -a v0.9.9 -m v0.9.9
  git push -q origin main v0.9.9 >/dev/null 2>&1 || die "git push failed"
}

run_release_finish() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(HOME="$FHOME" PATH="$RSTUB:$PATH" bash "$clone/scripts/release/finish.sh" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

case_begin "assets present: runs conductor pipeline fetch after install-cli.sh, exit 0"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "pipeline base assets present"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
assert_eq "conductor dev processes --json
conductor dev processes --json" "$(grep -F "dev processes" "$CALLS.probe")" "probe calls (the MCP servers before the install, the stale servers after it)"
assert_stdout_contains "no running server predates the install"

case_begin "an open milestone is closed, then the tickets are synced before the install"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
MS_STATE=open GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "closed milestone 0.9.9"
assert_eq "conductor tickets sync scratch
conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"

case_begin "a failed tickets sync only warns, and the script carries on"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
MS_STATE=open TICKETS_SYNC_RC=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "warning: conductor tickets sync scratch failed"
assert_stdout_not_contains "Left over from this run"
grep -qx install-cli "$CALLS" || fail "didn't reach the install: $(cat "$CALLS")"

case_begin "an already closed milestone runs no tickets sync"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "milestone 0.9.9 is already closed"
if grep -q "tickets sync" "$CALLS"; then fail "synced the tickets: $(cat "$CALLS")"; fi

case_begin "--dry-run with an open milestone prints the sync and runs none"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
MS_STATE=open GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would close milestone 0.9.9 (#1) and run conductor tickets sync scratch"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi

# new_tagged_clone TAG_AT — like new_release_clone, but with commits after `release: 0.9.9`
# and the tag placed by TAG_AT: "late" (a later commit on main, as when the Release
# workflow was started by hand after a late change), "past" (after a second `release:`
# commit) or "side" (a commit that isn't on main). Sets RELEASE_SHA.
new_tagged_clone() {
  new_clone
  write_install_stub
  git add -A
  git commit -q -m "install stub"
  commit_file "$clone" release.txt x "release: 0.9.9"
  RELEASE_SHA=$(git rev-parse HEAD)
  commit_file "$clone" late.txt x "late change"
  case $1 in
    late) git tag -a v0.9.9 -m v0.9.9 ;;
    past)
      commit_file "$clone" release.txt y "release: 0.9.10"
      git tag -a v0.9.9 -m v0.9.9 ;;
    side)
      git checkout -q -b side
      commit_file "$clone" side.txt x "side"
      git tag -a v0.9.9 -m v0.9.9
      git checkout -q main ;;
  esac
  git push -q origin main v0.9.9 >/dev/null 2>&1 || die "git push failed"
}

case_begin "tag on a later commit after the release commit: accepted, says how far, exit 0"
new_tagged_clone late
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "already released"
assert_stdout_contains "1 commit(s) after the release commit ${RELEASE_SHA:0:8}"
assert_stdout_contains "pipeline base assets present"

case_begin "tag past another release commit: refused, exit 1"
new_tagged_clone past
CALLS=$(scratch_dir)/calls
export CALLS
RUN_SHA=$RELEASE_SHA GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "neither the release commit $RELEASE_SHA nor a later commit on main"
if [ -e "$CALLS" ]; then fail "ran past step 1: $(cat "$CALLS")"; fi

case_begin "tag on a commit that isn't on main: refused, exit 1"
new_tagged_clone side
CALLS=$(scratch_dir)/calls
export CALLS
RUN_SHA=$RELEASE_SHA GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "neither the release commit $RELEASE_SHA nor a later commit on main"

case_begin "a failed fetch is listed as left over, exit 1"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" CONDUCTOR_RC=1 run_release_finish 0.9.9
assert_exit 1
assert_stdout_contains "Left over from this run"
assert_stdout_contains "fetch the pipeline base: conductor pipeline fetch 0.9.9"

case_begin "a missing asset is listed as left over, and the fetch is skipped"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="conductor-pipeline-base-0.9.9.tar.gz" run_release_finish 0.9.9
assert_exit 1
assert_stdout_contains "has no asset conductor-pipeline-base-0.9.9.tar.gz.sha256"
assert_stdout_contains "missing the pipeline base asset conductor-pipeline-base-0.9.9.tar.gz.sha256"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
conductor queue resume" "$(cat "$CALLS")" "calls"

case_begin "--dry-run prints the fetch and takes no action"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "would run: conductor pipeline fetch 0.9.9"
assert_stdout_contains "would run: ./install-cli.sh"
assert_stdout_contains "no server is running"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi

# --- The stale-server notice (#3668, #3680, #4326) ----------------------------------------------
# Stale-web fixtures: a real `sleep` stands in for the running server (started through bash
# so it isn't this shell's child and is reaped when it dies), registered in $PROCESSES_FILE.
# finish.sh must never signal it: every case checks it is still alive, then kills it.
new_web_fixture() {
  local d
  d=$(scratch_dir)
  export PROCESSES_FILE="$d/processes.json"
  WEB_PID=$(bash -c 'sleep 300 >/dev/null 2>&1 </dev/null & echo $!')
}

# write_web STALE [KIND] — register $WEB_PID as a server, stale (true) or not (false): KIND `web`
# (the default) is a conductor-web of 0.42, `server` one started with `conductor server run`.
write_web() {
  local reason=null kind=${2:-web} exe=/usr/local/bin/conductor-web
  if [ "$1" = true ]; then reason='"binary rebuilt after process started"'; fi
  if [ "$kind" = server ]; then exe=/usr/local/bin/conductor; fi
  printf '[{"kind":"%s","pid":%s,"exe":"%s","git_sha":"old","started_at":"","cwd":null,"disk_git_sha":null,"stale":%s,"reason":%s}]\n' \
    "$kind" "$WEB_PID" "$exe" "$1" "$reason" > "$PROCESSES_FILE"
}

end_web_fixture() {
  alive "$WEB_PID" || fail "the web pid $WEB_PID was signalled"
  kill "$WEB_PID" 2>/dev/null
  unset PROCESSES_FILE WEB_PID FAKE_TTY TMUX_PANES LAUNCHCTL_LIST
}

alive() { kill -0 "$1" 2>/dev/null; }

# Output from the "Remaining manual steps" line on, and from "Left over from this run" on.
manual_section() { sed -n '/Remaining manual steps/,$p' <<<"$STDOUT"; }
leftover_section() { sed -n '/Left over from this run/,$p' <<<"$STDOUT"; }

case_begin "a stale web in a tmux pane is listed under the manual steps, exit 0"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true
export FAKE_TTY=ttys042 TMUX_PANES="/dev/ttys042 %7 work:3.1"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_not_contains "Left over from this run"
grep -qF "restart conductor-web pid $WEB_PID (tmux pane work:3.1): binary rebuilt after process started; stop it and start \`conductor server run\` there" <<<"$(manual_section)" \
  || fail "the stale web is not under the manual steps: $STDOUT"
assert_eq "conductor dev processes --json
conductor dev processes --json" "$(grep -F "dev processes" "$CALLS.probe")" "probe calls (the MCP servers before the install, the stale servers after it)"
end_web_fixture

case_begin "a stale web with a tty and no tmux pane names the tty"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true
export FAKE_TTY=ttys042
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qF "restart conductor-web pid $WEB_PID (tty ttys042): binary rebuilt after process started; stop it and start \`conductor server run\` there" <<<"$(manual_section)" \
  || fail "the stale web is not under the manual steps with its tty: $STDOUT"
end_web_fixture

case_begin "a stale web with no tty has no location; the notice leaves the exit code alone"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true
GH_ASSETS="$ASSETS" CONDUCTOR_RC=1 run_release_finish 0.9.9
assert_exit 1
grep -qF "restart conductor-web pid $WEB_PID: binary rebuilt after process started; stop it and start \`conductor server run\`" <<<"$(manual_section)" \
  || fail "the stale web is not under the manual steps: $STDOUT"
if grep -qF "restart conductor-web" <<<"$(leftover_section)"; then
  fail "the stale web was listed as left over: $STDOUT"
fi
assert_stdout_contains "fetch the pipeline base: conductor pipeline fetch 0.9.9"
end_web_fixture

case_begin "an old web in a launchd job gets the move-server.sh command, and no job is changed"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true
LAUNCHCTL_LIST=$(printf '%s\t0\tcom.example.conductor' "$WEB_PID")
export LAUNCHCTL_LIST
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qF "restart conductor-web pid $WEB_PID (launchd job com.example.conductor): binary rebuilt after process started; make the job run \`conductor server run\` with: scripts/release/move-server.sh plist com.example.conductor" <<<"$(manual_section)" \
  || fail "the launchd job is not under the manual steps: $STDOUT"
if grep -q launchctl "$CALLS"; then fail "changed a launchd job: $(cat "$CALLS")"; fi
end_web_fixture

case_begin "a stale server of the new kind is listed too, with the kickstart of its launchd job"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
export FAKE_TTY=ttys042 TMUX_PANES="/dev/ttys042 %7 work:3.1"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qxF "  restart the conductor server pid $WEB_PID (tmux pane work:3.1): binary rebuilt after process started" <<<"$(manual_section)" \
  || fail "the stale server is not under the manual steps: $STDOUT"
LAUNCHCTL_LIST=$(printf '%s\t0\tcom.example.conductor' "$WEB_PID")
export LAUNCHCTL_LIST
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
grep -qF "(launchd job com.example.conductor): binary rebuilt after process started; run: launchctl kickstart -k gui/$(id -u)/com.example.conductor" <<<"$(manual_section)" \
  || fail "no kickstart command for the launchd job: $STDOUT"
end_web_fixture

case_begin "a web that isn't stale isn't listed"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web false
export FAKE_TTY=ttys042 TMUX_PANES="/dev/ttys042 %7 work:3.1"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "no running server predates the install"
assert_stdout_not_contains "restart conductor-web"
end_web_fixture

case_begin "--dry-run lists the stale web it would report and runs nothing"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true
export FAKE_TTY=ttys042 TMUX_PANES="/dev/ttys042 %7 work:3.1"
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "would report: restart conductor-web pid $WEB_PID (tmux pane work:3.1): binary rebuilt after process started"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
end_web_fixture

# --- The server's launchd agent (#4325) ---------------------------------------------------------
# agent_json RUNS_CONDUCTOR_WEB STALE [HOST PORT PLAIN] — an installed, running agent, pid $WEB_PID.
agent_json() {
  printf '{"installed":true,"loaded":true,"running":true,"pid":%s,"runs_conductor_web":%s,"stale":%s,"stale_reason":"another build","host":%s,"port":%s,"allow_plain_http":%s,"build":{"version":"0.9.9","git_sha":"abc1234"}}' \
    "$WEB_PID" "$1" "$2" "${3:-null}" "${4:-null}" "${5:-false}"
}
end_agent_case() { unset AGENT_JSON AGENT_AFTER AGENT_RC AGENT_STATUS_RC; end_web_fixture; }

case_begin "server agent: an installed one is restarted after the install, and its build checked"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
AGENT_JSON=$(agent_json false true)
AGENT_AFTER=$(agent_json false false)
export AGENT_JSON AGENT_AFTER
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
conductor server restart
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
assert_stdout_contains "the server agent runs build abc1234 (0.9.9), pid $WEB_PID"
assert_stdout_contains "no running server predates the install"
end_agent_case

case_begin "server agent: one that runs conductor-web is replaced and keeps its address"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
AGENT_JSON=$(agent_json true true '"0.0.0.0"' 4000 true)
AGENT_AFTER=$(agent_json false false)
export AGENT_JSON AGENT_AFTER
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qxF "conductor server install --host 0.0.0.0 --port 4000 --allow-plain-http" "$CALLS" \
  || fail "the agent was not replaced with its address: $(cat "$CALLS")"
# Without an address of its own it gets the defaults.
rm "$CALLS"
AGENT_JSON=$(agent_json true true)
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qxF "conductor server install" "$CALLS" || fail "the agent was not replaced: $(cat "$CALLS")"
end_agent_case

case_begin "server agent: without one, or without a readable status, the manual step stays"
for rc in 0 1; do
  new_release_clone
  CALLS=$(scratch_dir)/calls
  export CALLS
  new_web_fixture
  write_web true server
  AGENT_STATUS_RC=$rc
  export AGENT_STATUS_RC
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
  assert_exit 0
  grep -qF "restart the conductor server pid $WEB_PID" <<<"$(manual_section)" \
    || fail "the stale server is not under the manual steps (status exit $rc): $STDOUT"
  if grep -q "conductor server" "$CALLS"; then fail "touched an agent: $(cat "$CALLS")"; fi
  end_agent_case
done

case_begin "server agent: a failed restart is left over with the command, and the queue resumes"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
AGENT_JSON=$(agent_json false true)
export AGENT_JSON AGENT_RC=1
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
grep -qF "(conductor server restart failed): conductor server restart; then check: conductor server status" <<<"$(leftover_section)" \
  || fail "the failed restart is not left over: $STDOUT"
grep -qxF "conductor queue resume" "$CALLS" || fail "the queue was not resumed: $(cat "$CALLS")"
end_agent_case

case_begin "server agent: one still on the old build, or not running, after the restart is left over"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
AGENT_JSON=$(agent_json false true)
export AGENT_JSON
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
grep -qF "it still runs an old build (another build)" <<<"$(leftover_section)" \
  || fail "the old build is not left over: $STDOUT"
AGENT_AFTER='{"installed":true,"running":false,"pid":null,"stale":false,"build":null}'
export AGENT_AFTER
rm "$CALLS"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
grep -qF "it isn't running" <<<"$(leftover_section)" \
  || fail "the stopped agent is not left over: $STDOUT"
end_agent_case

case_begin "server agent: --dry-run names the command, leaves its pid out and runs nothing"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true
AGENT_JSON=$(agent_json true true null 4000)
export AGENT_JSON
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "would run: conductor server install --port 4000, and check the server's build"
assert_stdout_contains "no other server is running"
assert_stdout_not_contains "would report"
AGENT_JSON=$(agent_json false false)
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_stdout_contains "would run: conductor server restart, and check the server's build"
export AGENT_STATUS_RC=2
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_stdout_contains "would restart the server's launchd agent, if installed"
assert_stdout_contains "would report: restart conductor-web pid $WEB_PID"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
end_agent_case

# --- A server that has never had a key (#4538) -------------------------------------------------
NO_KEY_WARNING="warning: the conductor server has no key, so it takes no changes now, and answers only this machine"
KEY_STEP="  make a key for each device: conductor server key create <name>"

case_begin "warns and adds a manual step when the server has no key"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
KEYS_JSON='{"keys":[]}' GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "$NO_KEY_WARNING"
grep -qxF "$KEY_STEP" <<<"$(manual_section)" || fail "no manual step to make a key: $STDOUT"
grep -qxF "conductor server key list --json" "$CALLS.probe" || fail "no key list: $(cat "$CALLS.probe")"
rm -f "$CALLS"
KEYS_JSON='{"keys":[]}' GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "$NO_KEY_WARNING"
grep -qxF "$KEY_STEP" <<<"$(manual_section)" || fail "the dry run has no manual step to make a key: $STDOUT"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi

case_begin "says nothing about keys when the server has a key or an old token"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_not_contains "has no key"
assert_stdout_not_contains "conductor server key create"
mkdir -p "$FHOME/.conductor"
echo old-token > "$FHOME/.conductor/server-token"
KEYS_JSON='{"keys":[]}' GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_not_contains "has no key"
assert_stdout_not_contains "conductor server key create"
rm -f "$FHOME/.conductor/server-token"

# --- A server in a systemd user unit (#4644) ----------------------------------------------------
USER_UNIT=/user.slice/user-1000.slice/user@1000.service/app.slice/conductor-server.service
UNIT_RESTART="systemctl --user restart conductor-server.service"

# new_unit_fixture CGROUP_PATH — a /proc stand-in where $WEB_PID's cgroup is CGROUP_PATH.
new_unit_fixture() {
  FINISH_PROC_ROOT=$(scratch_dir)
  export FINISH_PROC_ROOT
  mkdir -p "$FINISH_PROC_ROOT/$WEB_PID"
  printf '0::%s\n' "$1" > "$FINISH_PROC_ROOT/$WEB_PID/cgroup"
}

# unit_show MAINPID KILLMODE — what `systemctl --user show -p MainPID,KillMode` prints, here
# with KillMode first, so the order isn't relied on.
unit_show() { printf 'KillMode=%s\nMainPID=%s' "$2" "$1"; }

# write_after PID STALE — $PROCESSES_AFTER: the server unit's new process PID, on build eff57b55.
write_after() {
  local reason=null
  if [ "$2" = true ]; then reason='"binary rebuilt after process started"'; fi
  PROCESSES_AFTER=$(scratch_dir)/after.json
  export PROCESSES_AFTER
  printf '[{"kind":"server","pid":%s,"exe":"/usr/local/bin/conductor","git_sha":"eff57b55","started_at":"","cwd":null,"disk_git_sha":null,"stale":%s,"reason":%s}]\n' \
    "$1" "$2" "$reason" > "$PROCESSES_AFTER"
}

end_unit_case() {
  unset UNIT_SHOW UNIT_SHOW_AFTER UNIT_SHOW_RC UNIT_RESTART_RC PROCESSES_AFTER
  export FINISH_PROC_ROOT="$EMPTY_PROC"
  end_web_fixture
}

case_begin "systemd user unit: a stale server with KillMode=process is restarted once after the install, and its build checked"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show "$WEB_PID" process)
UNIT_SHOW_AFTER=$(unit_show 40112 process)
export UNIT_SHOW UNIT_SHOW_AFTER
write_after 40112 false
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
$UNIT_RESTART
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
assert_stdout_contains "the conductor server is the systemd user unit conductor-server.service; running: $UNIT_RESTART"
assert_stdout_contains "the server unit runs build eff57b55, pid 40112"
assert_stdout_not_contains "Left over from this run"
if grep -qF "pid $WEB_PID" <<<"$(manual_section)"; then fail "the restarted server is a manual step: $STDOUT"; fi
end_unit_case

case_begin "systemd user unit: with another KillMode nothing is restarted, and the manual step has the reason and the command"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show "$WEB_PID" control-group)
export UNIT_SHOW
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qxF "  restart the conductor server pid $WEB_PID (systemd user unit conductor-server.service): binary rebuilt after process started; its KillMode is control-group, so a restart also stops workflow runs it started; once none is running: $UNIT_RESTART" <<<"$(manual_section)" \
  || fail "the blocked unit is not under the manual steps: $STDOUT"
if grep -q "^systemctl" "$CALLS"; then fail "ran systemctl: $(cat "$CALLS")"; fi
end_unit_case

case_begin "systemd user unit: a failed restart is left over with the command, and the queue resumes"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show "$WEB_PID" process)
export UNIT_SHOW UNIT_RESTART_RC=1
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
grep -qF "update the server unit ($UNIT_RESTART failed): $UNIT_RESTART; then check: conductor dev processes" <<<"$(leftover_section)" \
  || fail "the failed restart is not left over: $STDOUT"
grep -qxF "conductor queue resume" "$CALLS" || fail "the queue was not resumed: $(cat "$CALLS")"
end_unit_case

case_begin "systemd user unit: one still on the old build, or with no new main process, after the restart is left over"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show "$WEB_PID" process)
UNIT_SHOW_AFTER=$(unit_show 40112 process)
export UNIT_SHOW UNIT_SHOW_AFTER
write_after 40112 true
GH_ASSETS="$ASSETS" FINISH_UNIT_WAIT_SECS=1 run_release_finish 0.9.9
assert_exit 1
grep -qF "update the server unit (it still runs an old build (binary rebuilt after process started)): $UNIT_RESTART; then check: conductor dev processes" <<<"$(leftover_section)" \
  || fail "the old build is not left over: $STDOUT"
grep -qxF "conductor queue resume" "$CALLS" || fail "the queue was not resumed: $(cat "$CALLS")"
# MainPID unchanged after the restart.
unset UNIT_SHOW_AFTER PROCESSES_AFTER
write_web true server
rm -f "$CALLS" "$CALLS.unit-restarted"
GH_ASSETS="$ASSETS" FINISH_UNIT_WAIT_SECS=0 run_release_finish 0.9.9
assert_exit 1
grep -qF "update the server unit (it has no new main process): $UNIT_RESTART; then check: conductor dev processes" <<<"$(leftover_section)" \
  || fail "the unchanged main process is not left over: $STDOUT"
end_unit_case

case_begin "systemd user unit: a server that isn't stale isn't restarted"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web false server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show "$WEB_PID" process)
export UNIT_SHOW
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "no running server predates the install"
if grep -q "^systemctl" "$CALLS"; then fail "ran systemctl: $(cat "$CALLS")"; fi
end_unit_case

case_begin "systemd user unit: one whose main process is another pid is named, and not restarted"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show 99999 process)
export UNIT_SHOW
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qxF "  restart the conductor server pid $WEB_PID (systemd user unit conductor-server.service): binary rebuilt after process started" <<<"$(manual_section)" \
  || fail "the unit is not named under the manual steps: $STDOUT"
if grep -q "^systemctl" "$CALLS"; then fail "ran systemctl: $(cat "$CALLS")"; fi
end_unit_case

case_begin "systemd system unit: named in the manual step, and not restarted"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture /system.slice/conductor-server.service
UNIT_SHOW=$(unit_show "$WEB_PID" process)
export UNIT_SHOW
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
grep -qxF "  restart the conductor server pid $WEB_PID (systemd system unit conductor-server.service): binary rebuilt after process started" <<<"$(manual_section)" \
  || fail "the system unit is not named under the manual steps: $STDOUT"
if grep -q "^systemctl" "$CALLS" "$CALLS.probe"; then fail "ran systemctl: $(cat "$CALLS" "$CALLS.probe")"; fi
end_unit_case

case_begin "systemd user unit: --dry-run prints the restart and calls only systemctl --user show"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_web true server
new_unit_fixture "$USER_UNIT"
UNIT_SHOW=$(unit_show "$WEB_PID" process)
export UNIT_SHOW
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would run: $UNIT_RESTART, and check the server's build"
assert_stdout_not_contains "would report: restart the conductor server"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
grep -qxF "systemctl --user show conductor-server.service -p MainPID,KillMode" "$CALLS.probe" \
  || fail "no systemctl --user show: $(cat "$CALLS.probe")"
other_systemctl=$(grep -v "^systemctl --user show " "$CALLS.probe" | grep "^systemctl" || true)
if [ -n "$other_systemctl" ]; then
  fail "dry run called another systemctl command: $(cat "$CALLS.probe")"
fi
end_unit_case

# --- The queue hold around the install (#4232) -----------------------------------------------
# queue_seq STATUS... — `queue status --json` answers these in turn, then the last one again.
queue_seq() {
  local i=0 j
  QUEUE_SEQ_DIR=$(scratch_dir)
  export QUEUE_SEQ_DIR
  for j in "$@"; do
    i=$((i + 1))
    printf '%s\n' "$j" > "$QUEUE_SEQ_DIR/$i.json"
  done
}
end_queue_case() { unset QUEUE_SEQ_DIR QUEUE_JSON ACTIVE_JSON; }
BUSY_UP='{"in_flight":true,"runner":{"pause":null,"running":true},"items":[{"repo":"app","ticket":"9","state":"running","workflow_run_id":"R9","merge_run_id":null,"check":null}]}'
IDLE_UP='{"in_flight":false,"runner":{"pause":{"reason":"installing 0.9.9"},"running":true},"items":[]}'
DOWN='{"in_flight":false,"runner":{"pause":{"reason":"installing 0.9.9"},"running":false},"items":[]}'
BUSY_DOWN='{"in_flight":true,"runner":{"pause":null,"running":false},"items":[{"repo":"app","ticket":"9","state":"running","workflow_run_id":"R9","merge_run_id":null,"check":null}]}'

case_begin "queue hold: pauses, waits for the drain, stops the runner, installs, starts it, fetches, resumes"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
queue_seq "$BUSY_UP" "$IDLE_UP" "$DOWN"
GH_ASSETS="$ASSETS" FINISH_QUEUE_POLL_SECS=0 run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "waiting for the queue to drain: app#9 (running)"
assert_stdout_contains "stopped the queue runner"
assert_stdout_contains "resumed the queue"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue stop
install-cli
conductor queue run
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
end_queue_case

case_begin "queue hold with the runner's launchd agent installed: stops the runner, which runs the new build afterwards"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
RUNNER_AGENT_DIR=$(scratch_dir)
export RUNNER_AGENT_DIR
echo 0.9.8 > "$RUNNER_AGENT_DIR/installed"
queue_seq "$BUSY_UP" "$IDLE_UP" "$DOWN"
GH_ASSETS="$ASSETS" FINISH_QUEUE_POLL_SECS=0 run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "stopped the queue runner"
assert_stdout_contains "started the queue runner again"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue stop
install-cli
conductor queue run
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
assert_eq "runner stopped
runner build 0.9.9" "$(cat "$CALLS.runner")" "the agent's runner"
unset RUNNER_AGENT_DIR
end_queue_case

case_begin "queue hold: a queue already paused keeps its pause, and isn't resumed"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
export QUEUE_JSON='{"in_flight":false,"runner":{"pause":{"reason":"a person"},"running":false},"items":[]}'
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "the queue is already paused; keeping that pause"
assert_stdout_contains "the queue was paused before finish.sh; left paused"
assert_eq "install-cli
conductor pipeline fetch 0.9.9" "$(cat "$CALLS")" "calls"
end_queue_case

case_begin "queue hold: a failed install-cli.sh leaves the queue paused and prints the resume command"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" INSTALL_CLI_RC=1 run_release_finish 0.9.9
assert_exit_nonzero
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli" "$(cat "$CALLS")" "calls"
assert_stderr_contains "the queue is left paused (installing 0.9.9); once fixed, resume it with: conductor queue resume"
end_queue_case

case_begin "queue hold: a failed install-cli.sh after a runner stop also prints how to start it"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
queue_seq "$BUSY_UP" "$IDLE_UP" "$DOWN"
GH_ASSETS="$ASSETS" FINISH_QUEUE_POLL_SECS=0 INSTALL_CLI_RC=1 run_release_finish 0.9.9
assert_exit_nonzero
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue stop
install-cli" "$(cat "$CALLS")" "calls"
assert_stderr_contains "start it with: conductor queue run"
assert_stderr_contains "resume it with: conductor queue resume"
end_queue_case

case_begin "queue hold: a failed migration after the install says the database is unchanged and how to go back"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
queue_seq "$BUSY_UP" "$IDLE_UP" "$DOWN"
GH_ASSETS="$ASSETS" FINISH_QUEUE_POLL_SECS=0 STUB_MIGRATION_FAIL=1 run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "error: conductor 0.9.9 could not migrate the database: Error: schema error: migration 117 added 38 foreign key violation(s); rolled back"
assert_stderr_contains "the migration rolled back: the database is unchanged"
assert_stderr_contains "to go back to 0.9.8: git checkout v0.9.8 && ./install-cli.sh && git checkout main"
assert_stderr_contains "start it with: conductor queue run"
assert_stderr_contains "resume it with: conductor queue resume"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue stop
install-cli" "$(cat "$CALLS")" "calls"
end_queue_case

case_begin "queue hold: a queue that doesn't drain in time stops with what is in flight, installs nothing"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
export QUEUE_JSON="$BUSY_DOWN"
GH_ASSETS="$ASSETS" FINISH_QUEUE_WAIT_SECS=0 FINISH_QUEUE_POLL_SECS=0 run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "the queue still has work in flight after 0s: app#9 (running)"
assert_stderr_contains "resume it with: conductor queue resume"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9" "$(cat "$CALLS")" "calls"
end_queue_case

case_begin "queue hold: a failed pause stops before anything is installed"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" PAUSE_RC=1 run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "could not pause the queue"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9" "$(cat "$CALLS")" "calls"
case "$STDERR" in *"left paused"*) fail "a pause that failed is reported as left: $STDERR" ;; esac
end_queue_case

case_begin "queue hold: a failed runner start holds the pause"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
queue_seq "$BUSY_UP" "$IDLE_UP" "$DOWN"
GH_ASSETS="$ASSETS" FINISH_QUEUE_POLL_SECS=0 QUEUE_RUN_RC=1 run_release_finish 0.9.9
assert_exit 1
assert_stdout_contains "start the queue runner: conductor queue run"
assert_stdout_contains "the queue is still paused (installing 0.9.9); once the above is fixed: conductor queue resume"
case "$(cat "$CALLS")" in *"conductor queue resume"*) fail "resumed after a failed runner start: $(cat "$CALLS")" ;; esac
end_queue_case

case_begin "queue hold: warns about live runs outside the queue and at a gate, and installs anyway"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
export QUEUE_JSON='{"in_flight":false,"runner":{"pause":null,"running":false},"items":[
  {"repo":"app","ticket":"7","state":"gated","workflow_run_id":"G7","merge_run_id":null,"check":null},
  {"repo":"app","ticket":"8","state":"merged","workflow_run_id":"R8","merge_run_id":"M8","check":null}]}'
export ACTIVE_JSON='{"runs":[
  {"id":"OUT1","workflow_name":"iterate-pr","parent_workflow_run_id":null},
  {"id":"G7","workflow_name":"ticket-to-pr","parent_workflow_run_id":null},
  {"id":"M8","workflow_name":"verify-and-merge","parent_workflow_run_id":null},
  {"id":"CHILD","workflow_name":"review-pr","parent_workflow_run_id":"OUT1"}],"pending_usage_resumes":[]}'
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "warning: run OUT1 (iterate-pr) started outside the queue is still running"
assert_stdout_contains "warning: run G7 (ticket-to-pr) of a gated queue item waits at a gate"
assert_stdout_not_contains "M8"
assert_stdout_not_contains "CHILD"
grep -qx "install-cli" "$CALLS" || fail "did not install: $(cat "$CALLS")"
end_queue_case

case_begin "queue hold: --dry-run prints the pause, runner restart and resume, and runs nothing"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
export QUEUE_JSON="$BUSY_UP"
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains 'would run: conductor queue pause --let-merges-finish --reason "installing 0.9.9"'
assert_stdout_contains "for nothing in flight (now: app#9 (running))"
assert_stdout_contains "would run: conductor queue stop"
assert_stdout_contains "would run: conductor queue run"
assert_stdout_contains "would run: conductor queue resume"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
export QUEUE_JSON='{"in_flight":false,"runner":{"pause":{"reason":"a person"},"running":false},"items":[]}'
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "would keep that pause and not resume it"
assert_stdout_not_contains "would run: conductor queue resume"
end_queue_case

# --- The MCP servers to reconnect (#4699) -------------------------------------------------------
# mcp_exe NAME LINE — a fake MCP server binary that logs `mcp-version NAME` to $CALLS and prints LINE
# for --version, or exits 1 when LINE is empty. Prints its path.
MSTUB=$(scratch_dir)
mcp_exe() {
  local f="$MSTUB/$1"
  if [ -n "$2" ]; then
    printf '#!/bin/sh\necho "mcp-version %s" >> "$CALLS"\necho "%s"\n' "$1" "$2" > "$f"
  else
    printf '#!/bin/sh\necho "mcp-version %s" >> "$CALLS"\nexit 1\n' "$1" > "$f"
  fi
  chmod +x "$f"
  echo "$f"
}
# mcp_record PID EXE CWD — a `dev processes --json` record of an MCP server.
mcp_record() {
  printf '{"pid":%s,"kind":"mcp","exe":"%s","cwd":"%s","stale":false,"reason":null}' "$1" "$2" "$3"
}
RECONNECT="run /mcp reconnect conductor in the Claude Code session of MCP server pid"

case_begin "an MCP server from before 0.52.1 gets a reconnect step with its pid and folder"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
old=$(mcp_exe old "conductor 0.52.0 (abc1234 2026-12-01T00:00:00Z)")
new=$(mcp_exe new "conductor 0.52.1 (def5678 2026-12-20T00:00:00Z)")
PROCESSES_JSON="[$(mcp_record 4242 "$old" /work/app),$(mcp_record 4343 "$new" /work/other)]" \
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_not_contains "Left over from this run"
grep -qF "$RECONNECT 4242 (/work/app): its MCP server is from before 0.52.1 (0.52.0)" <<<"$(manual_section)" \
  || fail "no reconnect step for the old MCP server: $STDOUT"
if grep -qF "pid 4343" <<<"$(manual_section)"; then fail "a reconnect step for the new MCP server: $STDOUT"; fi
grep -qF "restart Claude Code (loads the updated plugin)" <<<"$(manual_section)" \
  || fail "no plugin restart step: $STDOUT"
# Read before the install, when the file is still the build that runs.
assert_eq "mcp-version old
mcp-version new
install-cli" "$(grep -E '^(mcp-version|install-cli)' "$CALLS")" "the versions are read before the install"

case_begin "only MCP servers from 0.52.1 on: no reconnect step, only the plugin restart"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
a=$(mcp_exe a "conductor 0.52.1 (def5678 2026-12-20T00:00:00Z)")
b=$(mcp_exe b "conductor 0.53.0 (fed8765 2027-01-20T00:00:00Z)")
PROCESSES_JSON="[$(mcp_record 51 "$a" /work/a),$(mcp_record 52 "$b" /work/b)]" \
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "every running MCP server switches to the new build by itself"
assert_eq "  restart Claude Code (loads the updated plugin)" "$(manual_section | sed -n 2p)" "the manual steps"
if grep -qF "/mcp" <<<"$(manual_section)"; then fail "a reconnect step: $STDOUT"; fi

case_begin "no MCP server: only the plugin restart"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_eq "  restart Claude Code (loads the updated plugin)" "$(manual_section | sed -n 2p)" "the manual steps"
if grep -qF "/mcp" <<<"$(manual_section)"; then fail "a reconnect step: $STDOUT"; fi

case_begin "an MCP server whose version can't be read counts as old"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
failing=$(mcp_exe failing "")
garbled=$(mcp_exe garbled "no version here")
PROCESSES_JSON="[$(mcp_record 61 "$failing" /work/f),$(mcp_record 62 "$garbled" /work/g),$(mcp_record 63 "$MSTUB/missing" /work/m)]" \
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_not_contains "Left over from this run"
for pid_cwd in "61 (/work/f)" "62 (/work/g)" "63 (/work/m)"; do
  grep -qF "$RECONNECT $pid_cwd: the version of its MCP server can't be read" <<<"$(manual_section)" \
    || fail "no reconnect step for $pid_cwd: $STDOUT"
done

case_begin "--dry-run names the MCP server to reconnect and installs nothing"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
old=$(mcp_exe old "conductor 0.51.0 (abc1234 2026-11-01T00:00:00Z)")
PROCESSES_JSON="[$(mcp_record 71 "$old" /work/d)]" GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would run: ./install-cli.sh"
grep -qF "$RECONNECT 71 (/work/d): its MCP server is from before 0.52.1 (0.51.0)" <<<"$(manual_section)" \
  || fail "no reconnect step in the dry run: $STDOUT"
if grep -q "^install-cli" "$CALLS"; then fail "the dry run installed: $(cat "$CALLS")"; fi

case_begin "unreadable processes: the reconnect step for every session, as before"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
PROCESSES_JSON="not json" GH_ASSETS="$ASSETS" run_release_finish 0.9.9
grep -qF "restart Claude Code (loads the updated plugin), or run /mcp reconnect conductor in each session whose MCP server is from before 0.52.1" <<<"$(manual_section)" \
  || fail "no generic reconnect step: $STDOUT"

# --- An old config section (#4326) --------------------------------------------------------------
case_begin "a [web] section with settings stops before anything runs, naming the file and line"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
old_home=$(scratch_dir)
printf '[general]\n\n[web]\nhosts = ["a.example"]\n' > "$old_home/config.toml"
GH_ASSETS="$ASSETS" CONDUCTOR_HOME="$old_home" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "$old_home/config.toml:3: the [web] section is now [server]"
assert_stderr_contains "nothing has run"
assert_stdout_not_contains "Step 1"
if [ -e "$CALLS" ]; then fail "ran something: $(cat "$CALLS")"; fi
GH_ASSETS="$ASSETS" CONDUCTOR_HOME="$old_home" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would stop here: error: $old_home/config.toml:3:"

case_begin "an empty [web] section doesn't stop it"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
old_home=$(scratch_dir)
printf '[web]\n\n[web.push]\nvapid_subject = "x"\n' > "$old_home/config.toml"
GH_ASSETS="$ASSETS" CONDUCTOR_HOME="$old_home" run_release_finish 0.9.9
assert_exit 0

# --- The backup before the install, and the migration trial (#4698) -----------------------------
# seed_home — a database at schema 5 with a `marker` row ('real-data') and a config.toml with a
# token, in the scratch home's ~/.conductor.
seed_home() {
  mkdir -p "$FHOME/.conductor"
  sqlite3 "$FHOME/.conductor/conductor.db" "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT);
    INSERT INTO _conductor_meta VALUES ('schema_version', '5');
    CREATE TABLE marker (v TEXT); INSERT INTO marker VALUES ('real-data');" || die "sqlite3 failed"
  echo 'token = "secret"' > "$FHOME/.conductor/config.toml"
}

# install_tui — an installed conductor-tui 0.9.8 in the scratch home's cargo bin folder; TUI is
# its path.
install_tui() {
  TUI=$FHOME/.cargo/bin/conductor-tui
  mkdir -p "$FHOME/.cargo/bin"
  printf '#!/bin/sh\necho "conductor-tui 0.9.8"\n' > "$TUI"
  chmod +x "$TUI"
}

# backup_case [notui] — new_release_clone, new CALLS, a seeded home and, unless `notui`, an
# installed TUI; BK is the default backups folder and BACKUP_PROBE the new backup's folder in it.
backup_case() {
  new_release_clone
  CALLS=$(scratch_dir)/calls
  export CALLS
  seed_home
  [ "${1:-}" = notui ] || install_tui
  BK=$FHOME/.conductor/backups
  BACKUP_PROBE=$BK/0.9.8
  export BACKUP_PROBE
}
end_backup_case() { unset BACKUP_PROBE; }

# seed_backup ROOT VERSION TIME [nomark] — a backup folder ROOT/VERSION, with finish.sh's mark
# at TIME unless `nomark`.
seed_backup() {
  mkdir -p "$1/$2"
  echo "old conductor" > "$1/$2/conductor"
  [ "${4:-}" = nomark ] || printf '{"version":"%s","time":"%s"}\n' "$2" "$3" > "$1/$2/made-by-finish.json"
}

mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }
dir_sum() { (cd "$1" && find . | LC_ALL=C sort && find . -type f | LC_ALL=C sort | xargs cat) | cksum; }
db_value() { sqlite3 "$1" "$2" 2>&1; }
installed() { grep -qx install-cli "$CALLS" 2>/dev/null; }
no_trial_dirs() {
  if ls -d "$1"/.trial-* >/dev/null 2>&1; then fail "a trial folder is left: $(ls -a "$1")"; fi
}

case_begin "backup: made after the pause and before the install, with the binaries, the config, the database and the mark"
backup_case
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_eq "no" "$(cat "$CALLS.backup-at-pause")" "backup folder at the pause"
assert_eq "yes" "$(cat "$CALLS.backup-at-install")" "backup folder at the install"
assert_eq "install-cli --root
conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
assert_stdout_contains "backup of conductor 0.9.8: $BK/0.9.8 ("
for f in conductor conductor-tui config.toml conductor.db made-by-finish.json; do
  [ -f "$BK/0.9.8/$f" ] || fail "the backup has no $f: $(ls -a "$BK/0.9.8")"
done
assert_eq "conductor-tui 0.9.8" "$("$BK/0.9.8/conductor-tui")" "the backed-up conductor-tui"
assert_eq 'token = "secret"' "$(cat "$BK/0.9.8/config.toml")" "the backed-up config"
assert_eq "real-data" "$(db_value "$BK/0.9.8/conductor.db" "SELECT v FROM marker")" "the backed-up database"
assert_eq "0.9.8" "$(jq -r .version "$BK/0.9.8/made-by-finish.json")" "the mark's version"
jq -e '.time | test("^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z$")' "$BK/0.9.8/made-by-finish.json" >/dev/null \
  || fail "the mark has no time: $(cat "$BK/0.9.8/made-by-finish.json")"
[ ! -e "$BK/0.9.8.partial" ] || fail "the .partial folder is left"
if ls -d "$TEST_TMP"/finish-build.* >/dev/null 2>&1; then fail "the pre-build's folder is left"; fi
end_backup_case

case_begin "backup: a failed copy, or a failed check of the copy, stops before the install"
for var in SQLITE_BACKUP_FAIL SQLITE_QUICK_CHECK_FAIL; do
  backup_case
  export "$var=1"
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
  unset "$var"
  assert_exit 1
  assert_stderr_contains "the backup failed: "
  assert_stderr_contains "nothing is installed"
  assert_stderr_contains "resume it with: conductor queue resume"
  if installed; then fail "installed after a failed backup ($var): $(cat "$CALLS")"; fi
  [ ! -e "$BK/0.9.8" ] || fail "a backup folder was made after a failure ($var)"
  end_backup_case
done
assert_stderr_contains "PRAGMA quick_check on the copy: *** in database main ***"

case_begin "backup: an existing folder with the mark is kept as it is, also with a trial, and the run goes on"
backup_case
seed_backup "$BK" 0.9.8 2020-01-01T00:00:00Z
before=$(dir_sum "$BK/0.9.8")
NEW_SCHEMAS=$'conductor\t_conductor_meta\t6' GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "a backup of conductor 0.9.8 made by finish.sh exists: $BK/0.9.8; keeping it"
assert_stdout_contains "the new build opened a copy of the database: conductor schema 5 -> 6"
assert_eq "$before" "$(dir_sum "$BK/0.9.8")" "the kept backup"
installed || fail "didn't install: $(cat "$CALLS")"
no_trial_dirs "$BK"
end_backup_case

case_begin "backup: --dry-run writes nothing, and prints what it would copy and whether there would be a trial"
backup_case
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would back up conductor 0.9.8 to $BK/0.9.8:"
assert_stdout_contains "[dry-run]   $RSTUB/conductor ("
assert_stdout_contains "[dry-run]   $TUI ("
assert_stdout_contains "[dry-run] would remove the TUI at $TUI"
assert_stdout_contains "[dry-run]   $FHOME/.conductor/config.toml ("
assert_stdout_contains "[dry-run]   $FHOME/.conductor/conductor.db, through sqlite3's backup"
assert_stdout_contains "try its migration on a copy of the database"
assert_stdout_contains "[dry-run] free space in $BK: "
[ ! -e "$BK" ] || fail "the dry run made $BK: $(ls -a "$BK")"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
if ls -d "$TEST_TMP"/finish-build.* >/dev/null 2>&1; then fail "the dry run built something"; fi
GH_ASSETS="$ASSETS" run_release_finish --dry-run --no-backup 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would skip the backup and the migration trial (--no-backup)"
end_backup_case

case_begin "backup: --no-backup makes no backup, no pre-build and no trial, and says so"
backup_case
NEW_SCHEMAS=$'conductor\t_conductor_meta\t6' GH_ASSETS="$ASSETS" run_release_finish --no-backup 0.9.9
assert_exit 0
assert_stdout_contains "skipping the backup and the migration trial (--no-backup)"
assert_eq "conductor queue pause --let-merges-finish --reason installing 0.9.9
install-cli
conductor pipeline fetch 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
[ ! -e "$BK" ] || fail "--no-backup made $BK"
[ ! -e "$CALLS.trial" ] || fail "--no-backup ran a trial: $(cat "$CALLS.trial")"
end_backup_case

case_begin "backup: a row that is only in the WAL is in the copy"
backup_case
command -v python3 >/dev/null 2>&1 || fail "python3 is required for this case"
db="$FHOME/.conductor/conductor.db"
sqlite3 "$db" "PRAGMA journal_mode=WAL" >/dev/null
ready=$(scratch_dir)/ready
python3 -I -c '
import sqlite3, sys, time
c = sqlite3.connect(sys.argv[1], isolation_level=None)
c.execute("PRAGMA wal_autocheckpoint=0")
c.execute("INSERT INTO marker VALUES (?)", ("wal-only",))
open(sys.argv[2], "w").close()
time.sleep(120)' "$db" "$ready" &
holder=$!
for _ in $(seq 1 100); do [ -f "$ready" ] && break; sleep 0.1; done
[ -f "$ready" ] || fail "the WAL holder didn't start"
# The premise: the main file alone hasn't got the row.
main_only=$(scratch_dir)/main-only.db
cp "$db" "$main_only"
assert_eq "0" "$(db_value "$main_only" "SELECT count(*) FROM marker WHERE v = 'wal-only'")" "the row in the main file alone"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
kill "$holder" 2>/dev/null
wait "$holder" 2>/dev/null
assert_exit 0
assert_eq "1" "$(db_value "$BK/0.9.8/conductor.db" "SELECT count(*) FROM marker WHERE v = 'wal-only'")" "the WAL-only row in the backup"
end_backup_case

case_begin "TUI: an installed conductor-tui is removed after the backup holds a copy"
backup_case
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_eq "conductor-tui 0.9.8" "$("$BK/0.9.8/conductor-tui")" "the backup's copy of the TUI"
[ ! -e "$TUI" ] || fail "the TUI is still installed"
assert_stdout_contains "removed the TUI ($TUI): it was removed in 0.56.0, and an old one can't open the new database; the backup holds a copy: $BK/0.9.8"
backup_line=$(grep -n -m1 "^backup of conductor 0.9.8" <<< "$STDOUT" | cut -d: -f1)
removed_line=$(grep -n -m1 "^removed the TUI" <<< "$STDOUT" | cut -d: -f1)
[ -n "$backup_line" ] && [ -n "$removed_line" ] && [ "$backup_line" -lt "$removed_line" ] \
  || fail "the TUI wasn't removed after the backup: $STDOUT"
end_backup_case

case_begin "TUI: with none installed, finish.sh says nothing about it"
backup_case notui
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
installed || fail "didn't install: $(cat "$CALLS")"
if printf '%s\n%s\n' "$STDOUT" "$STDERR" | grep -i tui >/dev/null; then
  fail "the output names the TUI: $STDOUT $STDERR"
fi
[ ! -e "$BK/0.9.8/conductor-tui" ] || fail "the backup has a TUI"
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
if printf '%s\n%s\n' "$STDOUT" "$STDERR" | grep -i tui >/dev/null; then
  fail "the dry run names the TUI: $STDOUT $STDERR"
fi
end_backup_case

case_begin "TUI: --no-backup removes it too, without naming a backup"
backup_case
GH_ASSETS="$ASSETS" run_release_finish --no-backup 0.9.9
assert_exit 0
[ ! -e "$TUI" ] || fail "the TUI is still installed"
assert_stdout_contains "removed the TUI ($TUI): it was removed in 0.56.0, and an old one can't open the new database"
assert_stdout_not_contains "the backup holds a copy"
end_backup_case

case_begin "backup: the folder is 700, the binaries 700, and the config, the database and the mark 600"
backup_case
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_eq 700 "$(mode_of "$BK/0.9.8")" "the folder's mode"
for f in conductor conductor-tui; do assert_eq 700 "$(mode_of "$BK/0.9.8/$f")" "$f's mode"; done
for f in config.toml conductor.db made-by-finish.json; do assert_eq 600 "$(mode_of "$BK/0.9.8/$f")" "$f's mode"; done
assert_eq "conductor conductor-tui conductor.db config.toml made-by-finish.json" \
  "$(cd "$BK/0.9.8" && LC_ALL=C ls -A | LC_ALL=C sort | tr '\n' ' ' | sed 's/ $//')" "the backup's files"
end_backup_case

case_begin "retention: after a successful install the third-newest backup with the mark is removed, by the mark's time"
backup_case
# By name 0.9.6 is older, by the mark's time 0.9.7 is.
seed_backup "$BK" 0.9.7 2020-01-01T00:00:00Z
seed_backup "$BK" 0.9.6 2020-02-01T00:00:00Z
mkdir -p "$FHOME/other"
seed_backup "$FHOME/other" 0.9.0 2019-01-01T00:00:00Z
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
[ ! -e "$BK/0.9.7" ] || fail "the oldest backup 0.9.7 is still there"
[ -d "$BK/0.9.6" ] || fail "the backup 0.9.6 was removed"
[ -d "$BK/0.9.8" ] || fail "the new backup was removed"
[ -d "$FHOME/other/0.9.0" ] || fail "a folder outside the backups folder was removed"
assert_stdout_contains "removed the backup of 0.9.7 ("
assert_stdout_contains "; kept 0.9.8 and 0.9.6"
end_backup_case

case_begin "retention: a folder without the mark is never removed or counted"
backup_case
seed_backup "$BK" 0.9.6 2020-02-01T00:00:00Z
seed_backup "$BK" 0.9.7 2020-03-01T00:00:00Z nomark
seed_backup "$BK" 0.9.5 2020-01-01T00:00:00Z
mkdir -p "$BK/0.9.4.partial"
printf '{"version":"0.9.4","time":"2019-01-01T00:00:00Z"}\n' > "$BK/0.9.4.partial/made-by-finish.json"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
[ -d "$BK/0.9.7" ] || fail "the folder without the mark was removed"
[ -d "$BK/0.9.6" ] || fail "0.9.6 was removed: the folder without the mark was counted"
[ -d "$BK/0.9.4.partial" ] || fail "a .partial folder of another version was removed"
[ ! -e "$BK/0.9.5" ] || fail "the oldest marked backup 0.9.5 is still there"
assert_stdout_contains "removed the backup of 0.9.5 ("
assert_stdout_contains "; kept 0.9.8 and 0.9.6"
end_backup_case

case_begin "retention: nothing is removed when the install or the database check fails, and the go-back text names the backup"
for fail_var in INSTALL_CLI_RC STUB_MIGRATION_FAIL; do
  backup_case
  seed_backup "$BK" 0.9.7 2020-01-01T00:00:00Z
  seed_backup "$BK" 0.9.6 2020-02-01T00:00:00Z
  export "$fail_var=1"
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
  unset "$fail_var"
  assert_exit_nonzero
  for d in 0.9.6 0.9.7 0.9.8; do [ -d "$BK/$d" ] || fail "$d was removed after a failure ($fail_var)"; done
  assert_stdout_not_contains "removed the backup"
  end_backup_case
done
assert_stderr_contains "to go back to 0.9.8: git checkout v0.9.8 && ./install-cli.sh && git checkout main"
assert_stderr_contains "the backup made before the install: $BK/0.9.8"

case_begin "retention: FINISH_BACKUP_KEEP=3 keeps three, and 0 is refused before anything runs"
backup_case
seed_backup "$BK" 0.9.5 2020-01-01T00:00:00Z
seed_backup "$BK" 0.9.6 2020-02-01T00:00:00Z
seed_backup "$BK" 0.9.7 2020-03-01T00:00:00Z
FINISH_BACKUP_KEEP=3 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
for d in 0.9.6 0.9.7 0.9.8; do [ -d "$BK/$d" ] || fail "$d was removed with FINISH_BACKUP_KEEP=3"; done
[ ! -e "$BK/0.9.5" ] || fail "the fourth backup 0.9.5 is still there"
assert_stdout_contains "kept 0.9.8, 0.9.7 and 0.9.6"
rm -f "$CALLS"
FINISH_BACKUP_KEEP=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "FINISH_BACKUP_KEEP must be a whole number, at least 1, got '0'"
if [ -e "$CALLS" ]; then fail "ran something: $(cat "$CALLS")"; fi
end_backup_case

case_begin "place: ~/.conductor/backups by default, and FINISH_BACKUP_DIR when set"
backup_case
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
[ -f "$FHOME/.conductor/backups/0.9.8/made-by-finish.json" ] || fail "no backup in the default place"
backup_case
disk=$(scratch_dir)/disk
BACKUP_PROBE=$disk/0.9.8
FINISH_BACKUP_DIR="$disk" GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "backup of conductor 0.9.8: $disk/0.9.8 ("
[ -f "$disk/0.9.8/made-by-finish.json" ] || fail "no backup in FINISH_BACKUP_DIR"
[ ! -e "$BK" ] || fail "a backup was made in the default place too"
assert_eq "yes" "$(cat "$CALLS.backup-at-install")" "backup folder at the install"
end_backup_case

case_begin "place: a folder without the mark at the new backup's own path stops before the install, naming it"
backup_case
seed_backup "$BK" 0.9.8 x nomark
before=$(dir_sum "$BK/0.9.8")
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "$BK/0.9.8 exists, but finish.sh didn't make it"
assert_stderr_contains "nothing is installed"
if installed; then fail "installed: $(cat "$CALLS")"; fi
assert_eq "$before" "$(dir_sum "$BK/0.9.8")" "the folder without the mark"
end_backup_case

case_begin "partial: the .partial folder of an interrupted copy, or of one that failed its check, is replaced and the run goes on"
backup_case
mkdir -p "$BK/0.9.8.partial"
echo junk > "$BK/0.9.8.partial/junk"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
[ -f "$BK/0.9.8/made-by-finish.json" ] || fail "no backup after a leftover .partial"
[ ! -e "$BK/0.9.8/junk" ] || fail "the leftover's file is in the backup"
[ ! -e "$BK/0.9.8.partial" ] || fail "the .partial folder is left"
backup_case
SQLITE_QUICK_CHECK_FAIL=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
[ -d "$BK/0.9.8.partial" ] || fail "the failed check left no .partial folder"
rm -f "$CALLS"*
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
[ -f "$BK/0.9.8/made-by-finish.json" ] || fail "no backup on the run after a failed check"
[ ! -e "$BK/0.9.8.partial" ] || fail "the .partial folder is left"
installed || fail "didn't install: $(cat "$CALLS")"
end_backup_case

case_begin "space: too little free space stops before anything is copied or installed, with both numbers"
backup_case
DF_AVAIL_KB=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "not enough free space for the backup in $BK: need "
assert_stderr_contains ", have 1 KB; nothing is copied or installed"
[ ! -e "$BK/0.9.8" ] || fail "a backup folder was made"
[ ! -e "$BK/0.9.8.partial" ] || fail "a .partial folder was made"
if installed; then fail "installed: $(cat "$CALLS")"; fi
need=$(sed -n 's/.*need \([0-9]*\) KB.*/\1/p' <<<"$STDERR")
# With a trial pending, the need has the trial's copy of the database too.
backup_case
NEW_SCHEMAS=$'conductor\t_conductor_meta\t6' DF_AVAIL_KB=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
need_trial=$(sed -n 's/.*need \([0-9]*\) KB.*/\1/p' <<<"$STDERR")
[ -n "$need" ] && [ -n "$need_trial" ] && [ "$need_trial" -gt "$need" ] \
  || fail "the need with a trial ($need_trial KB) isn't more than without ($need KB)"
[ ! -e "$CALLS.trial" ] || fail "a trial ran: $(cat "$CALLS.trial")"
end_backup_case

case_begin "trial: a newer schema opens a scratch copy before the install, with CONDUCTOR_DB_PATH unset"
backup_case
NEW_SCHEMAS=$'conductor\t_conductor_meta\t6' CONDUCTOR_DB_PATH="$FHOME/.conductor/conductor.db" \
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "the new build changes the database (conductor schema 5 -> 6)"
assert_stdout_contains "the new build opened a copy of the database: conductor schema 5 -> 6"
line=$(cat "$CALLS.trial")
case "$line" in
  "home=$BK/.trial-0.9.8."*" db_path=unset before-install") ;;
  *) fail "the trial didn't run on a scratch home under the backups with CONDUCTOR_DB_PATH unset, before the install: $line" ;;
esac
installed || fail "didn't install: $(cat "$CALLS")"
assert_eq "5" "$(db_value "$BK/0.9.8/conductor.db" "SELECT value FROM _conductor_meta")" "the backup's schema"
no_trial_dirs "$BK"
end_backup_case

case_begin "trial: a failure stops before the install, with the real database and the backup unchanged and the scratch folder gone"
backup_case
real_before=$(cksum < "$FHOME/.conductor/conductor.db")
NEW_SCHEMAS=$'conductor\t_conductor_meta\t6' TRIAL_FAIL=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "could not open a copy of the database: Error: schema error: migration 6 failed"
assert_stderr_contains "nothing is installed, and the new build didn't open the real database; the backup: $BK/0.9.8"
assert_stderr_contains "resume it with: conductor queue resume"
if installed; then fail "installed after a failed trial: $(cat "$CALLS")"; fi
assert_eq "$real_before" "$(cksum < "$FHOME/.conductor/conductor.db")" "the real database"
assert_eq "5" "$(db_value "$BK/0.9.8/conductor.db" "SELECT value FROM _conductor_meta")" "the backup's schema"
assert_eq "real-data" "$(db_value "$BK/0.9.8/conductor.db" "SELECT v FROM marker")" "the backup's data"
no_trial_dirs "$BK"
end_backup_case

case_begin "trial: a new build that can't list its schema versions stops before the install and shows its error"
backup_case
SCHEMAS_FAIL=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "pipeline schema-versions failed: error: unrecognized subcommand 'schema-versions'"
if installed; then fail "installed after schema-versions failed: $(cat "$CALLS")"; fi
end_backup_case

case_begin "trial: the same schema makes no trial, and a runkon table the database lacks makes one"
backup_case
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "the new build has the database's schema versions: no migration trial"
[ ! -e "$CALLS.trial" ] || fail "a trial ran: $(cat "$CALLS.trial")"
backup_case
NEW_SCHEMAS=$'conductor\t_conductor_meta\t5\nrunkon-queue\trunkon_queue_schema_versions\t3' \
  GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "the new build changes the database (runkon-queue schema none -> 3)"
[ -s "$CALLS.trial" ] || fail "no trial for a runkon table the database lacks"
end_backup_case

# seed_wal_runkon — the seeded database in WAL mode, with runkon-flow at schema 11 (#4813). Its
# -wal and -shm files stay (persist_wal), as a live install's do while conductor holds it open, so
# a read-only sqlite3 opens it; the backup made from it is in WAL mode and has neither.
seed_wal_runkon() {
  printf '%s\n' '.filectrl persist_wal 1' 'PRAGMA journal_mode = WAL;' \
    'CREATE TABLE runkon_flow_schema_versions (version INTEGER PRIMARY KEY);' \
    'INSERT INTO runkon_flow_schema_versions VALUES (11);' \
    | "$REAL_SQLITE3" "$FHOME/.conductor/conductor.db" > /dev/null || die "sqlite3 failed"
  [ -e "$FHOME/.conductor/conductor.db-shm" ] || die "the seeded WAL database has no -shm file"
}
wal_flow_13=$'conductor\t_conductor_meta\t5\nrunkon-flow\trunkon_flow_schema_versions\t13'

case_begin "trial: a WAL-mode copy with no -wal and -shm files still says what changed"
backup_case
seed_wal_runkon
NEW_SCHEMAS=$wal_flow_13 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
installed || fail "didn't install: $(cat "$CALLS")"
assert_stdout_contains "the new build opened a copy of the database: runkon-flow schema 11 -> 13"
assert_eq "2 2" "$(od -An -tu1 -j18 -N2 "$BK/0.9.8/conductor.db" | xargs)" "the backup's journal mode bytes (WAL)"
[ ! -e "$BK/0.9.8/conductor.db-wal" ] && [ ! -e "$BK/0.9.8/conductor.db-shm" ] \
  || fail "the backup, and so the trial's copy of it, has a -wal or -shm file: $(ls -a "$BK/0.9.8")"
[ -s "$CALLS.backup-sum" ] || fail "the backup's cksum before the trial wasn't recorded"
assert_eq "$(cat "$CALLS.backup-sum")" "$(cksum < "$BK/0.9.8/conductor.db")" "the backup's bytes after the trial"
no_trial_dirs "$BK"
end_backup_case

case_begin "trial: versions that can't be read show sqlite's reason, and the install goes on"
backup_case
seed_wal_runkon
NEW_SCHEMAS=$wal_flow_13 SQLITE_READONLY_FAIL=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
installed || fail "didn't install: $(cat "$CALLS")"
assert_stdout_contains "could not read the schema versions of the copy (Error: unable to open database \""
assert_stdout_contains "\": unable to open database file), so what changed is unknown"
assert_stdout_not_contains "unable -> open"
no_trial_dirs "$BK"
end_backup_case

case_begin "pre-build: a failed build stops before the pause, nothing installed"
backup_case
PREBUILD_RC=1 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "could not build conductor 0.9.9"
assert_stderr_contains "nothing is paused or installed"
assert_eq "install-cli --root" "$(cat "$CALLS")" "calls"
[ ! -e "$BK" ] || fail "a backup was made"
end_backup_case

# --- Runs outside the queue, with a migration (#4702) ---------------------------------------------
# active_seq LIST... — `workflow active --json` answers these in turn, then the last one again.
active_seq() {
  local i=0 j
  ACTIVE_SEQ_DIR=$(scratch_dir)
  export ACTIVE_SEQ_DIR
  for j in "$@"; do
    i=$((i + 1))
    printf '%s\n' "$j" > "$ACTIVE_SEQ_DIR/$i.json"
  done
}
end_runs_case() { unset ACTIVE_SEQ_DIR ACTIVE_JSON ACTIVE_RC QUEUE_SEQ_DIR QUEUE_JSON; end_backup_case; }
# run_json ID WORKFLOW STEP STATUS GATE_TYPE [WAIT] — a top-level live run at its one active step.
run_json() {
  printf '{"id":"%s","workflow_name":"%s","parent_workflow_run_id":null,"wait":%s,"active_steps":[{"step_name":"%s","status":"%s","position":3,"gate_type":%s}]}' \
    "$1" "$2" "${6:-null}" "$3" "$4" "$5"
}
# runs RUN... — the `workflow active --json` output with these runs.
runs() { local IFS=,; printf '{"runs":[%s],"pending_usage_resumes":[]}' "$*"; }
# line_of TEXT — the number of the first line of STDOUT with TEXT (0: none).
line_of() { local n; n=$(grep -n -F -m1 -- "$1" <<<"$STDOUT" | cut -d: -f1); echo "${n:-0}"; }
active_probes() { grep -c -x "conductor workflow active --json" "$CALLS.probe" 2>/dev/null || true; }
NEWER=$'conductor\t_conductor_meta\t6'
OUT1_STEP=$(run_json OUT1 iterate-pr run-tests running null)
OUT1_GATE=$(run_json OUT1 iterate-pr review-stop waiting '"human_review"')
WAITING="waiting for runs outside the queue, because this release migrates the database: "
TIMEOUT0="error: runs outside the queue are still going after 0s: OUT1 (iterate-pr, at gate review-stop); nothing is installed (wait longer with FINISH_RUNS_WAIT_SECS)"
GATED_QUEUE='{"in_flight":false,"runner":{"pause":null,"running":false},"items":[
  {"repo":"app","ticket":"7","state":"gated","workflow_run_id":"G7","merge_run_id":null,"check":null}]}'

case_begin "runs outside the queue: with a newer schema, waits until the run outside the queue has ended, then installs; a gated item's run stays a warning"
backup_case
export QUEUE_JSON="$GATED_QUEUE"
G7=$(run_json G7 ticket-to-pr human-review waiting '"human_review"')
active_seq "$(runs "$OUT1_STEP" "$G7")" "$(runs "$OUT1_STEP" "$G7")" "$(runs "$G7")"
NEW_SCHEMAS="$NEWER" FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "${WAITING}OUT1 (iterate-pr, at step run-tests)"
assert_stdout_contains "no run outside the queue is going"
assert_stdout_contains "warning: run G7 (ticket-to-pr) of a gated queue item waits at a gate"
assert_stdout_not_contains "G7 (ticket-to-pr, at"
assert_eq 3 "$(active_probes)" "workflow active readings"
installed || fail "didn't install: $(cat "$CALLS")"
(( $(line_of "no run outside the queue is going") > $(line_of "$WAITING") )) \
  && (( $(line_of "backup of conductor 0.9.8") > $(line_of "no run outside the queue is going") )) \
  || fail "the wait didn't end before the backup and the install: $STDOUT"
end_runs_case

case_begin "runs outside the queue: when the limit runs out it stops before the install, names the run and its gate, and resumes the queue it paused"
backup_case
export ACTIVE_JSON="$(runs "$OUT1_GATE")"
NEW_SCHEMAS="$NEWER" FINISH_RUNS_WAIT_SECS=0 FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "$TIMEOUT0"
assert_stdout_contains "resumed the queue (nothing was installed)"
assert_eq "install-cli --root
conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
[ ! -e "$BK/0.9.8" ] || fail "a backup was made before a stop"
case "$STDERR" in *"left paused"*) fail "the queue it resumed is reported as left paused: $STDERR" ;; esac
end_runs_case

case_begin "runs outside the queue: when the limit runs out, a queue paused before stays paused"
backup_case
export QUEUE_JSON='{"in_flight":false,"runner":{"pause":{"reason":"a person"},"running":false},"items":[]}'
export ACTIVE_JSON="$(runs "$OUT1_GATE")"
NEW_SCHEMAS="$NEWER" FINISH_RUNS_WAIT_SECS=0 FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "$TIMEOUT0"
assert_stderr_contains "the queue was paused before finish.sh and stays paused"
assert_eq "install-cli --root" "$(cat "$CALLS")" "calls"
end_runs_case

case_begin "runs outside the queue: a run that starts during the wait is waited for"
backup_case
active_seq "$(runs "$(run_json OUT2 iterate-pr run-tests running null)")" \
  "$(runs "$(run_json OUT3 review-pr review-security running null)")" "$(runs)"
NEW_SCHEMAS="$NEWER" FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "${WAITING}OUT2 (iterate-pr, at step run-tests)"
assert_stdout_contains "${WAITING}OUT3 (review-pr, at step review-security)"
assert_eq 3 "$(active_probes)" "workflow active readings"
(( $(line_of "backup of conductor 0.9.8") > $(line_of "${WAITING}OUT3") )) \
  || fail "installed before the run that started during the wait ended: $STDOUT"
installed || fail "didn't install: $(cat "$CALLS")"
end_runs_case

case_begin "runs outside the queue: a paused run isn't waited for"
backup_case
export ACTIVE_JSON="$(runs "$(run_json OUT4 iterate-pr fix-verify waiting null \
  '{"resource":{"kind":"paused","by":"me","reason":null,"since":"2026-12-01T00:00:00Z","step":"fix-verify"}}')")"
NEW_SCHEMAS="$NEWER" FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_not_contains "OUT4 ("
assert_stdout_not_contains "run OUT4"
assert_stdout_contains "no run outside the queue is going"
installed || fail "didn't install: $(cat "$CALLS")"
end_runs_case

case_begin "runs outside the queue: runs that can't be listed stop the install, and the queue is resumed"
backup_case
NEW_SCHEMAS="$NEWER" ACTIVE_RC=1 FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stderr_contains "could not list the live runs (conductor workflow active --json), so it can't tell that no run outside the queue is going; nothing is installed"
if installed; then fail "installed without the live runs: $(cat "$CALLS")"; fi
assert_eq "install-cli --root
conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
end_runs_case

case_begin "runs outside the queue: an empty or unreadable reply of workflow active stops the install, and the queue is resumed"
for reply in "" "not json" "[]"; do
  backup_case
  active_seq "$reply"
  NEW_SCHEMAS="$NEWER" FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
  assert_exit 1
  assert_stderr_contains "so it can't tell that no run outside the queue is going; nothing is installed"
  if installed; then fail "installed on the reply '$reply': $(cat "$CALLS")"; fi
  assert_eq "install-cli --root
conductor queue pause --let-merges-finish --reason installing 0.9.9
conductor queue resume" "$(cat "$CALLS")" "calls"
  end_runs_case
done

case_begin "runs outside the queue: the same schema gives a warning and installs"
backup_case
export ACTIVE_JSON="$(runs "$OUT1_STEP")"
FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "warning: run OUT1 (iterate-pr) started outside the queue is still running"
assert_stdout_not_contains "waiting for runs outside the queue"
assert_eq 1 "$(active_probes)" "workflow active readings"
installed || fail "didn't install: $(cat "$CALLS")"
end_runs_case

case_begin "runs outside the queue: a prepare-merge run of a queue item is never called a run outside the queue"
PREP_BUSY='{"in_flight":true,"runner":{"pause":null,"running":false},"items":[{"repo":"app","ticket":"9","state":"preparing","workflow_run_id":"R9","merge_run_id":null,"prepare_run_id":"P9","check":null}]}'
PREP_IDLE='{"in_flight":false,"runner":{"pause":{"reason":"installing 0.9.9"},"running":false},"items":[{"repo":"app","ticket":"9","state":"preparing","workflow_run_id":"R9","merge_run_id":null,"prepare_run_id":"P9","check":null}]}'
P9=$(run_json P9 prepare-merge merge-base running null)
for schemas in "" "$NEWER"; do
  backup_case
  queue_seq "$PREP_BUSY" "$PREP_IDLE"
  export ACTIVE_JSON="$(runs "$P9")"
  NEW_SCHEMAS="$schemas" FINISH_QUEUE_POLL_SECS=0 GH_ASSETS="$ASSETS" run_release_finish 0.9.9
  assert_exit 0
  assert_stdout_contains "waiting for the queue to drain: app#9 (preparing)"
  assert_stdout_not_contains "P9 (prepare-merge"
  assert_stdout_not_contains "run P9"
  assert_stdout_not_contains "waiting for runs outside the queue"
  installed || fail "didn't install (NEW_SCHEMAS='$schemas'): $(cat "$CALLS")"
  end_runs_case
done
assert_stdout_contains "no run outside the queue is going"

case_begin "runs outside the queue: --dry-run names the runs it would wait for, and waits for none"
backup_case
export ACTIVE_JSON="$(runs "$OUT1_STEP")"
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] would wait up to 1800s for runs outside the queue, because this release may migrate the database (a prediction; the new build decides): OUT1 (iterate-pr, at step run-tests)"
assert_stdout_not_contains "$WAITING"
assert_eq 1 "$(active_probes)" "workflow active readings"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
end_runs_case

# --- install-cli.sh and the old server binary (#4326) -------------------------------------------
# cargo stub: `install --list` prints $CARGO_LIST; every other call logs to $CALLS.
IHOME=$(scratch_dir)
mkdir -p "$IHOME/bin"
cat > "$IHOME/bin/cargo" <<'STUBEOF'
#!/bin/sh
if [ "$*" = "install --list" ]; then
  printf '%s\n' "$CARGO_LIST"
  exit 0
fi
echo "cargo $*" >> "$CALLS"
STUBEOF
printf '#!/bin/sh\necho "conductor 0.9.9 (abc1234 x)"\n' > "$IHOME/bin/conductor"
chmod +x "$IHOME/bin/cargo" "$IHOME/bin/conductor"

run_install() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  CALLS=$(scratch_dir)/calls
  export CALLS
  STDOUT=$(PATH="$IHOME/bin:$PATH" CARGO_HOME="$IHOME" CARGO_TARGET_DIR="$IHOME/target" \
    sh "$REPO_ROOT/install-cli.sh" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

NEW_CLI='conductor-cli v0.9.9 (/repo/conductor-cli):
    conductor'

case_begin "install-cli.sh uninstalls an installed conductor-web after the install"
CARGO_LIST="$NEW_CLI
conductor-web v0.42.0 (/repo/conductor-web):
    conductor-web" run_install
assert_exit 0
assert_eq "cargo install --path conductor-cli --locked --force
cargo uninstall conductor-web" "$(cat "$CALLS")" "cargo calls"

case_begin "install-cli.sh without conductor-web installed uninstalls nothing"
CARGO_LIST="$NEW_CLI" run_install
assert_exit 0
assert_eq "cargo install --path conductor-cli --locked --force" "$(cat "$CALLS")" "cargo calls"

case_begin "install-cli.sh uninstalls an installed conductor-tui after the install"
CARGO_LIST="$NEW_CLI
conductor-tui v0.55.0 (/repo/conductor-tui):
    conductor-tui" run_install
assert_exit 0
assert_eq "cargo install --path conductor-cli --locked --force
cargo uninstall conductor-tui" "$(cat "$CALLS")" "cargo calls"
assert_stdout_contains "==> Uninstalling conductor-tui: the TUI was removed in 0.56.0"

case_begin "install-cli.sh removes a conductor-tui in cargo's bin folder that cargo doesn't list"
printf '#!/bin/sh\necho "conductor-tui 0.9.8"\n' > "$IHOME/bin/conductor-tui"
CARGO_LIST="$NEW_CLI" run_install
assert_exit 0
[ ! -e "$IHOME/bin/conductor-tui" ] || fail "the TUI is still there"
assert_eq "cargo install --path conductor-cli --locked --force" "$(cat "$CALLS")" "cargo calls"
assert_stdout_contains "==> Removing $IHOME/bin/conductor-tui: the TUI was removed in 0.56.0"
rm -f "$IHOME/bin/conductor-tui"

case_begin "install-cli.sh --web is refused before anything is installed"
CARGO_LIST="$NEW_CLI" run_install --web
assert_exit 2
assert_stderr_contains "the CLI install covers the server"
if [ -e "$CALLS" ]; then fail "cargo ran: $(cat "$CALLS")"; fi

case_begin "install-cli.sh --root DIR only builds into DIR: no uninstall, no reconnect"
r=$(scratch_dir)/root
mkdir -p "$r/bin"
printf '#!/bin/sh\necho "conductor 0.9.9 (abc1234 x)"\n' > "$r/bin/conductor"
chmod +x "$r/bin/conductor"
printf '#!/bin/sh\necho "conductor-tui 0.9.8"\n' > "$IHOME/bin/conductor-tui"
CARGO_LIST="$NEW_CLI
conductor-web v0.42.0 (/repo/conductor-web):
    conductor-web
conductor-tui v0.55.0 (/repo/conductor-tui):
    conductor-tui" run_install --root "$r"
[ -e "$IHOME/bin/conductor-tui" ] || fail "--root removed the TUI"
rm -f "$IHOME/bin/conductor-tui"
assert_exit 0
assert_eq "cargo install --path conductor-cli --locked --force --root $r" "$(cat "$CALLS")" "cargo calls"
assert_stdout_contains "==> Built: conductor 0.9.9 (abc1234 x)"
assert_stdout_not_contains "Reconnect"

finish

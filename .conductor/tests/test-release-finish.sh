#!/usr/bin/env bash
# scripts/release/finish.sh's pull-and-re-exec (#3381), against a scratch origin and clone.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

command -v jq >/dev/null 2>&1 || die "jq is required"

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
  errf=$(mktemp "${TMPDIR:-/tmp}/pipeline-test-err.XXXXXX")
  STDOUT=$(PATH="$STUB:$PATH" bash "$clone/scripts/release/finish.sh" "$@" 2>"$errf")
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
# A fuller stub set: gh knows the release, its assets (GH_ASSETS) and a closed milestone;
# claude reports the plugin at 0.9.9; conductor logs its arguments to $CALLS (and exits
# CONDUCTOR_RC), except the read-only `dev processes --json` (prints $PROCESSES_FILE when it
# exists, else $PROCESSES_JSON, default []) and `workflow active` (prints $ACTIVE_RUNS),
# which log to $CALLS.probe. tmux always fails, so no case can reach a real tmux server.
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
  api*) echo '[{"title":"0.9.9","state":"closed","number":1,"open_issues":0}]'; exit 0 ;;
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
  "workflow active")
    echo "conductor $*" >> "$CALLS.probe"
    echo "${ACTIVE_RUNS:-No active workflow runs.}"
    exit 0 ;;
esac
echo "conductor $*" >> "$CALLS"
exit "${CONDUCTOR_RC:-0}"
STUBEOF
cat > "$RSTUB/tmux" <<'STUBEOF'
#!/bin/sh
exit 1
STUBEOF
chmod +x "$RSTUB/gh" "$RSTUB/claude" "$RSTUB/conductor" "$RSTUB/tmux"
ASSETS="conductor-pipeline-base-0.9.9.tar.gz conductor-pipeline-base-0.9.9.tar.gz.sha256"

# new_release_clone — new_clone plus install-cli.sh and install-web.sh stubs (the web one
# exits INSTALL_WEB_RC) and a pushed `release: 0.9.9`
# commit tagged v0.9.9, so step 1 sees an already released version.
new_release_clone() {
  new_clone
  printf '#!/bin/sh\necho install-cli >> "$CALLS"\n' > install-cli.sh
  printf '#!/bin/sh\necho install-web >> "$CALLS"\nexit "${INSTALL_WEB_RC:-0}"\n' > install-web.sh
  chmod +x install-cli.sh install-web.sh
  git add -A
  git commit -q -m "install stub"
  commit_file "$clone" release.txt x "release: 0.9.9"
  git tag -a v0.9.9 -m v0.9.9
  git push -q origin main v0.9.9 >/dev/null 2>&1 || die "git push failed"
}

run_release_finish() {
  local errf
  errf=$(mktemp "${TMPDIR:-/tmp}/pipeline-test-err.XXXXXX")
  STDOUT=$(PATH="$RSTUB:$PATH" bash "$clone/scripts/release/finish.sh" "$@" 2>"$errf")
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
assert_eq "install-cli
install-web
conductor pipeline fetch 0.9.9" "$(cat "$CALLS")" "calls"
assert_eq "conductor dev processes --json" "$(cat "$CALLS.probe")" "probe calls"
assert_stdout_contains "no running conductor-web predates the install"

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
assert_eq "install-cli
install-web" "$(cat "$CALLS")" "calls"

case_begin "--dry-run prints the fetch and takes no action"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "would run: conductor pipeline fetch 0.9.9"
assert_stdout_contains "would run: ./install-web.sh"
assert_stdout_contains "no conductor-web is running"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi

# --- conductor-web install and restart (#3668) ------------------------------------------
case_begin "a failed web install is left over; fetch and plugin still run, no process check"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
GH_ASSETS="$ASSETS" INSTALL_WEB_RC=1 run_release_finish 0.9.9
assert_exit 1
assert_stdout_contains "./install-web.sh failed"
assert_stdout_contains "install conductor-web: ./install-web.sh (needs bun)"
assert_stdout_contains "plugin conductor@conductor-ai: already at 0.9.9"
assert_eq "install-cli
install-web
conductor pipeline fetch 0.9.9" "$(cat "$CALLS")" "calls"
if [ -e "$CALLS.probe" ]; then fail "checked processes after a failed install: $(cat "$CALLS.probe")"; fi

# Stale-web fixtures: a real `sleep` stands in for the running server (started through sh so
# it isn't this shell's child and is reaped when it dies); $CARGO_HOME/bin/conductor-web is
# a stub that logs web-started and registers itself, non-stale, in $PROCESSES_FILE.
new_web_fixture() {
  local d
  d=$(scratch_dir)
  export CARGO_HOME="$d/cargo" PROCESSES_FILE="$d/processes.json" FINISH_WEB_LOG="$d/logs/web.log"
  export FINISH_WEB_WAIT=5
  mkdir -p "$CARGO_HOME/bin"
  cat > "$CARGO_HOME/bin/conductor-web" <<'STUBEOF'
#!/bin/sh
echo web-started >> "$CALLS"
printf '[{"kind":"web","pid":%s,"exe":"%s","git_sha":"new","started_at":"","cwd":null,"disk_git_sha":null,"stale":false,"reason":null}]\n' "$$" "$0" > "$PROCESSES_FILE"
STUBEOF
  chmod +x "$CARGO_HOME/bin/conductor-web"
  WEB_PID=$(bash -c 'exec -a "$1" sleep 300 >/dev/null 2>&1 </dev/null & echo $!' _ "$CARGO_HOME/bin/conductor-web")
}

# write_stale_web EXE — register $WEB_PID as a stale web server running EXE.
write_stale_web() {
  printf '[{"kind":"web","pid":%s,"exe":"%s","git_sha":"old","started_at":"","cwd":"%s","disk_git_sha":null,"stale":true,"reason":"binary rebuilt after process started"}]\n' \
    "$WEB_PID" "$1" "$CARGO_HOME" > "$PROCESSES_FILE"
}

end_web_fixture() {
  kill "$WEB_PID" 2>/dev/null
  unset CARGO_HOME PROCESSES_FILE FINISH_WEB_LOG FINISH_WEB_WAIT WEB_PID
}

alive() { kill -0 "$1" 2>/dev/null; }

case_begin "a stale web without a tmux pane is stopped and relaunched detached"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_stale_web "$CARGO_HOME/bin/conductor-web"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 0
assert_stdout_contains "conductor-web pid $WEB_PID"
assert_stdout_contains "predates the install: binary rebuilt after process started"
assert_stdout_contains "conductor-web restarted: pid"
assert_stdout_contains "detached, log $FINISH_WEB_LOG"
if alive "$WEB_PID"; then fail "the stale web pid $WEB_PID is still running"; fi
grep -qx web-started "$CALLS" || fail "the installed web was not relaunched: $(cat "$CALLS")"
grep -qx "conductor workflow active" "$CALLS.probe" || fail "active runs were not checked"
end_web_fixture

case_begin "--no-restart-web: the stale web keeps running, with a restart hint left over"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_stale_web "$CARGO_HOME/bin/conductor-web"
GH_ASSETS="$ASSETS" run_release_finish --no-restart-web 0.9.9
assert_exit 1
assert_stdout_contains "restart it: kill $WEB_PID, then run $CARGO_HOME/bin/conductor-web"
assert_stdout_contains "Left over from this run"
alive "$WEB_PID" || fail "the web pid $WEB_PID was stopped despite --no-restart-web"
if grep -qx web-started "$CALLS"; then fail "a web was launched despite --no-restart-web"; fi
end_web_fixture

case_begin "active workflow runs hold the restart"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_stale_web "$CARGO_HOME/bin/conductor-web"
GH_ASSETS="$ASSETS" ACTIVE_RUNS="01RUN  ticket-to-pr  running" run_release_finish 0.9.9
assert_exit 1
assert_stdout_contains "runs are active"
assert_stdout_contains "restart conductor-web pid $WEB_PID"
assert_stdout_contains "once the active workflow runs finish"
alive "$WEB_PID" || fail "the web pid $WEB_PID was stopped while runs were active"
end_web_fixture

case_begin "a stale web running another binary is reported, not restarted"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_stale_web "/somewhere/target/release/conductor-web"
GH_ASSETS="$ASSETS" run_release_finish 0.9.9
assert_exit 1
assert_stdout_contains "runs /somewhere/target/release/conductor-web, not the installed"
assert_stdout_contains "conductor-web pid $WEB_PID"
alive "$WEB_PID" || fail "the web pid $WEB_PID running another binary was stopped"
if [ -e "$CALLS.probe" ] && grep -q "workflow active" "$CALLS.probe"; then
  fail "checked active runs for a web it doesn't restart"
fi
end_web_fixture

case_begin "--dry-run lists the web it would restart and stops nothing"
new_release_clone
CALLS=$(scratch_dir)/calls
export CALLS
new_web_fixture
write_stale_web "$CARGO_HOME/bin/conductor-web"
GH_ASSETS="$ASSETS" run_release_finish --dry-run 0.9.9
assert_exit 0
assert_stdout_contains "would restart conductor-web pid $WEB_PID detached"
alive "$WEB_PID" || fail "the dry run stopped the web pid $WEB_PID"
if [ -e "$CALLS" ]; then fail "dry run ran something: $(cat "$CALLS")"; fi
end_web_fixture

finish

#!/usr/bin/env bash
# scripts/release/upgrade-remote.sh (#4027), through a fake ssh that runs each remote command
# locally in a scratch HOME, against stub conductor, curl, launchctl and tmux binaries in that
# HOME's ~/.cargo/bin and a scratch conductor-ai checkout tagged v0.9.8 and v0.9.9. The runner
# is stopped before the install, and started again after a failed one (#4091).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

command -v jq >/dev/null 2>&1 || die "jq is required"

UPGRADE="$REPO_ROOT/scripts/release/upgrade-remote.sh"

SMOKE_OK='{"base_dir":"x","base_version":"0.9.9","base_commit":"x","repos":[
  {"repo":"alpha","pin":"0.9.8","validate":{"passed":true,"detail":"ok"},"smokes":[{"workflow":"ticket-to-pr","status":"pass"}],"skipped_reason":null,"error":null,"warnings":[]},
  {"repo":"beta","pin":"0.9.8","validate":{"passed":true,"detail":"ok"},"smokes":[{"workflow":"ticket-to-pr","status":"pass"},{"workflow":"review-pr","status":"skip"}],"skipped_reason":null,"error":null,"warnings":[]},
  {"repo":"gamma","pin":null,"validate":null,"smokes":[],"skipped_reason":"no pin","error":null,"warnings":[]}]}'
SMOKE_FAIL='{"base_dir":"x","base_version":"0.9.9","base_commit":"x","repos":[
  {"repo":"alpha","pin":"0.9.8","validate":{"passed":true,"detail":"ok"},"smokes":[{"workflow":"ticket-to-pr","status":"pass"}],"skipped_reason":null,"error":null,"warnings":[]},
  {"repo":"beta","pin":"0.9.8","validate":{"passed":true,"detail":"ok"},"smokes":[{"workflow":"ticket-to-pr","status":"fail","error":"boom"}],"skipped_reason":null,"error":null,"warnings":[]},
  {"repo":"gamma","pin":null,"validate":null,"smokes":[],"skipped_reason":"no pin","error":null,"warnings":[]}]}'

# new_fixture — a fresh scratch "remote": $S holds the state files the stubs read and write
# (cli: "<version> <sha>" of the installed CLI; web-bin: the installed conductor-web's sha;
# web-running: the running one's; runner: exists while a runner is live; calls: every stub
# and install call in order; ssh.log: every ssh command; kill.log: any kill), $S/home is the
# remote's HOME, with the stubs in ~/.cargo/bin and the checkout in ~/conductor-ai, on v0.9.8.
# Sets S, CO, SSH, LOCAL_HOME, SHA98 and SHA99.
new_fixture() {
  S=$(scratch_dir)
  local bin="$S/home/.cargo/bin" origin="$S/origin.git"
  mkdir -p "$bin" "$S/ssh-bin" "$S/local-home"
  LOCAL_HOME="$S/local-home"
  CO="$S/home/conductor-ai"

  cat > "$S/ssh-bin/ssh" <<'EOF'
#!/usr/bin/env bash
host=$1
shift
printf '%s: %s\n' "$host" "$*" >> "$STUB_STATE/ssh.log"
export HOME="$STUB_STATE/home"
exec bash -c "$*"
EOF
  SSH="$S/ssh-bin/ssh"

  cat > "$bin/conductor" <<'EOF'
#!/usr/bin/env bash
s=$STUB_STATE
echo "conductor $*" >> "$s/calls"
case "$1 ${2:-}" in
  "--version ")
    read -r ver sha < "$s/cli"
    echo "conductor $ver ($sha 2026-12-01T00:00:00Z)" ;;
  "queue stop") [ "${STUB_RUNNER_STUCK:-0}" = 1 ] || rm -f "$s/runner" ;;
  "queue run")
    [ "${STUB_RUN_FAIL:-0}" != 1 ] || { echo "error: can't start the queue runner" >&2; exit 1; }
    touch "$s/runner" ;;
  "queue status")
    # STUB_STATUS_BROKEN_AFTER: unreadable once that call has been made.
    if [ -n "${STUB_STATUS_BROKEN_AFTER:-}" ] && grep -F "$STUB_STATUS_BROKEN_AFTER" "$s/calls" >/dev/null; then
      echo "error: database schema is newer" >&2
      exit 1
    fi
    if [ -f "$s/runner" ]; then r=true; else r=false; fi
    echo "{\"items\":[],\"runner\":{\"running\":$r}}" ;;
  "pipeline fetch") ;;
  "pipeline smoke")
    printf '%s\n' "$STUB_SMOKE_JSON"
    exit "${STUB_SMOKE_RC:-0}" ;;
  *) echo "stub conductor: unexpected $*" >&2; exit 1 ;;
esac
EOF
  cat > "$bin/curl" <<'EOF'
#!/usr/bin/env bash
[ -f "$STUB_STATE/web-running" ] || exit 7
[ "${STUB_HEALTH_NO_BUILD:-0}" != 1 ] || { echo '{"status":"ok"}'; exit 0; }
printf '{"status":"ok","version":"%s","built_at":"t"}\n' "$(cat "$STUB_STATE/web-running")"
EOF
  cat > "$bin/launchctl" <<'EOF'
#!/usr/bin/env bash
echo "launchctl $*" >> "$STUB_STATE/calls"
if [ "$1" = kickstart ] && [ "${STUB_WEB_STALE:-0}" != 1 ]; then
  cp "$STUB_STATE/web-bin" "$STUB_STATE/web-running"
fi
EOF
  cat > "$bin/tmux" <<'EOF'
#!/usr/bin/env bash
echo "tmux $*" >> "$STUB_STATE/calls"
case "$*" in
  *C-c) ;;
  *Enter) cp "$STUB_STATE/web-bin" "$STUB_STATE/web-running" ;;
esac
EOF
  local k
  for k in kill pkill killall; do
    printf '#!/usr/bin/env bash\necho "%s $*" >> "$STUB_STATE/kill.log"\n' "$k" > "$bin/$k"
  done
  chmod +x "$S/ssh-bin/ssh" "$bin"/*

  git init -q --bare "$origin" >/dev/null 2>&1 || die "git init --bare failed"
  git -C "$origin" symbolic-ref HEAD refs/heads/main
  git clone -q "$origin" "$CO" >/dev/null 2>&1 || die "git clone failed"
  git -C "$CO" symbolic-ref HEAD refs/heads/main
  git -C "$CO" config commit.gpgsign false
  git -C "$CO" config core.hooksPath /dev/null
  cat > "$CO/install-cli.sh" <<'EOF'
#!/usr/bin/env bash
echo "install-cli" >> "$STUB_STATE/calls"
[ "${STUB_INSTALL_CLI_FAIL:-0}" != 1 ] || exit 1
v=$(git describe --tags --exact-match 2>/dev/null)
echo "${v#v} $(git rev-parse --short HEAD)" > "$STUB_STATE/cli"
EOF
  cat > "$CO/install-web.sh" <<'EOF'
#!/usr/bin/env bash
echo "install-web" >> "$STUB_STATE/calls"
[ "${STUB_INSTALL_WEB_FAIL:-0}" != 1 ] || exit 1
git rev-parse --short HEAD > "$STUB_STATE/web-bin"
EOF
  chmod +x "$CO/install-cli.sh" "$CO/install-web.sh"
  git -C "$CO" add -A
  git -C "$CO" commit -q -m "release: 0.9.8"
  git -C "$CO" tag v0.9.8
  commit_file "$CO" README "0.9.9" "release: 0.9.9"
  git -C "$CO" tag v0.9.9
  git -C "$CO" push -q origin main --tags >/dev/null 2>&1 || die "git push failed"
  git -C "$CO" checkout -q v0.9.8
  SHA98=$(git -C "$CO" rev-parse --short 'v0.9.8^{commit}')
  SHA99=$(git -C "$CO" rev-parse --short 'v0.9.9^{commit}')

  # The remote runs 0.9.8, with a live runner.
  echo "0.9.8 $SHA98" > "$S/cli"
  echo "$SHA98" > "$S/web-bin"
  echo "$SHA98" > "$S/web-running"
  touch "$S/runner"
}

# write_conf HOST LINE... — the per-host file $LOCAL_HOME/remotes/HOST.toml.
write_conf() {
  local h=$1
  shift
  mkdir -p "$LOCAL_HOME/remotes"
  printf '%s\n' "# per-host settings" "$@" > "$LOCAL_HOME/remotes/$h.toml"
}

# run_upgrade ARGS... — run the script from RUN_DIR (default TEST_TMP, not a git checkout);
# set STDOUT, STDERR and EXIT.
run_upgrade() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(cd "${RUN_DIR:-$TEST_TMP}" && env CONDUCTOR_HOME="$LOCAL_HOME" STUB_STATE="$S" \
    UPGRADE_REMOTE_SSH="$SSH" UPGRADE_REMOTE_POLL_SECS="${POLL:-0}" UPGRADE_REMOTE_STOP_TIMEOUT=2 \
    STUB_SMOKE_JSON="${STUB_SMOKE_JSON:-$SMOKE_OK}" bash "$UPGRADE" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# call_line TEXT — the line number of TEXT's first appearance in $S/calls; empty when absent.
call_line() {
  [ -f "$S/calls" ] || return 0
  awk -v p="$1" 'index($0, p) { print NR; exit }' "$S/calls"
}

# assert_called TEXT
assert_called() {
  [ -n "$(call_line "$1")" ] || fail "no call [$1]; calls: $(cat "$S/calls" 2>/dev/null)"
}

# assert_not_called TEXT
assert_not_called() {
  [ -z "$(call_line "$1")" ] || fail "unexpected call [$1]; calls: $(cat "$S/calls" 2>/dev/null)"
}

# assert_order TEXT... — each TEXT was called, in this order.
assert_order() {
  local prev=0 n t
  for t in "$@"; do
    n=$(call_line "$t")
    if [ -z "$n" ]; then
      fail "no call [$t]; calls: $(cat "$S/calls" 2>/dev/null)"
      return
    fi
    if [ "$n" -le "$prev" ]; then
      fail "[$t] came before the call listed ahead of it; calls: $(cat "$S/calls")"
      return
    fi
    prev=$n
  done
}

# assert_says_how_to_start — a failure after the stop request says nothing was installed and
# how to start the runner once it has exited.
assert_says_how_to_start() {
  assert_stderr_contains "nothing was installed"
  assert_stderr_contains "it is stopped or may stop later"
  assert_stderr_contains "Once it has exited, start it on studio with: conductor queue run"
}

# assert_nothing_signalled — no kill stub ran and no ssh command named kill, pkill or killall.
assert_nothing_signalled() {
  [ ! -e "$S/kill.log" ] || fail "a process was signalled: $(cat "$S/kill.log")"
  if [ -f "$S/ssh.log" ] && grep -Ew 'kill|pkill|killall' "$S/ssh.log" >/dev/null; then
    fail "an ssh command names kill: $(grep -Ew 'kill|pkill|killall' "$S/ssh.log")"
  fi
}

head_is() { # TAG
  assert_eq "$(git -C "$CO" rev-parse "$1^{commit}")" "$(git -C "$CO" rev-parse HEAD)" "checkout HEAD"
}

case_begin "success: checks out, installs, restarts, verifies and smokes"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
run_upgrade studio 0.9.9
assert_exit 0
head_is v0.9.9
assert_order "conductor queue stop" install-cli install-web "launchctl kickstart -k gui/" \
  "conductor queue run" "conductor pipeline fetch 0.9.9" "conductor pipeline smoke --base-dir"
assert_called "/com.example.conductor-web"
assert_called "pipeline-base/0.9.9 --json"
assert_stdout_not_contains "no per-host file"
assert_stdout_contains "verify-version: conductor 0.9.9"
assert_stdout_contains "verify-health: conductor-web on $SHA99"
assert_stdout_contains "verify-runner: the queue runner is live"
assert_stdout_contains "smoke: 2 smoked, 0 failed, 1 skipped"
assert_stdout_contains "studio: upgraded to 0.9.9"
assert_eq "$SHA99" "$(cat "$S/web-running")" "running web build"
[ -f "$S/runner" ] || fail "no runner after the upgrade"
assert_nothing_signalled

case_begin "a v-prefixed version works the same"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
run_upgrade studio v0.9.9
assert_exit 0
head_is v0.9.9

case_begin "no version: the highest v* tag of the checkout it runs from"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
git clone -q "$S/origin.git" "$S/local" >/dev/null 2>&1 || die "git clone failed"
git -C "$S/local" tag -d v0.9.9 >/dev/null # fetched back from origin by the script
RUN_DIR="$S/local" run_upgrade studio
assert_exit 0
assert_stdout_contains "check out v0.9.9"
head_is v0.9.9

case_begin "dirty checkout: fails at checkout, installs and stops nothing"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
echo "# local edit" >> "$CO/install-cli.sh"
run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step checkout failed"
assert_stderr_contains "uncommitted changes to tracked files"
head_is v0.9.8
assert_not_called install-cli
assert_not_called "queue stop"
[ -f "$S/runner" ] || fail "the runner was stopped"

case_begin "runner won't stop: fails at stop-runner after the timeout, installs and signals nothing"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_RUNNER_STUCK=1 POLL=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step stop-runner failed"
assert_stderr_contains "still running after 2s"
assert_says_how_to_start
assert_called "conductor queue stop"
assert_not_called install-cli
assert_not_called install-web
assert_eq "0.9.8 $SHA98" "$(cat "$S/cli")" "installed CLI"
assert_eq "$SHA98" "$(cat "$S/web-bin")" "installed web build"
assert_not_called launchctl
assert_not_called "queue run"
assert_nothing_signalled

case_begin "install fails after the stop: the runner is started again, no restart or smoke"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_INSTALL_CLI_FAIL=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step install failed: ./install-cli.sh exited 1"
assert_stderr_contains "the queue runner was started again with the installed conductor (conductor queue run)"
assert_order "conductor queue stop" install-cli "conductor queue run"
assert_not_called install-web
assert_not_called launchctl
assert_not_called "pipeline smoke"
assert_eq "0.9.8 $SHA98" "$(cat "$S/cli")" "installed CLI"
[ -f "$S/runner" ] || fail "the runner was not started again"
assert_nothing_signalled

case_begin "install-web fails after install-cli: the runner starts on the new CLI"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_INSTALL_WEB_FAIL=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step install failed: ./install-web.sh exited 1"
assert_order "conductor queue stop" install-cli install-web "conductor queue run"
assert_not_called launchctl
[ -f "$S/runner" ] || fail "the runner was not started again"

case_begin "install fails and the restart fails: says the runner is stopped and how to start it"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_INSTALL_CLI_FAIL=1 STUB_RUN_FAIL=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step install failed: ./install-cli.sh exited 1"
assert_stderr_contains "the queue runner is stopped; starting it again failed: error: can't start the queue runner"
assert_stderr_contains "Start it on studio with: conductor queue run"
[ ! -e "$S/runner" ] || fail "a runner is running"
assert_nothing_signalled

case_begin "install fails with no runner running: starts none"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
rm "$S/runner"
STUB_INSTALL_CLI_FAIL=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stdout_contains "no queue runner is running"
assert_stderr_contains "error: studio: step install failed: ./install-cli.sh exited 1"
assert_not_called "queue stop"
assert_not_called "queue run"
case $STDERR in *"the queue runner"*) fail "stderr names a runner restart: $STDERR" ;; esac

case_begin "health reports the old build: fails at verify-health, names both builds, no smoke"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_WEB_STALE=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step verify-health failed"
assert_stderr_contains "$SHA98"
assert_stderr_contains "$SHA99"
assert_stdout_contains "verify-version: conductor 0.9.9"
assert_stdout_contains "verify-runner: the queue runner is live"
assert_not_called "pipeline smoke"

case_begin "failing smoke: fails at smoke naming the repo, after the upgrade and restart"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_SMOKE_JSON=$SMOKE_FAIL STUB_SMOKE_RC=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "error: studio: step smoke failed"
assert_stderr_contains "beta"
assert_stdout_contains "smoke: 1 smoked, 1 failed, 1 skipped"
assert_stdout_contains "beta: smoke failed (ticket-to-pr)"
assert_stdout_contains "verify-health: conductor-web on $SHA99"
assert_order "conductor queue stop" install-cli install-web "launchctl kickstart" "conductor queue run" \
  "conductor pipeline smoke"
head_is v0.9.9
assert_eq "$SHA99" "$(cat "$S/web-running")" "running web build"
[ -f "$S/runner" ] || fail "no runner after the upgrade"

case_begin "unreadable smoke output: fails at smoke"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_SMOKE_JSON='not json' STUB_SMOKE_RC=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "step smoke failed: can't read conductor pipeline smoke --json"

case_begin "smoke exits non-zero with no failed repo in its report: fails at smoke"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_SMOKE_RC=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stdout_contains "smoke: 2 smoked, 0 failed, 1 skipped"
assert_stderr_contains "step smoke failed: conductor pipeline smoke exited 1 with no failed repo"
assert_stdout_not_contains "studio: upgraded"

case_begin "status unreadable while waiting for the stop: names the cause"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_STATUS_BROKEN_AFTER="queue stop" run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "step stop-runner failed: can't read conductor queue status --json: error: database schema is newer"
assert_says_how_to_start
assert_not_called "queue run"
assert_not_called install-cli

case_begin "status unreadable at verify-runner: names the cause"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
STUB_STATUS_BROKEN_AFTER="queue run" POLL=5 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains "step verify-runner failed: can't read conductor queue status --json: error: database schema is newer"
assert_not_called "pipeline smoke"

case_begin "health answers without a build: shows the answer"
new_fixture
STUB_HEALTH_NO_BUILD=1 run_upgrade studio 0.9.9
assert_exit 1
assert_stderr_contains 'step verify-health failed: can'"'"'t read the build from http://127.0.0.1:3000/health: unusable output: {"status":"ok"}'

case_begin "--dry-run: prints the remote commands, runs no ssh, changes nothing"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
before=$(cat "$S/cli" "$S/web-bin" "$S/web-running"; ls "$S")
run_upgrade --dry-run studio 0.9.9
assert_exit 0
assert_stdout_contains "[dry-run] studio checkout:"
assert_stdout_contains "git checkout --quiet 'v0.9.9'"
assert_stdout_contains "./install-cli.sh"
assert_stdout_contains "conductor queue stop"
assert_stdout_contains "launchctl kickstart -k"
assert_stdout_contains "conductor pipeline smoke --base-dir"
assert_stdout_contains "dry run, nothing changed"
# stdout_line TEXT — the line number of TEXT's first appearance in $STDOUT.
stdout_line() { awk -v p="$1" 'index($0, p) { print NR; exit }' <<<"$STDOUT"; }
l_co=$(stdout_line "studio checkout:")
l_stop=$(stdout_line "studio stop-runner: conductor queue stop")
l_inst=$(stdout_line "studio install:")
if [ -z "$l_co" ] || [ -z "$l_stop" ] || [ -z "$l_inst" ] \
  || [ "$l_co" -ge "$l_stop" ] || [ "$l_stop" -ge "$l_inst" ]; then
  fail "dry run not in the order checkout, stop-runner, install: $STDOUT"
fi
[ ! -e "$S/ssh.log" ] || fail "ssh ran: $(cat "$S/ssh.log")"
[ ! -e "$S/calls" ] || fail "a stub ran: $(cat "$S/calls")"
head_is v0.9.8
assert_eq "$before" "$(cat "$S/cli" "$S/web-bin" "$S/web-running"; ls "$S")" "state"

case_begin "no web restart configured: prints the manual step, verify-health fails on the old server"
new_fixture
run_upgrade studio 0.9.9
assert_exit 1
assert_stdout_contains "no per-host file"
assert_stdout_contains "manual step: restart conductor-web on studio (e.g. conductor-web)"
assert_stderr_contains "error: studio: step verify-health failed"
assert_not_called launchctl
assert_not_called tmux
assert_called "conductor queue run"

case_begin "tmux pane: Ctrl-C, then the web command"
new_fixture
write_conf studio 'web_tmux_pane = "main:1.0"' 'web_command = "CONDUCTOR_PORT=3000 conductor-web"'
run_upgrade studio 0.9.9
assert_exit 0
assert_order "tmux send-keys -t main:1.0 C-c" "tmux send-keys -t main:1.0 CONDUCTOR_PORT=3000 conductor-web Enter"
assert_stdout_contains "verify-health: conductor-web on $SHA99"
assert_nothing_signalled

case_begin "--all: every host runs, one line each, exits 1 when one failed"
new_fixture
write_conf studio 'web_launchd_label = "com.example.conductor-web"'
git clone -q "$S/origin.git" "$S/other" >/dev/null 2>&1 || die "git clone failed"
echo "# local edit" >> "$S/other/install-cli.sh"
write_conf laptop 'host = "laptop.tailnet"' "checkout = \"$S/other\"" \
  'web_launchd_label = "com.example.conductor-web"'
run_upgrade --all 0.9.9
assert_exit 1
assert_stdout_contains "  laptop: failed at checkout"
assert_stdout_contains "  studio: ok"
assert_stderr_contains "error: laptop: step checkout failed"
grep '^laptop.tailnet: ' "$S/ssh.log" >/dev/null || fail "no ssh to laptop.tailnet: $(cat "$S/ssh.log")"
grep '^studio: ' "$S/ssh.log" >/dev/null || fail "no ssh to studio: $(cat "$S/ssh.log")"
head_is v0.9.9

case_begin "never signals: no kill in the script, and only queue stop, run and status"
code=$(grep -v '^[[:space:]]*#' "$UPGRADE")
hits=$(grep -Ew 'kill|pkill|killall' <<<"$code" || true)
[ -z "$hits" ] || fail "the script names kill: $hits"
subs=$(grep -oE 'conductor queue [a-z-]+' <<<"$code" | awk '{ print $3 }' | sort -u | tr '\n' ' ')
for sub in $subs; do
  case $sub in
    stop | run | status) ;;
    *) fail "the script runs conductor queue $sub" ;;
  esac
done
case " $subs" in *" stop "*) ;; *) fail "the script never runs conductor queue stop" ;; esac

finish

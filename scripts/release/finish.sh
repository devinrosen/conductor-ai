#!/usr/bin/env bash
# Steps after the `release/X.Y.Z` -> `main` release PR merges.
#
# Usage:
#   scripts/release/finish.sh [--dry-run] [--in-flight] [--no-backup] <version>
#     e.g. scripts/release/finish.sh 0.21.1
#
# Run it from the main checkout, on `main`, with no uncommitted changes to tracked files.
# Preflight (before any side effect): gh and jq are installed, gh is authenticated, the
# checkout is on main and clean. Then `git fetch --prune --tags origin` and
# `git pull --ff-only origin main`. When the pull changed this script, it re-runs the
# updated copy with the same arguments (FINISH_SH_REEXEC=1, internal, stops a second
# re-exec), so a release's own changes to finish.sh run for that release. The pull comes
# before step 1, so nothing has run yet and no step runs twice.
# Then `move-server.sh check`: a config.toml with settings in a [web] section, now [server],
# stops the script here, since the new conductor would refuse the file halfway through step 4.
#
#   1. Verify the release: find the `release: X.Y.Z` commit on origin/main, wait for the
#      Release workflow run on it, then check that tag vX.Y.Z on origin points at that
#      commit, or at a later commit on origin/main with no other `release:` commit between
#      (the Release workflow started by hand there, after a late change; #3885), and that the GitHub release vX.Y.Z exists with the pipeline base assets
#      (conductor-pipeline-base-X.Y.Z.tar.gz and its .sha256; missing ones are reported at
#      the end, not fatal).
#   2. Close the X.Y.Z milestone (left open, and reported, if it still has open issues).
#      Right after closing it, `conductor tickets sync <repo>`, which also asks the API server
#      to sync the milestones, so the apps stop showing it as ready to release at once. A
#      failed sync is a warning: the server catches up within 5 minutes.
#   3. For every later `release/*` branch with no `v` tag, fast-forward it to main when it
#      has no commits of its own (a plain, non-force push). Otherwise print that main needs
#      merging in; this script never merges or force-pushes.
#   4. Hold the milestone queue around the install, since the install replaces the
#      `conductor` every run's script steps call (and a migration release locks out the old
#      processes). Read `conductor queue status --json` (unreadable: stop, nothing paused);
#      `conductor queue pause --let-merges-finish --reason "installing X.Y.Z"` unless the queue
#      is paused already (that pause is kept as it is, and never ended here: the install pause
#      of a queued release, #4454, is one, and the new build's runner ends it); wait until
#      `in_flight` is false, polling every FINISH_QUEUE_POLL_SECS (default 10) for up to
#      FINISH_QUEUE_WAIT_SECS (default 1800), then stop with what is still in flight (an item
#      `preparing` its merge is named too). Then the live top-level runs of `conductor workflow
#      active --json` that the queue doesn't count (an item's own run, merge run, merge
#      preparation `prepare_run_id` and check are the queue's): when the new build's schema
#      (conductor's, runkon-queue's or runkon-pool's) is higher than the database's, or the
#      database lacks its table, the release migrates the database and locks the old conductor
#      out, so finish.sh waits for the runs outside the queue that aren't paused (a paused one's
#      engine has ended, and the new conductor resumes it), read again every
#      FINISH_QUEUE_POLL_SECS, so a run that starts during the wait is waited for too, for up to
#      FINISH_RUNS_WAIT_SECS (default 1800). With --no-backup there is no new build to compare
#      with, so it waits as for a migration, and says so. When the time runs out, or the runs
#      can't be listed, it stops before the runner stop and the install, naming each run with
#      its workflow and the step or gate it is at, and resumes the queue when it paused it (a
#      queue paused before stays paused). Without a newer schema, or with no database, a run
#      outside the queue is only a warning, and so is a run of a `gated` item in every case (it
#      waits for a person, and the queue looks after it). When a queue runner is up,
#      `conductor queue stop` and wait up to FINISH_RUNNER_STOP_SECS (default 120) for it to
#      exit. Then the backup (lib-finish-backup.sh, #4698): the installed `conductor` (and
#      `conductor-tui` when an old one is still in cargo's bin folder), config.toml and the database (sqlite3's online backup,
#      checked with `PRAGMA quick_check`) go to <root>/<installed version>, where <root> is
#      FINISH_BACKUP_DIR, else ~/.conductor/backups; folder 700, files 700 or 600. It is made in
#      <installed version>.partial (one left by an earlier try is replaced), marked with
#      made-by-finish.json last and renamed into place. A marked folder of that version is kept;
#      an unmarked one stops the run, as do a failed copy or check and too little free space (the
#      copy, plus the trial's copy, plus 10%). When a database exists, the new build was built
#      before the pause, into a scratch root (`./install-cli.sh --root DIR`; the install below
#      reuses that build and compiles nothing). When a schema it supports (conductor's,
#      runkon-queue's, runkon-pool's) differs from the database's, it opens a copy of the
#      backup's database in a scratch CONDUCTOR_HOME under <root> (CONDUCTOR_DB_PATH unset), and
#      `PRAGMA quick_check` runs on it; a failure stops before the install, and the scratch
#      folder is always removed. The installed version is read before the pause: one that can't
#      be read stops there. Then the running MCP servers are read (`conductor dev processes --json`, kind mcp),
#      each with the version its own file reports (`<exe> --version`): one from before 0.52.1
#      (mcp_swap_since), or whose version can't be read, won't switch to the new build by
#      itself, and step 5 names it (#4699). Then `./install-cli.sh`, which
#      installs the CLI with the MCP and API servers and uninstalls conductor-web, the separate
#      server of 0.42 and older, and conductor-tui. Then an installed `conductor-tui` that is
#      left is removed, with a line that names the backup holding its copy (remove_tui): the TUI
#      was removed in 0.56.0, and an old one can't open the new database. Right after it, `conductor queue status --json` opens the
#      database with the new build, which migrates it. When that fails with a migration or
#      schema error, it stops: the migration rolled back, so the database is unchanged, and it
#      prints how to go back to the version installed before (`git checkout v<prev> &&
#      ./install-cli.sh && git checkout main`) and names the backup folder, with the queue and
#      runner lines of any exit after the pause. Another failure of it is only a warning. After
#      a clean install and database check, only the newest FINISH_BACKUP_KEEP (default 2, at
#      least 1) backup folders with the mark are kept, by the mark's time; a folder without it
#      is never removed or counted. Then the launchd agent
#      com.devinrosen.conductor-server, when `conductor server status --json` says it is
#      installed: `conductor server restart`, or `conductor server install` with the host, port
#      and --allow-plain-http it had when it still runs conductor-web. Its server must then run
#      the new build; a failure is left over with the command to run, and doesn't keep the queue
#      paused (`conductor server status` and `restart` need launchd, so they stay macOS only).
#      Then the server's keys (#4538): when `conductor server key list --json` succeeds with no
#      keys, and there is no server-token or web-token file in CONDUCTOR_HOME (else ~/.conductor),
#      it warns that the server takes no changes and answers only this machine, and step 5 says
#      to make a key for each device; a failure of the command, or other output, says nothing.
#      Then each running server outside that agent
#      that predates the install (`conductor dev processes --json`, kind server or web, stale)
#      is reported as a manual restart step with its PID, where it runs (launchd job, systemd
#      user or system unit, tmux pane or tty, when known) and why it's stale; nothing is
#      signalled and no launchd job is changed. For an old conductor-web the step says to start
#      `conductor server run` there, or gives the move-server.sh command that changes its
#      launchd job. A server (kind server) in a systemd user unit is the exception: its unit
#      comes from /proc/<pid>/cgroup (FINISH_PROC_ROOT, default /proc, is for the tests), and
#      when `systemctl --user show <unit> -p MainPID,KillMode` gives that pid as MainPID and
#      KillMode=process, it runs `systemctl --user restart <unit>` and waits up to
#      FINISH_UNIT_WAIT_SECS (default 30) for a new main process that `conductor dev processes
#      --json` lists as not stale. A failure is left over with the command, and doesn't keep the
#      queue paused, as for the launchd agent. With another KillMode a restart would also stop
#      the workflow runs the server started, so it stays a manual step with that reason and the
#      command. A system unit is only named. Then `conductor queue run` with the
#      new binary when a runner was up before (with the runner's launchd agent installed,
#      `conductor queue service install`, it starts the agent, which runs the installed
#      conductor: the new build, #4597), then
#      `conductor pipeline fetch X.Y.Z` (downloads the base into the
#      cache and checks its SHA-256, end to end; skipped when step 1 found the assets
#      missing), then `conductor queue resume`, only for a pause this script made and only
#      when nothing in the hold failed (the runner start or the fetch); a
#      failure leaves the queue paused, lists it as left over and prints the resume command,
#      as does any exit with an error after the pause. Then (when `claude` is on PATH)
#      `claude plugin marketplace update conductor-ai` and
#      `claude plugin update conductor@conductor-ai`, and check the plugin is at X.Y.Z.
#      Steps 1-3 run before the pause, so the wait for the Release workflow holds nothing.
#      With --in-flight the pause is `conductor queue pause --in-flight --reason "installing
#      X.Y.Z"` instead: the runs of the items under way pause at their next step, rather than
#      running to their end, and approved items wait. The wait is then only for the steps that
#      run to end, since a paused item doesn't count as in flight. After the install, `conductor
#      queue resume` resumes exactly the runs that pause paused, on the new conductor, and its
#      output, which lists them, is printed. A queue paused before finish.sh keeps its pause, and
#      --in-flight changes nothing then.
#   5. Print what is left by hand: restart Claude Code, which loads the updated plugin; for each
#      MCP server step 4 found that won't switch to the new build by itself, `/mcp reconnect
#      conductor` in its Claude Code session, with its PID and folder; and restart each stale
#      server step 4 reported (manual steps, not leftovers), plus anything steps 1-4 could not
#      do (a missing `claude`, a failed plugin update, or a launchd agent or systemd user unit
#      not on the new build after its restart included). When `conductor dev processes --json`
#      couldn't be read before the install, it prints the reconnect step for every session.
#
# --in-flight: see step 4.
#
# --no-backup: no backup, no pre-build and no migration trial (and no retention), and it says so.
#
# --dry-run runs the read-only checks (including the wait for the Release workflow) and
# prints each action it would take instead of taking it, the plugin commands included,
# what the backup would copy (and its sizes and the free space) and whether there would be a
# migration trial; it creates no backup folder and builds nothing.
# It reads the running MCP servers as step 4 does, and step 5 names the ones to reconnect.
# It reads the server's keys as step 4 does, and warns the same way when there are none.
# It lists the running servers it would report as needing a restart (when
# the installed conductor predates `dev processes --json`, it says so), and the systemd user
# unit restart it would run (it calls only `systemctl --user show`), and reads the queue
# status and live runs to print the pause, wait, runner restart and resume it would make. When
# the backup's prediction says the release migrates the database (or with --no-backup), it names
# the runs outside the queue it would wait for, from one reading; it waits for none.
# It doesn't pull; when the script differs on origin/main it says it would re-exec the
# updated copy, and carries on with the current one.
#
# Idempotent: a re-run skips the wait when the tag and release exist, skips a closed
# milestone and branches already at main. Exits 1 when something is left over.
set -euo pipefail

# Absolute path of this script, taken before the cd, for the post-pull re-exec.
self="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)/$(basename "${BASH_SOURCE[0]}")"

cd "$(git rev-parse --show-toplevel)"

usage() {
  echo "usage: $0 [--dry-run] [--in-flight] [--no-backup] <version>   (e.g. 0.21.1)" >&2
  echo "  --dry-run    print what it would do, and do nothing but the read-only checks" >&2
  echo "  --in-flight  pause the queue's runs in flight at their next step for the install," >&2
  echo "               instead of waiting for them to end; queue resume resumes them after it" >&2
  echo "  --no-backup  install without the backup of the installed conductor and its database," >&2
  echo "               and without trying the migration on a copy first" >&2
  exit 2
}

dry=0
in_flight=0
no_backup=0
v=
for arg in "$@"; do
  case $arg in
    --dry-run) dry=1 ;;
    --in-flight) in_flight=1 ;;
    --no-backup) no_backup=1 ;;
    -*) usage ;;
    *) [[ -z $v ]] || usage; v=$arg ;;
  esac
done
[[ -n $v ]] || usage
if [[ ! $v =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "invalid version '$v': expected X.Y.Z (e.g. 0.21.1)" >&2
  exit 2
fi
tag="v$v"
# The version `conductor --version` prints, for the backup's folder name.
installed_version_re='^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$'
plugin=conductor@conductor-ai
marketplace=conductor-ai

die() { echo "error: $*" >&2; exit 1; }
say() { echo "==> $*"; }

leftovers=
leftover() { leftovers="${leftovers}${*}"$'\n'; }
# Manual steps for step 5's list; unlike leftovers, they don't change the exit code.
manual=
manual_step() { manual="${manual}${*}"$'\n'; }

# Installed version of the conductor plugin. Prints it and returns 0; prints nothing and
# returns 0 when the plugin isn't installed; returns 1 (error on stderr) when
# `claude plugin list` or its JSON can't be read, so callers can tell that from "not installed".
plugin_version() {
  local out ver rc
  out=$(claude plugin list --json) || { rc=$?; echo "claude plugin list failed (exit $rc)" >&2; return 1; }
  ver=$(jq -r --arg id "$plugin" '.[] | select(.id == $id) | .version' <<<"$out") \
    || { echo "could not parse claude plugin list output" >&2; return 1; }
  printf '%s' "${ver%%$'\n'*}"
}

# --- Stale-server check (step 4) --------------------------------------------
# Field separator for the jq records below: not whitespace, so empty fields survive `read`.
fs=$'\x1f'

# Controlling tty of PID (e.g. ttys009, pts/3); empty when it has none.
server_tty() {
  local t
  t=$(ps -o tty= -p "$1" 2>/dev/null | tr -d ' ') || t=
  case $t in '' | '?' | '??' | '-') ;; *) printf '%s' "$t" ;; esac
}

# "<pane_id> <session>:<window>.<pane>" of the tmux pane on tty $1; empty when none.
tmux_pane_for_tty() {
  [[ -n $1 ]] || return 0
  command -v tmux >/dev/null || return 0
  tmux list-panes -a -F '#{pane_tty} #{pane_id} #{session_name}:#{window_index}.#{pane_index}' 2>/dev/null \
    | awk -v t="/dev/$1" '!f && $1 == t { sub(/^[^ ]+ /, ""); print; f = 1 }' || true
}

# Label of the launchd job whose process is PID $1; empty when it is none.
launchd_label_for() {
  command -v launchctl >/dev/null || return 0
  launchctl list 2>/dev/null | awk -v p="$1" '!f && $1 == p { print $3; f = 1 }' || true
}

# systemd_unit_for PID — sets unit to the systemd service PID runs in, from
# $proc_root/PID/cgroup (the cgroup v2 `0::` line, else the v1 `name=systemd` one), and
# unit_scope to `user` (a service under user@N.service) or `system` (one under system.slice).
# Both are empty for anything else: a scope (a login session, a tmux spawn), no file, no /proc.
systemd_unit_for() {
  local cg line path='' last
  unit= unit_scope=
  cg=$(cat "$proc_root/$1/cgroup" 2>/dev/null) || return 0
  while IFS= read -r line; do
    case $line in
      0::*) path=${line#0::}; break ;;
      *:name=systemd:*) path=${line#*:name=systemd:} ;;
    esac
  done <<<"$cg"
  last=${path##*/}
  [[ $last == *.service ]] || return 0
  if [[ $path =~ /user@[0-9]+\.service/ && ! $last =~ ^user@[0-9]+\.service$ ]]; then
    unit_scope=user
  elif [[ $path == /system.slice/* ]]; then
    unit_scope=system
  else
    return 0
  fi
  unit=$last
}

# user_unit_props UNIT — sets unit_main_pid and unit_kill_mode from
# `systemctl --user show UNIT -p MainPID,KillMode`, in whatever order it prints them. Returns 1
# when there is no systemctl or the command fails (no user bus, say).
user_unit_props() {
  local out line
  unit_main_pid= unit_kill_mode=
  command -v systemctl >/dev/null || return 1
  out=$(systemctl --user show "$1" -p MainPID,KillMode 2>/dev/null) || return 1
  while IFS= read -r line; do
    case $line in
      MainPID=*) unit_main_pid=${line#MainPID=} ;;
      KillMode=*) unit_kill_mode=${line#KillMode=} ;;
    esac
  done <<<"$out"
  return 0
}

# Sets step to the restart step for the server PID $2 of kind $1 (`server`, or `web`: a
# conductor-web of 0.42 or older), stale for the reason $3, with where it runs: a launchd job,
# "systemd user unit <unit>" or "systemd system unit <unit>", else "tmux pane
# <session:win.pane>", else "tty <tty>", else nothing. Also sets unit and unit_scope
# (systemd_unit_for). An old server has to become `conductor server run`; in a launchd job,
# move-server.sh changes that.
restart_step() {
  local kind=$1 pid=$2 reason=$3 tty pane label where='' name how=''
  label=$(launchd_label_for "$pid")
  systemd_unit_for "$pid"
  tty=$(server_tty "$pid")
  pane=$(tmux_pane_for_tty "$tty")
  if [[ -n $label ]]; then
    where="launchd job $label"
  elif [[ -n $unit ]]; then
    where="systemd $unit_scope unit $unit"
  elif [[ -n $pane ]]; then
    where="tmux pane ${pane#* }"
  elif [[ -n $tty ]]; then
    where="tty $tty"
  fi
  if [[ $kind == web ]]; then
    name=conductor-web
    if [[ -n $label ]]; then
      how="; make the job run \`conductor server run\` with: scripts/release/move-server.sh plist $label"
    else
      how="; stop it and start \`conductor server run\`${where:+ there}"
    fi
  else
    name="the conductor server"
    [[ -z $label ]] || how="; run: launchctl kickstart -k gui/$(id -u)/$label"
  fi
  step="restart $name pid $pid${where:+ ($where)}: ${reason:-predates the install}$how"
}

# plan_server KIND PID REASON — restart_step, then sets unit_action: `restart` for a server
# (kind `server`) that is the main process of a systemd user unit with KillMode=process, which
# restart_user_unit restarts; `blocked` for one with another KillMode, whose restart would also
# stop the workflow runs it started (the step then says so and gives the command); else empty,
# and the step stays as restart_step made it.
plan_server() {
  restart_step "$@"
  unit_action=
  [[ $1 == server && $unit_scope == user ]] || return 0
  user_unit_props "$unit" || return 0
  [[ $unit_main_pid == "$2" ]] || return 0
  if [[ $unit_kill_mode == process ]]; then
    unit_action=restart
  else
    unit_action=blocked
    step+="; its KillMode is ${unit_kill_mode:-unknown}, so a restart also stops workflow runs it started; once none is running: systemctl --user restart $unit"
  fi
}

# restart_user_unit UNIT OLD_PID — restart the systemd user unit UNIT, whose main process was
# OLD_PID, and wait up to unit_wait_secs for a new main process that `conductor dev processes
# --json` lists as not stale. A failure is left over with the command, and doesn't keep the
# queue paused, as for the launchd agent.
restart_user_unit() {
  local u=$1 old=$2 why rec deadline
  echo "the conductor server is the systemd user unit $u; running: systemctl --user restart $u"
  if ! systemctl --user restart "$u"; then
    why="systemctl --user restart $u failed"
  else
    deadline=$((SECONDS + unit_wait_secs))
    while :; do
      if ! user_unit_props "$u" || [[ ! $unit_main_pid =~ ^[0-9]+$ || $unit_main_pid == 0 || $unit_main_pid == "$old" ]]; then
        why="it has no new main process"
      else
        rec=$(conductor dev processes --json 2>/dev/null \
          | jq -c --argjson p "$unit_main_pid" 'first(.[] | select(.pid == $p)) // empty' 2>/dev/null) || rec=
        if [[ -z $rec ]]; then
          why="conductor dev processes doesn't list its new process"
        elif jq -e '.stale' >/dev/null 2>&1 <<<"$rec"; then
          why="it still runs an old build ($(jq -r '.reason // "no reason given"' <<<"$rec"))"
        else
          echo "the server unit runs build $(jq -r '.git_sha // "unknown"' <<<"$rec"), pid $unit_main_pid"
          return 0
        fi
      fi
      (( SECONDS < deadline )) || break
      sleep 1
    done
  fi
  echo "warning: the server unit isn't on the new build: $why"
  leftover "update the server unit ($why): systemctl --user restart $u; then check: conductor dev processes"
}

# --- The MCP servers (steps 4 and 5) ----------------------------------------
# An MCP server from this version on goes on as the newly installed build by itself (#4699); an
# older one needs `/mcp reconnect conductor` once. Follows the version of the milestone that ships
# #4699: when that milestone is renumbered, this changes with it.
mcp_swap_since=0.52.1

# read_mcp_servers — before the install: sets mcp_steps to the reconnect step of each running MCP
# server that won't switch to the new build by itself, one per line: one whose own file reports a
# version before $mcp_swap_since, or none that can be read. mcp_listed is 1 once `conductor dev
# processes --json` was read, so step 5 knows that an empty mcp_steps means none.
mcp_steps=
mcp_listed=0
read_mcp_servers() {
  local json records pid exe cwd ver why
  command -v conductor >/dev/null || return 0
  json=$(conductor dev processes --json 2>/dev/null) || return 0
  records=$(jq -r --arg fs "$fs" \
    '.[] | select(.kind == "mcp") | [(.pid | tostring), (.exe // ""), (.cwd // "")] | join($fs)' \
    <<<"$json" 2>/dev/null) || return 0
  mcp_listed=1
  while IFS=$fs read -r -u 3 pid exe cwd; do
    [[ -n $pid ]] || continue
    ver=
    if [[ -n $exe ]]; then
      ver=$("$exe" --version 2>/dev/null </dev/null | awk 'NR == 1 {print $2}') || ver=
    fi
    if release_version_valid "$ver"; then
      version_lt "$ver" "$mcp_swap_since" || continue
      why="its MCP server is from before $mcp_swap_since ($ver)"
    else
      why="the version of its MCP server can't be read"
    fi
    mcp_steps="${mcp_steps}run /mcp reconnect conductor in the Claude Code session of MCP server pid $pid (${cwd:-folder unknown}): $why"$'\n'
  done 3<<<"$records"
  if [[ -n $mcp_steps ]]; then
    printf '%s' "$mcp_steps" | sed 's/^/MCP server to reconnect after the install: /'
  else
    echo "every running MCP server switches to the new build by itself"
  fi
}

# server_records FILTER — the servers in `conductor dev processes --json` that the jq FILTER
# selects, one per line: kind, pid and reason separated by $fs. Returns 1 when the command or its
# JSON fails.
server_records() {
  local json
  json=$(conductor dev processes --json 2>/dev/null) || return 1
  jq -r --arg fs "$fs" \
    ".[] | select((.kind == \"server\" or .kind == \"web\") and ($1)) | [.kind, (.pid | tostring), (.reason // \"\")] | join(\$fs)" \
    <<<"$json" 2>/dev/null
}

# Step 4's check after the install: each stale server becomes a manual restart step, but for one
# that is the main process of a systemd user unit with KillMode=process, which is restarted
# (plan_server). Nothing is signalled.
report_stale_servers() {
  local records kind pid reason step
  if ! records=$(server_records .stale); then
    echo "warning: could not list conductor processes (conductor dev processes --json)"
    leftover "check for a stale server: conductor dev processes"
    return 0
  fi
  if [[ -z $records ]]; then
    echo "no running server predates the install"
    return 0
  fi
  while IFS=$fs read -r -u 3 kind pid reason; do
    [[ -n $pid ]] || continue
    plan_server "$kind" "$pid" "$reason"
    if [[ $unit_action == restart ]]; then
      restart_user_unit "$unit" "$pid"
      continue
    fi
    echo "needs a restart by hand: $step"
    manual_step "$step"
  done 3<<<"$records"
}

# Dry run of the above: every running server is one the install would make stale, but for the
# launchd agent's own (agent_pid, from dry_run_agent), which is restarted.
dry_run_stale_servers() {
  local records kind pid reason step
  local filter=true
  [[ -z $agent_pid ]] || filter=".pid != $agent_pid"
  if ! command -v conductor >/dev/null || ! records=$(server_records "$filter"); then
    echo "[dry-run] would check for a stale server after the install"
    return 0
  fi
  if [[ -z $records ]]; then
    echo "no ${agent_pid:+other }server is running"
    return 0
  fi
  while IFS=$fs read -r -u 3 kind pid reason; do
    [[ -n $pid ]] || continue
    plan_server "$kind" "$pid" "$reason"
    if [[ $unit_action == restart ]]; then
      echo "[dry-run] would run: systemctl --user restart $unit, and check the server's build"
    else
      echo "[dry-run] would report: $step"
    fi
  done 3<<<"$records"
}

# --- The server's launchd agent (step 4) ------------------------------------
# read_agent — sets agent to `conductor server status --json`. Returns 1 when it can't be read:
# no launchd (Linux), or a conductor from before the command.
read_agent() {
  agent=$(conductor server status --json 2>/dev/null) || return 1
  jq -e 'type == "object" and has("installed")' >/dev/null 2>&1 <<<"$agent"
}

# agent_is FILTER — whether the jq FILTER is true of the last status read.
agent_is() { jq -e "$1" >/dev/null 2>&1 <<<"$agent"; }

# Sets agent_cmd to the arguments of `conductor` that bring the installed agent to the new build:
# a restart, or, for one that still runs conductor-web, an install that keeps its address.
set_agent_cmd() {
  agent_cmd=(server restart)
  agent_is .runs_conductor_web || return 0
  agent_cmd=(server install)
  local host port
  host=$(jq -r '.host // empty' <<<"$agent")
  port=$(jq -r '.port // empty' <<<"$agent")
  [[ -z $host ]] || agent_cmd+=(--host "$host")
  [[ -z $port ]] || agent_cmd+=(--port "$port")
  if agent_is .allow_plain_http; then agent_cmd+=(--allow-plain-http); fi
}

# Bring the agent, when there is one, to the build just installed, and check it.
update_agent() {
  local why
  read_agent && agent_is .installed || return 0
  set_agent_cmd
  echo "the conductor server is a launchd agent; running: conductor ${agent_cmd[*]}"
  if ! conductor "${agent_cmd[@]}"; then
    why="conductor ${agent_cmd[*]} failed"
  elif ! read_agent; then
    why="its status can't be read"
  elif ! agent_is .running; then
    why="it isn't running"
  elif agent_is .stale; then
    why="it still runs an old build ($(jq -r '.stale_reason // "no reason given"' <<<"$agent"))"
  elif ! agent_is '.build != null'; then
    why="its build is unknown"
  else
    echo "the server agent runs $(jq -r '"build \(.build.git_sha) (\(.build.version)), pid \(.pid)"' <<<"$agent")"
    return 0
  fi
  echo "warning: the server agent isn't on the new build: $why"
  leftover "update the server agent ($why): conductor ${agent_cmd[*]}; then check: conductor server status"
}

# Dry run of the above. Sets agent_pid, the agent's process, empty without one.
dry_run_agent() {
  agent_pid=
  if ! read_agent; then
    echo "[dry-run] would restart the server's launchd agent, if installed"
  elif agent_is .installed; then
    set_agent_cmd
    agent_pid=$(jq -r '.pid // empty' <<<"$agent")
    echo "[dry-run] would run: conductor ${agent_cmd[*]}, and check the server's build"
  fi
}

# Warn when the server has never had a key and there is no old token (#4538): it then takes
# no changes, and answers only this machine. Reads only; says nothing when the keys can't be read.
warn_no_key() {
  local keys home=${CONDUCTOR_HOME:-$HOME/.conductor}
  command -v conductor >/dev/null || return 0
  keys=$(conductor server key list --json 2>/dev/null) || return 0
  jq -e 'type == "object" and .keys == []' >/dev/null 2>&1 <<<"$keys" || return 0
  [[ ! -e $home/server-token && ! -e $home/web-token ]] || return 0
  echo "warning: the conductor server has no key, so it takes no changes now, and answers only this machine"
  manual_step "make a key for each device: conductor server key create <name>"
}

# --- The queue hold (step 4) -------------------------------------------------
number_env() { # NAME DEFAULT — a whole number of seconds from the environment
  local val=${!1:-$2}
  [[ $val =~ ^[0-9]+$ ]] || die "$1 must be a whole number of seconds, got '$val'"
  printf '%s' "$val"
}
queue_wait_secs=$(number_env FINISH_QUEUE_WAIT_SECS 1800)
queue_poll_secs=$(number_env FINISH_QUEUE_POLL_SECS 10)
runner_stop_secs=$(number_env FINISH_RUNNER_STOP_SECS 120)
unit_wait_secs=$(number_env FINISH_UNIT_WAIT_SECS 30)
runs_wait_secs=$(number_env FINISH_RUNS_WAIT_SECS 1800)
# The backups (lib-finish-backup.sh): how many to keep, and where they go.
backup_keep=${FINISH_BACKUP_KEEP:-2}
[[ $backup_keep =~ ^[1-9][0-9]*$ ]] || die "FINISH_BACKUP_KEEP must be a whole number, at least 1, got '$backup_keep'"
if [[ -n ${FINISH_BACKUP_DIR:-} ]]; then
  [[ $FINISH_BACKUP_DIR == /* ]] || die "FINISH_BACKUP_DIR must be an absolute path, got '$FINISH_BACKUP_DIR'"
fi
[[ $no_backup == 1 || ${FINISH_BACKUP_DIR:-${CONDUCTOR_HOME:-$HOME/.conductor}} != *"'"* ]] \
  || die "the backup folder's path has a ' in it, which sqlite3's .backup can't take; set FINISH_BACKUP_DIR to another path"
# Where /proc is, for systemd_unit_for; the tests point it at a stand-in.
proc_root=${FINISH_PROC_ROOT:-/proc}

# The items `in_flight` counts, as `repo#ticket (state)`. An item whose run is paused
# (`queue pause --in-flight`, `workflow pause`) isn't in flight.
in_flight_jq='[ (.items // [])[]
  | select(.state == "running" or .state == "merging" or .state == "approved" or .state == "preparing"
           or ((.check // {}).state == "checking"))
  | select((try .wait.resource.kind catch null) != "paused")
  | "\(.repo)#\(.ticket) (\(if (.check // {}).state == "checking" then "check running" else .state end))" ]
  | join(", ")'

# The pause around the install (step 4), and what the wait is for.
if [[ $in_flight == 1 ]]; then
  pause_flag=--in-flight
  pause_desc="pausing the runs in flight at their next step"
else
  pause_flag=--let-merges-finish
  pause_desc="letting approved merges finish"
fi
pause_cmd="conductor queue pause $pause_flag --reason \"installing $v\""

# read_queue — sets q to `conductor queue status --json`, and q_paused, q_in_flight and
# q_running (true/false) from it. Returns 1 when the status can't be read.
read_queue() {
  q=$(conductor queue status --json 2>/dev/null) || return 1
  q_paused=$(jq -r '.runner.pause != null' <<<"$q" 2>/dev/null) || return 1
  q_in_flight=$(jq -r '.in_flight // false | tostring' <<<"$q" 2>/dev/null) || return 1
  q_running=$(jq -r '.runner.running // false | tostring' <<<"$q" 2>/dev/null) || return 1
}

# read_live_runs — reads `conductor workflow active --json` against the last status in $q, and
# sets gated_lines (one text per run of a `gated` item: not in flight, but its engine still runs
# the old conductor), outside (`ID (workflow, at step|gate NAME), ...`: the top-level runs of no
# queue item that aren't paused, #4702) and outside_lines (one text per such run). A queue item's
# own run, merge run, merge preparation (prepare_run_id) and check are the queue's. Returns 1,
# with live_err, when the runs can't be listed or read.
read_live_runs() {
  local active ids got
  gated_lines= outside= outside_lines= live_err=
  if ! active=$(conductor workflow active --json 2>/dev/null); then
    live_err="could not list live runs (conductor workflow active --json)"
    return 1
  fi
  ids=$(jq -c '{
      gated: [ (.items // [])[] | select(.state == "gated") | .workflow_run_id | strings ],
      queued: [ (.items // [])[] | .workflow_run_id, .merge_run_id, .prepare_run_id, (.check // {}).run_id | strings ] }' \
    <<<"$q" 2>/dev/null) || ids='{"gated":[],"queued":[]}'
  if ! got=$(jq -c -e --argjson ids "$ids" '
      if type != "object" then error("not an object") else . end
      | [ (.runs // [])[] | select(.parent_workflow_run_id == null) ] as $top
      | { gated: [ $top[] | .id as $id | select($ids.gated | any(. == $id))
                   | "run \($id) (\(.workflow_name)) of a gated queue item waits at a gate" ],
          outside: [ $top[] | .id as $id
                     | select(($ids.gated + $ids.queued) | any(. == $id) | not)
                     | select((try .wait.resource.kind catch null) != "paused")
                     | ((.active_steps // []) | sort_by(.position) | first) as $s
                     | { warn: "run \($id) (\(.workflow_name)) started outside the queue is still running",
                         desc: "\($id) (\(.workflow_name)\(if $s == null then ""
                                 elif ($s.gate_type != null or $s.status == "waiting") then ", at gate \($s.step_name)"
                                 else ", at step \($s.step_name)" end))" } ] }' \
      <<<"$active" 2>/dev/null); then
    live_err="could not read the live runs (conductor workflow active --json)"
    return 1
  fi
  if [[ -z $got ]]; then
    live_err="conductor workflow active --json printed no runs list"
    return 1
  fi
  gated_lines=$(jq -r '.gated[]' <<<"$got")
  outside_lines=$(jq -r '.outside[].warn' <<<"$got")
  outside=$(jq -r '[.outside[].desc] | join(", ")' <<<"$got")
}

# warn_lines TEXTS — each line of TEXTS as a warning that the run keeps the old conductor.
warn_lines() {
  local line
  while IFS= read -r line; do
    [[ -n $line ]] || continue
    echo "warning: $line; it keeps the old conductor until it ends (a release with a migration locks it out)"
  done <<<"$1"
}

# Warn about live top-level runs the queue doesn't count (read_live_runs): runs started outside
# the queue, and runs of `gated` items. Never fatal: the install goes on.
warn_live_runs() {
  if ! read_live_runs; then
    echo "warning: $live_err"
    return 0
  fi
  warn_lines "$gated_lines"
  warn_lines "$outside_lines"
}

# resume_queue — conductor queue resume; its output (the runs the pause paused, which it resumed
# first, --in-flight) goes to stdout, and holding=0 when it worked. Returns its status.
resume_queue() {
  conductor queue resume || return 1
  holding=0
}

# stop_before_install MSG — stop before the runner stop and the install: resume the queue when
# finish.sh paused it (a queue paused before stays paused), then die with MSG.
stop_before_install() {
  if [[ $we_paused == 1 ]]; then
    if resume_queue; then
      echo "resumed the queue (nothing was installed)"
    else
      echo "warning: conductor queue resume failed" >&2
    fi
  fi
  die "$1"
}

# poll_step START LIMIT STOP LIMIT_MSG PROGRESS_MSG READ_MSG — one turn of a wait loop: when LIMIT
# seconds have passed since START ($SECONDS), STOP LIMIT_MSG; else print PROGRESS_MSG, sleep
# queue_poll_secs and read the queue again (STOP READ_MSG when it can't be read).
poll_step() {
  if (( SECONDS - $1 >= $2 )); then
    "$3" "$4"
  fi
  echo "$5"
  sleep "$queue_poll_secs"
  read_queue || "$3" "$6"
}

# wait_runs_outside — with a migration: wait, up to runs_wait_secs and looking every
# queue_poll_secs, until no run outside the queue is going (read_live_runs, read again each time,
# so a run that starts during the wait is waited for). The time running out, or runs that can't
# be listed, stop before the install (stop_before_install).
wait_runs_outside() {
  local start=$SECONDS shown=0
  while :; do
    read_live_runs \
      || stop_before_install "could not list the live runs (conductor workflow active --json), so it can't tell that no run outside the queue is going; nothing is installed"
    if [[ $shown == 0 ]]; then
      warn_lines "$gated_lines"
      shown=1
    fi
    [[ -n $outside ]] || break
    poll_step "$start" "$runs_wait_secs" stop_before_install \
      "runs outside the queue are still going after ${runs_wait_secs}s: $outside; nothing is installed (wait longer with FINISH_RUNS_WAIT_SECS)" \
      "waiting for runs outside the queue, because this release migrates the database: $outside" \
      "could not read the milestone queue (conductor queue status --json) while waiting for the runs outside the queue; nothing is installed"
  done
  echo "no run outside the queue is going"
}

# migration_failed_message ERR PREV — what to print when the new conductor can't migrate the
# database (ERR, its first error line): the migration rolled back, so the database is
# unchanged, and how to go back to PREV, the version installed before (empty: unknown).
migration_failed_message() {
  echo "error: conductor $v could not migrate the database: $1"
  echo "the migration rolled back: the database is unchanged"
  if [[ -n $2 ]]; then
    echo "to go back to $2: git checkout v$2 && ./install-cli.sh && git checkout main"
  else
    echo "to go back, reinstall the conductor that was installed before"
  fi
  if [[ $no_backup == 0 && -n ${bk_dir:-} && -d ${bk_dir:-} ]]; then
    echo "the backup made before the install: $bk_dir (docs/releasing.md, \"Going back from a backup\")"
  fi
}

# check_migration PREV — open the database with the new build (`conductor queue status
# --json`, read-only), which migrates it. A migration or schema error stops the script with
# migration_failed_message; another failure is a warning. Sets db_checked=1 only on a success.
db_checked=0
check_migration() {
  local err first
  if err=$(conductor queue status --json 2>&1 >/dev/null); then
    db_checked=1
    return 0
  fi
  first=$(grep -m1 -i -E 'migration|schema error' <<<"$err") || first=
  if [[ -n $first ]]; then
    migration_failed_message "$first" "$1" >&2
    exit 1
  fi
  echo "warning: could not open the database with the new build (conductor queue status --json): ${err%%$'\n'*}"
}

# State of the hold, for the exit trap and the resume.
we_paused=0
runner_stopped=0
hold=0
holding=0
# On an exit with an error (RC) between the pause and the resume: say the queue is left paused
# and how to resume it.
hold_exit() {
  local rc=$1
  [[ $rc -ne 0 ]] || return 0
  if [[ $runner_stopped == 1 ]]; then
    echo "the queue runner was stopped for the install; once fixed, start it with: conductor queue run" >&2
  fi
  if [[ $we_paused == 1 ]]; then
    echo "the queue is left paused (installing $v); once fixed, resume it with: conductor queue resume" >&2
  else
    echo "the queue was paused before finish.sh and stays paused" >&2
  fi
}

# The scratch folders of the pre-build and of the migration trial, removed on every exit.
prebuild_root=
trial_dir=
on_exit() {
  local rc=$?
  [[ -z $trial_dir ]] || rm -rf -- "$trial_dir"
  [[ -z $prebuild_root ]] || rm -rf -- "$prebuild_root"
  [[ $holding == 0 ]] || hold_exit "$rc"
}
trap on_exit EXIT

# --- Preflight -------------------------------------------------------------
for tool in gh jq; do
  command -v "$tool" >/dev/null || die "$tool not found on PATH"
done
gh auth status >/dev/null 2>&1 || die "gh is not authenticated (run: gh auth login)"
branch=$(git rev-parse --abbrev-ref HEAD)
[[ $branch == main ]] || die "on '$branch'; run this from the checkout on main"
git diff --quiet HEAD || die "uncommitted changes to tracked files; commit or revert them first"
repo=$(gh repo view --json nameWithOwner -q .nameWithOwner)
git fetch --prune --tags origin

# Pull main now, so a change to this script in the release being finished takes effect:
# bash keeps running the copy it opened, so re-run the updated one right away.
if [[ $dry == 1 ]]; then
  echo "[dry-run] would run: git pull --ff-only origin main"
  if rel=$(git ls-files --full-name -- "$self" 2>/dev/null) && [[ -n $rel ]] \
    && new=$(git rev-parse -q --verify "origin/main:$rel" 2>/dev/null) \
    && [[ $new != "$(git hash-object "$self")" ]]; then
    echo "[dry-run] finish.sh differs on origin/main; would re-exec the updated script after the pull (this dry run continues with the current copy)"
  fi
else
  script_before=$(git hash-object "$self")
  git pull --ff-only origin main
  if [[ $(git hash-object "$self") != "$script_before" ]]; then
    if [[ -n ${FINISH_SH_REEXEC:-} ]]; then
      echo "warning: finish.sh changed again after a re-exec; continuing with the current copy"
    else
      say "finish.sh changed in the pull; re-running the updated script"
      FINISH_SH_REEXEC=1 exec bash "$self" "$@"
    fi
  fi
fi

# Sourced after the pull and re-exec, so the release's own copy is the one used.
# shellcheck source=../../.conductor/scripts/lib-version.sh
source "$(dirname "$self")/../../.conductor/scripts/lib-version.sh"
# shellcheck source=../../.conductor/scripts/lib-branch-home.sh
source "$(dirname "$self")/../../.conductor/scripts/lib-branch-home.sh"
# shellcheck source=lib-finish-backup.sh
source "$(dirname "$self")/lib-finish-backup.sh"

# The new conductor refuses an old [web] config section (#4326), so stop before anything does.
move_server="$(dirname "$self")/move-server.sh"
if ! config_err=$(bash "$move_server" check 2>&1); then
  [[ $dry == 1 ]] || { echo "$config_err" >&2; die "fix the config file first; nothing has run"; }
  echo "[dry-run] would stop here: $config_err"
fi

# --- 1. Verify the release -------------------------------------------------
say "Step 1: verify release $tag"
# awk reads to the end instead of exiting on the first match: an early exit closes the
# pipe, git log dies of SIGPIPE, and pipefail + set -e end the script with no message.
sha=$(git log origin/main --format='%H %s' | awk -v s="release: $v" '
  found { next }
  { h = $1; sub(/^[^ ]+ /, "") }
  $0 == s { print h; found = 1 }')
[[ -n $sha ]] || die "no 'release: $v' commit on origin/main; has the release PR merged?"
echo "release commit: $sha"

tag_sha() { git ls-remote --tags origin "refs/tags/$tag^{}" | awk '{print $1}'; }

# tag_ok SHA: the tag may point at the release commit, or at a later commit on origin/main
# when no other `release:` commit lies between them (#3885).
tag_ok() {
  local t=$1
  [[ -n $t ]] || return 1
  [[ $t == "$sha" ]] && return 0
  git merge-base --is-ancestor "$sha" "$t" 2>/dev/null || return 1
  git merge-base --is-ancestor "$t" origin/main 2>/dev/null || return 1
  [[ -z $(git log --format=%s "$sha..$t" | awk '/^release: / { print }') ]]
}

found=$(tag_sha)
if tag_ok "$found" && gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
  echo "already released: tag and GitHub release exist"
else
  # A tag already on a later commit means the run was started by hand there.
  wait_sha=$sha
  tag_ok "$found" && wait_sha=$found
  run_id=
  for _ in $(seq 1 30); do
    run_id=$(gh run list --repo "$repo" --workflow release.yml --limit 30 \
      --json databaseId,headSha,createdAt \
      | jq -r --arg sha "$wait_sha" '[.[] | select(.headSha == $sha)] | sort_by(.createdAt) | last | .databaseId // empty')
    [[ -n $run_id ]] && break
    echo "waiting for the Release workflow run on ${wait_sha:0:8}..."
    sleep 10
  done
  [[ -n $run_id ]] || die "no Release workflow run for $wait_sha; when it skipped (the release commit isn't main's head), run it by hand: gh workflow run release.yml --repo $repo -f version=$v -f commit=<main's head>"
  if ! gh run watch "$run_id" --repo "$repo" --exit-status; then
    die "Release workflow run $run_id failed; see: gh run view $run_id --repo $repo --log-failed"
  fi
  git fetch --prune --tags origin
  found=$(tag_sha)
  [[ -n $found ]] || die "tag $tag not found on origin after the Release workflow finished"
  tag_ok "$found" || die "tag $tag points at $found, which is neither the release commit $sha nor a later commit on main before the next release commit"
fi
url=$(gh release view "$tag" --repo "$repo" --json url -q .url) || die "no GitHub release $tag"
if [[ $found == "$sha" ]]; then
  echo "tag $tag -> ${sha:0:8}; release: $url"
else
  echo "tag $tag -> ${found:0:8}, $(git rev-list --count "$sha..$found") commit(s) after the release commit ${sha:0:8}; release: $url"
fi

# The pipeline base assets the Release workflow attaches (pipeline/README.md).
base_asset="conductor-pipeline-base-$v.tar.gz"
base_ok=1
if assets=$(gh release view "$tag" --repo "$repo" --json assets -q '.assets[].name'); then
  for a in "$base_asset" "$base_asset.sha256"; do
    if ! grep -qxF "$a" <<<"$assets"; then
      echo "warning: release $tag has no asset $a"
      leftover "release $tag is missing the pipeline base asset $a; see the Release workflow run"
      base_ok=0
    fi
  done
else
  echo "warning: could not list the assets of release $tag"
  leftover "could not list the assets of release $tag (gh release view $tag --json assets)"
  base_ok=0
fi
[[ $base_ok == 0 ]] || echo "pipeline base assets present: $base_asset and its .sha256"

# --- 2. Close the milestone ------------------------------------------------
say "Step 2: close milestone $v"
ms=$(gh api "repos/$repo/milestones?state=all&per_page=100" --paginate \
  | jq -c --arg t "$v" '[.[] | select(.title == $t)] | first // empty')
if [[ -z $ms ]]; then
  echo "warning: no milestone titled $v"
  leftover "no milestone titled $v to close"
else
  ms_state=$(jq -r .state <<<"$ms")
  ms_num=$(jq -r .number <<<"$ms")
  ms_open=$(jq -r .open_issues <<<"$ms")
  if [[ $ms_state == closed ]]; then
    echo "milestone $v is already closed"
  elif [[ $ms_open -gt 0 ]]; then
    echo "milestone $v still has $ms_open open issue(s); not closing it:"
    gh issue list --repo "$repo" --milestone "$v" --state open
    leftover "milestone $v has $ms_open open issue(s); move them, then close it"
  elif [[ $dry == 1 ]]; then
    echo "[dry-run] would close milestone $v (#$ms_num) and run conductor tickets sync ${repo##*/}"
  else
    gh api -X PATCH "repos/$repo/milestones/$ms_num" -f state=closed >/dev/null
    echo "closed milestone $v"
    # conductor's slug of the repo is its GitHub name.
    if ! conductor tickets sync "${repo##*/}"; then
      echo "warning: conductor tickets sync ${repo##*/} failed; the apps may show milestone $v as open for up to 5 minutes"
    fi
  fi
fi

# --- 3. Other open release branches ----------------------------------------
say "Step 3: other open release branches"
main_sha=$(git rev-parse origin/main)
found_any=0
for b in $(git for-each-ref --format='%(refname:strip=4)' 'refs/remotes/origin/release/*'); do
  [[ $b != "$v" ]] || continue
  # SemVer order (lib-version.sh, #4294), not sort -V: GNU sort -V puts 0.24.0 before
  # 0.24.0-alpha. A branch whose suffix isn't a version is skipped.
  release_version_valid "$b" && version_lt "$v" "$b" || continue
  if git rev-parse -q --verify "refs/tags/v$b" >/dev/null; then continue; fi
  found_any=1
  ref=origin/release/$b
  if git merge-base --is-ancestor origin/main "$ref"; then
    echo "release/$b: already contains main"
  elif git merge-base --is-ancestor "$ref" origin/main; then
    n=$(git rev-list --count "$ref..origin/main")
    if [[ $dry == 1 ]]; then
      echo "[dry-run] would fast-forward release/$b by $n commit(s)"
    elif err=$(git push origin "$main_sha:refs/heads/release/$b" 2>&1); then
      echo "release/$b: fast-forwarded $n commit(s)"
    else
      echo "$err" >&2
      echo "release/$b: fast-forward push rejected"
      leftover "release/$b: fast-forward push failed; merge main into it by hand"
    fi
  else
    own=$(git rev-list --count --cherry-pick --right-only "origin/main...$ref")
    behind=$(git rev-list --count "$ref..origin/main")
    if [[ $own -eq 0 ]]; then
      echo "release/$b: its commits are already on main but it cannot be fast-forwarded ($behind behind); main still needs merging in"
    else
      echo "release/$b: $own commit(s) of its own, $behind behind main; main needs merging in"
    fi
    echo "  git switch release/$b && git pull && git merge origin/main && git push"
    leftover "release/$b: merge main into it (git switch release/$b && git pull && git merge origin/main && git push)"
  fi
done
[[ $found_any == 1 ]] || echo "no other open release branches"

# --- 4. Update and install -------------------------------------------------
say "Step 4: hold the queue, install the CLI, update the plugin"
plugin_cmds="claude plugin marketplace update $marketplace && claude plugin update $plugin"
if [[ $dry == 1 ]]; then
  # The backup first, as the real run builds and compares before the pause: it predicts
  # whether the release migrates the database (newer), which the runs line needs.
  if [[ $no_backup == 1 ]]; then
    echo "[dry-run] would skip the backup and the migration trial (--no-backup)"
  else
    prev_version=
    if command -v conductor >/dev/null; then
      prev_version=$(conductor --version 2>/dev/null | awk '{print $2}') || prev_version=
    fi
    [[ $prev_version =~ $installed_version_re ]] || prev_version=
    dry_run_backup "$prev_version"
  fi
  if command -v conductor >/dev/null && read_queue; then
    echo "queue: paused $q_paused, in flight $q_in_flight, runner running $q_running"
    if [[ $q_paused == true ]]; then
      echo "[dry-run] the queue is already paused; would keep that pause and not resume it"
      [[ $in_flight == 0 ]] || echo "[dry-run] --in-flight changes nothing: the runs in flight would not be paused"
    else
      echo "[dry-run] would run: $pause_cmd"
    fi
    busy=$(jq -r "$in_flight_jq" <<<"$q" 2>/dev/null) || busy=
    if [[ $in_flight == 1 && $q_paused != true ]]; then
      echo "[dry-run] would wait up to ${queue_wait_secs}s for the runs in flight to pause at their next step${busy:+ (now in flight: $busy)}"
    else
      echo "[dry-run] would wait up to ${queue_wait_secs}s for nothing in flight${busy:+ (now: $busy)}"
    fi
    if [[ $newer == 1 || $no_backup == 1 ]]; then
      # Read once: the dry run polls nothing.
      if read_live_runs; then
        warn_lines "$gated_lines"
        if [[ -n $outside ]]; then
          echo "[dry-run] would wait up to ${runs_wait_secs}s for runs outside the queue, because this release may migrate the database (a prediction; the new build decides): $outside"
        else
          echo "[dry-run] no run outside the queue is going"
        fi
      else
        echo "[dry-run] could not list the live runs; the install would stop when this release migrates the database"
      fi
    else
      warn_live_runs
    fi
    [[ $q_running == false ]] || echo "[dry-run] would run: conductor queue stop, and wait for the runner to exit"
  else
    q_paused=false
    q_running=false
    echo "[dry-run] could not read the queue status; would pause the queue ($pause_cmd) and wait for nothing in flight"
  fi
  read_mcp_servers
  echo "[dry-run] would run: ./install-cli.sh"
  dry_run_tui
  echo "[dry-run] would open the database with the new build (conductor queue status --json)"
  dry_run_agent
  warn_no_key
  dry_run_stale_servers
  [[ $q_running == false ]] || echo "[dry-run] would run: conductor queue run"
  if [[ $base_ok == 1 ]]; then
    echo "[dry-run] would run: conductor pipeline fetch $v"
  else
    echo "[dry-run] would skip conductor pipeline fetch $v (release assets missing)"
  fi
  if [[ $q_paused != true ]]; then
    if [[ $in_flight == 1 ]]; then
      echo "[dry-run] would run: conductor queue resume, which resumes the runs the pause paused, and print what it resumed"
    else
      echo "[dry-run] would run: conductor queue resume"
    fi
  fi
  echo "[dry-run] would run: claude plugin marketplace update $marketplace"
  echo "[dry-run] would run: claude plugin update $plugin"
  if command -v claude >/dev/null; then
    if cur=$(plugin_version); then
      echo "plugin $plugin is currently at: ${cur:-not installed}"
    else
      echo "warning: could not read the plugin version"
    fi
  else
    echo "warning: claude not found on PATH; plugin would not be updated"
    leftover "update the plugin: $plugin_cmds"
  fi
else
  # Before the pause: the installed version, and the new build when there is a database to
  # try it on, so that neither the build nor a failure of it holds the queue.
  prev_version=$(conductor --version 2>/dev/null | awk '{print $2}') || prev_version=
  # newer: whether the new build's schemas are newer than the database's (compute_trial), so the
  # runs outside the queue are waited for before the install (#4702).
  newer=0
  if [[ $no_backup == 1 ]]; then
    echo "skipping the backup and the migration trial (--no-backup)"
    newer=1
    echo "the schemas weren't compared (--no-backup): waiting for runs outside the queue as for a migration"
  else
    [[ $prev_version =~ $installed_version_re ]] \
      || die "could not read the installed conductor's version (conductor --version gave '${prev_version}'); nothing is paused or installed (--no-backup installs without a backup)"
    backup_init "$prev_version"
    if [[ -f $bk_db ]]; then
      prebuild_root=$(mktemp -d "${TMPDIR:-/tmp}/finish-build.XXXXXX") || die "mktemp failed; nothing is paused or installed"
      ./install-cli.sh --root "$prebuild_root" \
        || die "could not build conductor $v (./install-cli.sh --root $prebuild_root); nothing is paused or installed"
      compute_trial "$prebuild_root/bin/conductor"
    else
      echo "no database at $bk_db: nothing to migrate, no migration trial"
    fi
  fi

  # Hold the queue: pause it, unless it is paused already, and wait for it to drain.
  read_queue || die "could not read the milestone queue (conductor queue status --json); nothing is paused or installed"
  runner_was_running=$q_running
  if [[ $q_paused == true ]]; then
    echo "the queue is already paused; keeping that pause (finish.sh won't end it)"
    [[ $in_flight == 0 ]] || echo "--in-flight changes nothing: the runs in flight are not paused, and finish.sh waits for them"
  else
    conductor queue pause "$pause_flag" --reason "installing $v" \
      || die "could not pause the queue (conductor queue pause); nothing is installed"
    we_paused=1
    echo "paused the queue (installing $v), $pause_desc"
  fi
  holding=1
  wait_start=$SECONDS
  while [[ $q_in_flight != false ]]; do
    busy=$(jq -r "$in_flight_jq" <<<"$q" 2>/dev/null) || busy=
    if [[ $in_flight == 1 && $we_paused == 1 ]]; then
      waiting="waiting for the runs in flight to pause at their next step: ${busy:-in_flight is true}"
    else
      waiting="waiting for the queue to drain: ${busy:-in_flight is true}"
    fi
    poll_step "$wait_start" "$queue_wait_secs" die \
      "the queue still has work in flight after ${queue_wait_secs}s: ${busy:-in_flight is true}; nothing is installed (wait longer with FINISH_QUEUE_WAIT_SECS)" \
      "$waiting" \
      "could not read the milestone queue (conductor queue status --json) while waiting for it to drain; nothing is installed"
  done
  echo "the queue has nothing in flight"
  if [[ $newer == 1 ]]; then
    wait_runs_outside
  else
    warn_live_runs
  fi
  if [[ $runner_was_running == true ]]; then
    conductor queue stop || die "could not stop the queue runner (conductor queue stop); nothing is installed"
    runner_stopped=1
    stop_start=$SECONDS
    while :; do
      read_queue || die "could not read the milestone queue (conductor queue status --json) while waiting for the runner to stop; nothing is installed"
      [[ $q_running == true ]] || break
      if (( SECONDS - stop_start >= runner_stop_secs )); then
        die "the queue runner is still running ${runner_stop_secs}s after conductor queue stop; nothing is installed"
      fi
      sleep "$queue_poll_secs"
    done
    echo "stopped the queue runner"
  fi

  if [[ $no_backup == 0 ]]; then
    backup_existing
    check_space
    [[ $bk_kept == 1 ]] || make_backup
    [[ $trial == 0 ]] || run_trial "$prebuild_root/bin/conductor"
  fi
  read_mcp_servers
  ./install-cli.sh
  remove_tui
  check_migration "$prev_version"
  [[ $no_backup == 1 || $db_checked == 0 ]] || prune_backups
  update_agent
  warn_no_key
  report_stale_servers
  if [[ $runner_stopped == 1 ]]; then
    if conductor queue run; then
      runner_stopped=0
      echo "started the queue runner again"
    else
      echo "warning: conductor queue run failed"
      leftover "start the queue runner: conductor queue run"
      hold=1
    fi
  fi
  if [[ $base_ok == 0 ]]; then
    echo "skipping conductor pipeline fetch $v: the release assets are missing"
  elif ! conductor pipeline fetch "$v"; then
    echo "warning: conductor pipeline fetch $v failed"
    leftover "fetch the pipeline base: conductor pipeline fetch $v"
    hold=1
  fi
  if [[ $we_paused == 0 ]]; then
    echo "the queue was paused before finish.sh; left paused"
  elif [[ $hold == 1 ]]; then
    echo "leaving the queue paused: a step of the install failed"
    leftover "the queue is still paused (installing $v); once the above is fixed: conductor queue resume"
  elif resumed=$(resume_queue); then
    [[ -z $resumed ]] || echo "$resumed"
    echo "resumed the queue"
  else
    echo "warning: conductor queue resume failed"
    leftover "resume the queue: conductor queue resume"
  fi
  holding=0

  if ! command -v claude >/dev/null; then
    echo "warning: claude not found on PATH; plugin not updated"
    leftover "update the plugin: $plugin_cmds"
  else
    before=$(plugin_version) || before=
    if ! claude plugin marketplace update "$marketplace"; then
      echo "warning: claude plugin marketplace update $marketplace failed"
      leftover "update the plugin: $plugin_cmds"
    elif ! claude plugin update "$plugin"; then
      echo "warning: claude plugin update $plugin failed"
      leftover "update the plugin: claude plugin update $plugin"
    else
      if ! after=$(plugin_version); then
        echo "warning: could not read the plugin version after the update"
        leftover "could not read the plugin version (claude plugin list failed); check: claude plugin list"
      elif [[ -z $after ]]; then
        echo "warning: plugin $plugin is not installed"
        leftover "conductor plugin not installed: claude plugin install $plugin"
      elif [[ $after != "$v" ]]; then
        echo "warning: plugin is at $after, expected $v"
        leftover "plugin $plugin is at $after, expected $v; check: claude plugin list"
      elif [[ $before == "$after" ]]; then
        echo "plugin $plugin: already at $v"
      else
        echo "plugin $plugin: ${before:-not installed} -> $after"
      fi
    fi
  fi
fi

# --- 5. What's left --------------------------------------------------------
say "Remaining manual steps"
if [[ $mcp_listed == 0 ]]; then
  echo "  restart Claude Code (loads the updated plugin), or run /mcp reconnect conductor in each session whose MCP server is from before $mcp_swap_since"
else
  echo "  restart Claude Code (loads the updated plugin)"
  [[ -z $mcp_steps ]] || printf '%s' "$mcp_steps" | sed 's/^/  /'
fi
if [[ -n $manual ]]; then
  printf '%s' "$manual" | sed 's/^/  /'
fi
if [[ -n $leftovers ]]; then
  echo
  echo "Left over from this run:"
  printf '%s' "$leftovers" | sed 's/^/  - /'
  exit 1
fi

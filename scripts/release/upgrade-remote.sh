#!/usr/bin/env bash
# Upgrade conductor on another machine over SSH to a release, restart its API server and
# queue runner, check it ended up on the new build, and smoke its own repos against the new
# pipeline base (#4027). Run it from this machine after finish.sh.
#
# Usage:
#   scripts/release/upgrade-remote.sh [--dry-run] <ssh-host> [<version>]
#   scripts/release/upgrade-remote.sh [--dry-run] --all [<version>]
#     e.g. scripts/release/upgrade-remote.sh studio-mac 0.34.2
#
# <version> is X.Y.Z or vX.Y.Z; the default is the highest v* tag in this checkout after
# `git fetch --tags origin` (no fetch in a dry run). Each host may have a per-host file,
# ~/.conductor/remotes/<host>.toml (under CONDUCTOR_HOME when set), of flat `key = value`
# lines:
#
#   host               the ssh destination, when it differs from the file name
#   checkout           the conductor-ai checkout on the remote (default ~/conductor-ai)
#   web_port           the port the server listens on (default 3000)
#   server_launchd_label  restart the server with `launchctl kickstart -k gui/<uid>/<label>`
#                      (web_launchd_label until 0.42). For the agent that `conductor server
#                      install` makes, it is com.devinrosen.conductor-server
#   web_tmux_pane      or restart it in this tmux pane: Ctrl-C, then <web_command>
#   web_command        what the pane runs (default `conductor server run`)
#   runner_command     starts the queue runner (default `conductor queue run`)
#   stop_timeout_secs  how long to wait for the runner to stop (default 120)
#
# A web_launchd_label, or a web_command that names conductor-web or CONDUCTOR_WEB_TOKEN, fails at
# `settings` before any SSH call: the server is `conductor server run` now (#4326).
#
# The steps, each run on the remote with ~/.cargo/bin first on PATH:
#
#   checkout       refuse uncommitted changes to tracked files, `git fetch --tags origin`,
#                  check out the tag (a detached HEAD)
#   check-config   `move-server.sh check` of the new checkout: a [web] section with settings in
#                  the remote's config.toml, now [server], fails here with nothing stopped
#   stop-runner    `conductor queue stop`, with the conductor still installed, then wait until
#                  `queue status --json` shows the runner stopped (#4091). Nothing is ever
#                  signalled: a runner that won't stop fails the step with nothing installed,
#                  and runs already started carry on. A failure after the stop request says how
#                  to start the runner once it has exited
#   install        `conductor --version` (the version to go back to), then ./install-cli.sh,
#                  which holds the server too and uninstalls conductor-web, the server of 0.42
#                  and older. When it fails after this script stopped the runner, it starts the runner again with <runner_command> on
#                  whatever is installed, or, when that fails, says the runner is stopped and
#                  how to start it; the step fails either way
#   migrate        `conductor queue status --json` opens the database with the new build, which
#                  migrates it. A migration or schema error fails the step, saying the
#                  migration rolled back, so the database is unchanged, and how to go back
#                  (cd <checkout> && git checkout v<previous> && ./install-cli.sh); when this
#                  script stopped the runner, also that it is stopped and how to start it
#   restart-server the launchd label or tmux pane; with neither, the restart is printed as a
#                  manual step and verify-health decides. A launchd job that still runs
#                  conductor-web is changed to `conductor server run` (move-server.sh plist, which
#                  keeps the old file beside it) and loaded again
#   start-runner   <runner_command>
#   verify-version `conductor --version` is the version
#   verify-health  `curl http://127.0.0.1:<web_port>/health`, on the remote, reports the tag's
#                  commit
#   verify-runner  `queue status --json` shows a live runner
#   smoke          `conductor pipeline fetch <version>`, then `conductor pipeline smoke
#                  --base-dir <remote home>/pipeline-base/<version> --json` over the repos
#                  registered on the remote; prints the smoked, failed and skipped counts and
#                  each failed repo. Runs only after every step above passed.
#
# A failure prints `error: <host>: step <step> failed: <reason>` and exits 1. --dry-run
# prints each remote command and makes no SSH connection. --all upgrades every host with a
# file in ~/.conductor/remotes/, carries on past a failed one, prints one line per host and
# exits 1 when any failed. jq is needed on this machine; git and curl on the remote.
#
# Test hooks: UPGRADE_REMOTE_SSH (default ssh), UPGRADE_REMOTE_POLL_SECS (default 5),
# UPGRADE_REMOTE_STOP_TIMEOUT (overrides stop_timeout_secs). bash 3.2 compatible.
set -euo pipefail

usage() {
  echo "usage: $0 [--dry-run] (<ssh-host> | --all) [<version>]   (e.g. studio-mac 0.34.2)" >&2
  exit 2
}

dry=0
all=0
host_arg=
v=
for arg in "$@"; do
  case $arg in
    --dry-run) dry=1 ;;
    --all) all=1 ;;
    -*) usage ;;
    *)
      if [[ $all -eq 0 && -z $host_arg ]]; then
        host_arg=$arg
      elif [[ -z $v ]]; then
        v=$arg
      else
        usage
      fi
      ;;
  esac
done
# `--all` given after a host: that host was the version.
if [[ $all -eq 1 && -n $host_arg ]]; then
  [[ -z $v ]] || usage
  v=$host_arg
  host_arg=
fi
[[ $all -eq 1 || -n $host_arg ]] || usage

say() { echo "==> $*"; }
die() { echo "error: $*" >&2; exit 1; }

ssh_cmd=${UPGRADE_REMOTE_SSH:-ssh}
poll=${UPGRADE_REMOTE_POLL_SECS:-5}
local_home=${CONDUCTOR_HOME:-$HOME/.conductor}
remotes_dir="$local_home/remotes"

if [[ $dry -eq 0 ]]; then
  command -v jq >/dev/null 2>&1 || die "jq is required"
fi

# --- The version --------------------------------------------------------------------------
if [[ -z $v ]]; then
  git rev-parse --show-toplevel >/dev/null 2>&1 \
    || die "no version given and not in a git checkout to take the latest v* tag from"
  if [[ $dry -eq 0 ]]; then
    git fetch --quiet --tags origin || echo "warning: git fetch --tags origin failed; using the local tags" >&2
  fi
  v=$(git tag -l 'v[0-9]*' --sort=-v:refname | sed -n '1p')
  [[ -n $v ]] || die "no v* tag in this checkout; give the version"
fi
v=${v#v}
if [[ ! $v =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "invalid version '$v': expected X.Y.Z (e.g. 0.34.2)" >&2
  exit 2
fi
tag="v$v"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# --- Per-host settings --------------------------------------------------------------------
# toml_get FILE KEY — the value of a flat `KEY = "value"` or `KEY = 123` line; empty when the
# file or key is missing.
toml_get() {
  [[ -f $1 ]] || return 0
  sed -n "s/^[[:space:]]*$2[[:space:]]*=[[:space:]]*//p" "$1" | head -1 \
    | sed -e 's/[[:space:]]*#.*$//' -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"
}

# rword PATH — PATH as one remote shell word: a leading ~ becomes "$HOME", the rest quoted.
rword() {
  case $1 in
    '~') printf '"$HOME"' ;;
    '~/'*) printf '"$HOME"/%q' "${1#\~/}" ;;
    *) printf '%q' "$1" ;;
  esac
}

# --- Running on the remote ----------------------------------------------------------------
prefix='export PATH="$HOME/.cargo/bin:$PATH"'
R_OUT=
R_ERR=
R_RC=0

# remote STEP CMD — run CMD on $dest in a login bash. Sets R_OUT (stdout), R_ERR (stderr) and
# R_RC. In a dry run it prints the command and sets R_RC=0 with no output.
remote() {
  local step=$1 cmd=$2
  R_OUT= R_ERR= R_RC=0
  if [[ $dry -eq 1 ]]; then
    echo "[dry-run] $name $step: $cmd"
    return 0
  fi
  R_OUT=$("$ssh_cmd" "$dest" "bash -lc $(printf %q "$prefix; $cmd")" 2>"$work/err") || R_RC=$?
  R_ERR=$(cat "$work/err")
  return 0
}

# remote_stream STEP CMD — like remote, but the command's output goes straight to this
# script's stderr (a long install); sets only R_RC.
remote_stream() {
  local step=$1 cmd=$2
  R_OUT= R_ERR= R_RC=0
  if [[ $dry -eq 1 ]]; then
    echo "[dry-run] $name $step: $cmd"
    return 0
  fi
  "$ssh_cmd" "$dest" "bash -lc $(printf %q "$prefix; $cmd")" >&2 || R_RC=$?
  return 0
}

# last_err — the last non-empty line of R_ERR, or "exit <R_RC>".
last_err() {
  local l
  l=$(printf '%s\n' "$R_ERR" | sed '/^[[:space:]]*$/d' | tail -1)
  if [[ -n $l ]]; then printf '%s' "$l"; else printf 'exit %s' "$R_RC"; fi
}

failed_step=
# fail_step STEP REASON — report the failure and return 1.
fail_step() {
  failed_step=$1
  echo "error: $name: step $1 failed: $2" >&2
  return 1
}

# record_failure STEP REASON — report a failed check and go on. upgrade_host's `first` and
# `first_reason` keep the first one.
record_failure() {
  fail_step "$1" "$2" || true
  [[ -n $first ]] || { first=$1; first_reason=$2; }
}

# install_failed REASON — fail the install step and return 1. When upgrade_host's
# `stopped_runner` says this run stopped the runner, start it again with `runner_command`,
# which runs whatever conductor is installed now, or say it is stopped and how to start it.
install_failed() {
  fail_step install "$1" || true
  if [[ $stopped_runner -eq 1 ]]; then
    remote start-runner "$runner_command"
    if [[ $R_RC -eq 0 ]]; then
      echo "note: $name: the queue runner was started again with the installed conductor ($runner_command)" >&2
    else
      echo "error: $name: the queue runner is stopped; starting it again failed: $(last_err). Start it on $dest with: $runner_command" >&2
    fi
  fi
  return 1
}

# migrate_failed PREV — fail the migrate step: the new build couldn't open the database (R_ERR).
# On a migration or schema error the migration rolled back, so say the database is unchanged
# and how to go back to PREV, the version installed before (empty: unknown). When upgrade_host's
# `stopped_runner` says this run stopped the runner, say it is stopped and how to start it: the
# new build can't open the database, so it isn't started here.
migrate_failed() {
  local err back
  err=$(printf '%s\n' "$R_ERR" | grep -m1 -i -E 'migration|schema error') || err=
  if [[ -n $err ]]; then
    back="reinstall the conductor that was installed before"
    [[ -z $1 ]] || back="to go back to $1: cd $checkout && git checkout v$1 && ./install-cli.sh"
    fail_step migrate "$err; the migration rolled back: the database is unchanged; $back" || true
  else
    fail_step migrate "conductor queue status --json: $(last_err)" || true
  fi
  if [[ $stopped_runner -eq 1 ]]; then
    echo "error: $name: the queue runner is stopped; once conductor opens the database, start it on $dest with: $runner_command" >&2
  fi
  return 1
}

# wait_for TIMEOUT_SECS CMD... — run CMD every $poll seconds until it succeeds; returns 1 when
# it still fails after TIMEOUT_SECS.
wait_for() {
  local timeout=$1 since=$SECONDS
  shift
  until "$@"; do
    (( SECONDS - since < timeout )) || return 1
    sleep "$poll"
  done
}

# A probe that can't read its answer sets probe_err to why: the command's own error, or the
# output it couldn't use.
probe_err=
unusable_output() {
  local o=${R_OUT//$'\n'/ }
  probe_err="unusable output: ${o:-(empty)}"
  probe_err=${probe_err:0:200}
}

# runner_running STEP — sets `running` from `conductor queue status --json` (true/false);
# returns 1 with probe_err set when the status can't be read.
runner_running() {
  probe_err=
  remote "$1" "conductor queue status --json"
  [[ $R_RC -eq 0 ]] || { probe_err=$(last_err); return 1; }
  running=$(jq -r '.runner.running // false' <<<"$R_OUT" 2>/dev/null) || { unusable_output; return 1; }
  [[ $running == true || $running == false ]] || { unusable_output; return 1; }
}

# The runner has stopped, or waiting longer is no use because its status can't be read.
runner_stopped_or_unreadable() {
  runner_running stop-runner || return 0
  [[ $running == false ]]
}

runner_live() {
  runner_running verify-runner && [[ $running == true ]]
}

# health_version STEP — sets `server_sha` from /health on the remote; returns 1 with probe_err set
# when it can't.
health_version() {
  probe_err=
  remote "$1" "curl -fsS --max-time 5 http://127.0.0.1:$web_port/health"
  [[ $R_RC -eq 0 ]] || { probe_err=$(last_err); return 1; }
  server_sha=$(jq -r '.version // empty' <<<"$R_OUT" 2>/dev/null) || { unusable_output; return 1; }
  [[ -n $server_sha ]] || { unusable_output; return 1; }
}

# --- One host -----------------------------------------------------------------------------
# upgrade_host NAME — every step for the host whose per-host file is remotes/NAME.toml.
# Returns 1 with failed_step set at the first failure. Each failure is handled explicitly:
# set -e doesn't apply inside a function called from a condition.
upgrade_host() {
  name=$1
  failed_step=
  local conf="$remotes_dir/$name.toml"
  if [[ -f $conf ]]; then
    say "$name: settings from $conf"
  else
    say "$name: no per-host file ($conf); using the defaults"
  fi
  dest=$(toml_get "$conf" host)
  [[ -n $dest ]] || dest=$name
  local checkout server_label web_pane web_command runner_command stop_timeout
  checkout=$(toml_get "$conf" checkout)
  web_port=$(toml_get "$conf" web_port)
  server_label=$(toml_get "$conf" server_launchd_label)
  web_pane=$(toml_get "$conf" web_tmux_pane)
  web_command=$(toml_get "$conf" web_command)
  runner_command=$(toml_get "$conf" runner_command)
  stop_timeout=${UPGRADE_REMOTE_STOP_TIMEOUT:-$(toml_get "$conf" stop_timeout_secs)}
  # Quoted, so the ~ expands on the remote, not here.
  [[ -n $checkout ]] || checkout='~/conductor-ai'
  : "${web_port:=3000}" "${web_command:=conductor server run}"
  : "${runner_command:=conductor queue run}" "${stop_timeout:=120}"
  if [[ -n $(toml_get "$conf" web_launchd_label) ]]; then
    fail_step settings "web_launchd_label is now server_launchd_label; rename it in $conf"
    return 1
  fi
  case $web_command in
    *conductor-web* | *CONDUCTOR_WEB_TOKEN*)
      fail_step settings "web_command '$web_command' uses an old name: conductor-web is now \`conductor server run\`, and CONDUCTOR_WEB_TOKEN is CONDUCTOR_SERVER_TOKEN; change it in $conf"
      return 1 ;;
  esac
  [[ $web_port =~ ^[0-9]+$ ]] || { fail_step settings "web_port '$web_port' is not a number"; return 1; }
  [[ $stop_timeout =~ ^[0-9]+$ ]] || { fail_step settings "stop_timeout_secs '$stop_timeout' is not a number"; return 1; }
  local co manual='' tag_sha='<tag commit>' running server_sha stopped_runner=0

  # 1. checkout
  co=$(rword "$checkout")
  say "$name: check out $tag in $checkout"
  remote checkout "cd $co || exit 1
git rev-parse --is-inside-work-tree >/dev/null 2>&1 || { echo \"$checkout is not a git checkout\" >&2; exit 1; }
if [ -n \"\$(git status --porcelain --untracked-files=no)\" ]; then
  git status --short --untracked-files=no >&2
  echo \"uncommitted changes to tracked files in $checkout; commit or discard them first\" >&2
  exit 1
fi
git fetch --quiet --tags origin || { echo 'git fetch --tags origin failed' >&2; exit 1; }
git rev-parse --verify -q 'refs/tags/$tag^{commit}' >/dev/null || { echo 'no tag $tag on origin' >&2; exit 1; }
git checkout --quiet '$tag' || exit 1
git rev-parse '$tag^{commit}'"
  if [[ $R_RC -ne 0 ]]; then
    printf '%s\n' "$R_ERR" >&2
    fail_step checkout "$(last_err)"
    return 1
  fi
  [[ $dry -eq 1 ]] || tag_sha=$(printf '%s\n' "$R_OUT" | tail -1)

  # 2. check-config: before anything stops, since the new conductor refuses an old section.
  say "$name: check its config"
  remote check-config "cd $co && ./scripts/release/move-server.sh check"
  [[ $R_RC -eq 0 ]] || { fail_step check-config "$(last_err)"; return 1; }

  # 3. stop-runner: ask, then wait; never signal. It runs before install, so the conductor
  # that stops the runner is the one that started it.
  say "$name: stop the queue runner"
  if [[ $dry -eq 1 ]]; then
    remote stop-runner "conductor queue stop"
    remote stop-runner "conductor queue status --json   # until .runner.running is false, up to ${stop_timeout}s"
  else
    runner_running stop-runner || { fail_step stop-runner "can't read conductor queue status --json: $probe_err"; return 1; }
    if [[ $running == false ]]; then
      echo "    no queue runner is running"
    else
      remote stop-runner "conductor queue stop"
      [[ $R_RC -eq 0 ]] || { fail_step stop-runner "conductor queue stop: $(last_err)"; return 1; }
      stopped_runner=1
      # No restart on a failure from here: the old runner may still be alive.
      local after_stop="nothing was installed; the runner was asked to stop and was not signalled, so it is stopped or may stop later. Once it has exited, start it on $dest with: $runner_command"
      if ! wait_for "$stop_timeout" runner_stopped_or_unreadable; then
        fail_step stop-runner "the queue runner is still running after ${stop_timeout}s; $after_stop"
        return 1
      fi
      [[ -z $probe_err ]] || { fail_step stop-runner "can't read conductor queue status --json: $probe_err; $after_stop"; return 1; }
      echo "    the queue runner stopped"
    fi
  fi

  # 4. install, after reading the version installed now, to go back to.
  say "$name: install the CLI, which holds the server"
  local prev=''
  remote install "conductor --version"
  [[ $R_RC -ne 0 ]] || prev=$(awk 'NR == 1 { print $2 }' <<<"$R_OUT")
  remote_stream install "cd $co && ./install-cli.sh"
  [[ $R_RC -eq 0 ]] || { install_failed "./install-cli.sh exited $R_RC"; return 1; }

  # 5. migrate: open the database with the new build, which migrates it.
  say "$name: open the database with the new build"
  remote migrate "conductor queue status --json"
  [[ $R_RC -eq 0 ]] || { migrate_failed "$prev"; return 1; }

  # 6. restart-server
  say "$name: restart the server"
  local restarted=1 label
  if [[ -n $server_label ]]; then
    label=$(printf %q "$server_label")
    # A job that still runs conductor-web is changed and loaded again; any other is kickstarted.
    remote restart-server "cd $co && moved=\$(./scripts/release/move-server.sh plist $label) || exit 1
[ \"\$moved\" = moved ] || launchctl kickstart -k \"gui/\$(id -u)/\"$label"
    [[ $R_RC -eq 0 ]] || { fail_step restart-server "launchd job $server_label: $(last_err)"; return 1; }
  elif [[ -n $web_pane ]]; then
    remote restart-server "tmux send-keys -t $(printf %q "$web_pane") C-c && sleep $(printf %q "$poll") && tmux send-keys -t $(printf %q "$web_pane") $(printf %q "$web_command") Enter"
    [[ $R_RC -eq 0 ]] || { fail_step restart-server "tmux pane $web_pane: $(last_err)"; return 1; }
  else
    restarted=0
    manual="restart the server on $dest (e.g. $web_command); set server_launchd_label or web_tmux_pane in $conf to have this script do it"
    echo "manual step: $manual"
  fi
  if [[ $restarted -eq 1 && $dry -eq 0 ]]; then
    # Wait (about 30s) for the new server to answer; verify-health reports one that doesn't.
    wait_for 30 health_version restart-server || true
  fi

  # 7. start-runner
  say "$name: start the queue runner"
  remote start-runner "$runner_command"
  [[ $R_RC -eq 0 ]] || { fail_step start-runner "$runner_command: $(last_err)"; return 1; }

  # 8. verify: every check runs, the first failing one names the step.
  say "$name: verify"
  local first='' first_reason='' got
  remote verify-version "conductor --version"
  if [[ $dry -eq 0 ]]; then
    got=$(awk 'NR == 1 { print $2 }' <<<"$R_OUT")
    if [[ $R_RC -eq 0 && $got == "$v" ]]; then
      echo "    verify-version: conductor $got"
    else
      [[ $R_RC -eq 0 ]] || got="conductor --version failed: $(last_err)"
      record_failure verify-version "expected conductor $v, found ${got:-nothing}"
    fi
  fi

  if [[ $dry -eq 1 ]]; then
    remote verify-health "curl -fsS --max-time 5 http://127.0.0.1:$web_port/health"
  elif health_version verify-health; then
    if [[ ${server_sha:0:7} == "${tag_sha:0:7}" && ( $tag_sha == "$server_sha"* || $server_sha == "$tag_sha"* ) ]]; then
      echo "    verify-health: the server on ${server_sha}"
    else
      record_failure verify-health "the server reports build $server_sha, expected $tag ($tag_sha)"
    fi
  else
    record_failure verify-health "can't read the build from http://127.0.0.1:$web_port/health: $probe_err"
  fi

  if [[ $dry -eq 1 ]]; then
    remote verify-runner "conductor queue status --json   # .runner.running is true"
  # The detached runner needs a moment to claim and heartbeat.
  elif wait_for 15 runner_live; then
    echo "    verify-runner: the queue runner is live"
  elif [[ -n $probe_err ]]; then
    record_failure verify-runner "can't read conductor queue status --json: $probe_err"
  else
    record_failure verify-runner "no live queue runner in conductor queue status --json"
  fi
  if [[ -n $first ]]; then
    fail_step "$first" "$first_reason (the smoke was skipped)" || true
    [[ -z $manual ]] || echo "manual step: $manual" >&2
    return 1
  fi

  # 9. smoke the remote's own registered repos against the new base.
  say "$name: smoke its repos against pipeline base $v"
  remote smoke "conductor pipeline fetch $v"
  [[ $R_RC -eq 0 ]] || { fail_step smoke "conductor pipeline fetch $v: $(last_err)"; return 1; }
  remote smoke "conductor pipeline smoke --base-dir \"\${CONDUCTOR_HOME:-\$HOME/.conductor}/pipeline-base/$v\" --json"
  if [[ $dry -eq 0 ]]; then
    local report n_ok n_fail n_skip failed_repos
    # One pass: the counts on the first line, then a line per failed repo. A repo failed when
    # it has an error, a failed validate, or a failed smoke (RepoSmoke::failed); a repo with
    # skipped_reason was skipped.
    if ! report=$(jq -r '
        def failed: .error != null or (.validate != null and .validate.passed == false)
          or any((.smokes // [])[]; .status == "fail");
        [.repos[] | select(.skipped_reason == null)] as $ran
        | [$ran[] | select(failed)] as $bad
        | "\(($ran | length) - ($bad | length))\t\($bad | length)\t\((.repos | length) - ($ran | length))",
          ($bad[] | "  \(.repo)" + (if .error != null then ": \(.error)"
              elif (.validate != null and .validate.passed == false) then ": workflow validate failed"
              else ": smoke failed (" + ([.smokes[] | select(.status == "fail") | .workflow] | join(", ")) + ")" end))' <<<"$R_OUT" 2>/dev/null) \
      || [[ -z $report ]]; then
      fail_step smoke "can't read conductor pipeline smoke --json (exit $R_RC): $(last_err)"
      return 1
    fi
    IFS=$'\t' read -r n_ok n_fail n_skip <<<"$report"
    failed_repos=$(sed '1d' <<<"$report")
    echo "smoke: $n_ok smoked, $n_fail failed, $n_skip skipped"
    if [[ $n_fail -gt 0 ]]; then
      printf '%s\n' "$failed_repos"
      fail_step smoke "$n_fail repo(s) failed against base $v: $(printf '%s\n' "$failed_repos" | sed 's/^  //; s/:.*//' | paste -sd, - | sed 's/,/, /g')"
      [[ -z $manual ]] || echo "manual step: $manual" >&2
      return 1
    fi
    # conductor decides whether the smoke passed; the report only says which repos failed.
    if [[ $R_RC -ne 0 ]]; then
      fail_step smoke "conductor pipeline smoke exited $R_RC with no failed repo in its report: $(last_err)"
      [[ -z $manual ]] || echo "manual step: $manual" >&2
      return 1
    fi
  fi

  if [[ $dry -eq 1 ]]; then
    say "$name: dry run, nothing changed"
  else
    say "$name: upgraded to $v (${tag_sha:0:12}), server and runner restarted, verified"
  fi
  [[ -z $manual ]] || echo "manual step: $manual"
  return 0
}

# --- Hosts --------------------------------------------------------------------------------
if [[ $all -eq 0 ]]; then
  [[ -z $host_arg || $host_arg != */* ]] || die "invalid host '$host_arg'"
  upgrade_host "$host_arg" || exit 1
  exit 0
fi

hosts=()
for f in "$remotes_dir"/*.toml; do
  [[ -f $f ]] || continue
  b=$(basename "$f")
  hosts+=("${b%.toml}")
done
[[ ${#hosts[@]} -gt 0 ]] || die "--all: no per-host files in $remotes_dir"

summary=
any_failed=0
for h in "${hosts[@]}"; do
  if upgrade_host "$h"; then
    summary="${summary}  $h: ok"$'\n'
  else
    summary="${summary}  $h: failed at ${failed_step:-unknown}"$'\n'
    any_failed=1
  fi
  echo
done
say "summary for $tag"
printf '%s' "$summary"
exit "$any_failed"

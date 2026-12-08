#!/usr/bin/env bash
# Steps after the `release/X.Y.Z` -> `main` release PR merges.
#
# Usage:
#   scripts/release/finish.sh [--dry-run] [--no-restart-web] <version>
#     e.g. scripts/release/finish.sh 0.21.1
#
# Run it from the main checkout, on `main`, with no uncommitted changes to tracked files.
# Preflight (before any side effect): gh and jq are installed, gh is authenticated, the
# checkout is on main and clean. Then `git fetch --prune --tags origin` and
# `git pull --ff-only origin main`. When the pull changed this script, it re-runs the
# updated copy with the same arguments (FINISH_SH_REEXEC=1, internal, stops a second
# re-exec), so a release's own changes to finish.sh run for that release. The pull comes
# before step 1, so nothing has run yet and no step runs twice.
#
#   1. Verify the release: find the `release: X.Y.Z` commit on origin/main, wait for the
#      Release workflow run on it, then check that tag vX.Y.Z on origin points at that
#      commit and that the GitHub release vX.Y.Z exists with the pipeline base assets
#      (conductor-pipeline-base-X.Y.Z.tar.gz and its .sha256; missing ones are reported at
#      the end, not fatal).
#   2. Close the X.Y.Z milestone (left open, and reported, if it still has open issues).
#   3. For every later `release/*` branch with no `v` tag, fast-forward it to main when it
#      has no commits of its own (a plain, non-force push). Otherwise print that main needs
#      merging in; this script never merges or force-pushes.
#   4. `./install-cli.sh`, then `./install-web.sh` (builds the frontend with bun and installs
#      conductor-web; a failure is left over, not fatal). After a web install, a running
#      conductor-web that predates it (`conductor dev processes --json`, kind web, stale) is
#      restarted when it runs the installed ~/.cargo/bin/conductor-web: SIGTERM, a wait of up
#      to FINISH_WEB_WAIT seconds (default 15, never SIGKILL), then the same command with its
#      CONDUCTOR_HOST, CONDUCTOR_PORT, CONDUCTOR_HOME and RUST_LOG, typed into its tmux pane
#      when it has one, otherwise launched detached with output appended to
#      ~/.conductor/logs/web.log (FINISH_WEB_LOG overrides it); the new PID is printed. The
#      restart is held, and left over, while `conductor workflow active` lists a run (the web
#      runs workflows in its own process), with --no-restart-web, or when the server runs
#      another binary (a restart wouldn't pick up the install). Then
#      `conductor pipeline fetch X.Y.Z` (downloads the base into the
#      cache and checks its SHA-256, end to end; skipped when step 1 found the assets
#      missing), then (when `claude` is on PATH) `claude plugin marketplace update conductor-ai` and
#      `claude plugin update conductor@conductor-ai`, and check the plugin is at X.Y.Z.
#   5. Print what is left by hand: restart Claude Code or run `/mcp`, plus anything
#      steps 1-4 could not do (a missing `claude`, a failed plugin update or web install,
#      or a stale conductor-web that wasn't restarted included).
#
# --dry-run runs the read-only checks (including the wait for the Release workflow) and
# prints each action it would take instead of taking it, the plugin commands included.
# It lists the running conductor-web servers it would restart, killing and launching
# nothing (when the installed conductor predates `dev processes --json`, it says so).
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
  echo "usage: $0 [--dry-run] [--no-restart-web] <version>   (e.g. 0.21.1)" >&2
  exit 2
}

dry=0
restart_web=1
v=
for arg in "$@"; do
  case $arg in
    --dry-run) dry=1 ;;
    --no-restart-web) restart_web=0 ;;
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
plugin=conductor@conductor-ai
marketplace=conductor-ai

die() { echo "error: $*" >&2; exit 1; }
say() { echo "==> $*"; }

leftovers=
leftover() { leftovers="${leftovers}${*}"$'\n'; }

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

# --- conductor-web restart helpers (step 4) ---------------------------------
web_wait=${FINISH_WEB_WAIT:-15}
web_log=${FINISH_WEB_LOG:-$HOME/.conductor/logs/web.log}
# Field separator for the jq records below: not whitespace, so empty fields survive `read`.
fs=$'\x1f'

# Single-quote $1 for a shell command line.
shq() { printf "'%s'" "${1//\'/\'\\\'\'}"; }

# $1 with its directory resolved through symlinks (unchanged when the directory is missing).
canon_path() {
  local d
  d=$(dirname "$1")
  if [[ -d $d ]]; then
    printf '%s/%s' "$(cd -P "$d" && pwd -P)" "$(basename "$1")"
  else
    printf '%s' "$1"
  fi
}

installed_web=$(canon_path "${CARGO_HOME:-$HOME/.cargo}/bin/conductor-web")

# Controlling tty of PID (e.g. ttys009, pts/3); empty when it has none.
web_tty() {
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

# Sets w_tty, w_pane_id, w_target and w_where (a description) for the web server PID $1.
web_location() {
  local pane
  w_tty=$(web_tty "$1")
  pane=$(tmux_pane_for_tty "$w_tty")
  w_pane_id=${pane%% *}
  w_target=${pane#* }
  if [[ -n $pane ]]; then
    w_where="tty $w_tty, tmux pane $w_target"
  elif [[ -n $w_tty ]]; then
    w_where="tty $w_tty, no tmux pane"
  else
    w_where="no tty"
  fi
}

# The conductor-web variables of PID $1's environment, one KEY=value per line (best effort:
# /proc on Linux, `ps -E` on macOS). Only these four, so no other secrets are carried over.
web_env() {
  local raw key line
  if [[ -r /proc/$1/environ ]]; then
    raw=$(tr '\0' '\n' <"/proc/$1/environ" 2>/dev/null) || raw=
  else
    raw=$(ps -E -ww -o command= -p "$1" 2>/dev/null | tr ' ' '\n') || raw=
  fi
  for key in CONDUCTOR_HOST CONDUCTOR_PORT CONDUCTOR_HOME RUST_LOG; do
    line=$(grep -m1 "^$key=" <<<"$raw") || line=
    if [[ -n $line ]]; then printf '%s\n' "$line"; fi
  done
}

# Stale web records from `conductor dev processes --json`, one per line:
# pid, exe, cwd, reason separated by $fs. Returns 1 when the command or its JSON fails.
stale_web_records() {
  local json
  json=$(conductor dev processes --json 2>/dev/null) || return 1
  jq -r --arg fs "$fs" \
    '.[] | select(.kind == "web" and .stale) | [(.pid | tostring), .exe, (.cwd // ""), (.reason // "")] | join($fs)' \
    <<<"$json" 2>/dev/null
}

# PIDs of every registered web server, as a JSON array ("[]" when it can't be read).
web_pids_json() {
  local out
  out=$(conductor dev processes --json 2>/dev/null | jq -c '[.[] | select(.kind == "web") | .pid]' 2>/dev/null) || out=
  printf '%s' "${out:-[]}"
}

# restart_web PID EXE CWD: stop the stale conductor-web PID and start EXE again with the same
# arguments and conductor-web variables, in its tmux pane (w_pane_id/w_target from
# web_location) when it has one, detached with a log otherwise. Problems become leftovers.
restart_web() {
  local pid=$1 exe=$2 cwd=$3 cmd rest line e a i new before
  local envs=() args=()
  cmd=$(ps -ww -o command= -p "$pid" 2>/dev/null) || cmd=
  if [[ -z $cmd ]]; then
    echo "conductor-web pid $pid is no longer running; nothing to restart"
    return 0
  fi
  if [[ $cmd == "$exe" || $cmd == "$exe "* ]]; then
    rest=${cmd#"$exe"}
  else
    # The registry's PID may have been recycled: never signal a process that isn't conductor-web.
    echo "warning: pid $pid is not running $exe (command: $cmd); not stopping it"
    leftover "conductor-web pid $pid ($w_where) was not signalled because its command is not $exe; check conductor dev processes"
    return 0
  fi
  read -r -a args <<<"$rest" || true
  while IFS= read -r line; do
    if [[ -n $line ]]; then envs+=("$line"); fi
  done <<<"$(web_env "$pid")"
  if [[ ${#envs[@]} -eq 0 ]]; then
    echo "  no CONDUCTOR_HOST/PORT/HOME or RUST_LOG read from its environment; relaunching without them"
  fi
  before=$(web_pids_json)

  echo "stopping conductor-web pid $pid (SIGTERM)"
  if ! kill -TERM "$pid" 2>/dev/null; then
    echo "warning: could not signal conductor-web pid $pid"
    leftover "restart conductor-web pid $pid ($w_where): kill $pid, then run $exe"
    return 0
  fi
  for ((i = 0; i < web_wait; i++)); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 1
  done
  if kill -0 "$pid" 2>/dev/null; then
    echo "warning: conductor-web pid $pid is still running ${web_wait}s after SIGTERM; not relaunching"
    leftover "conductor-web pid $pid ($w_where) did not stop on SIGTERM; stop it, then run $exe"
    return 0
  fi

  local where
  if [[ -n $w_pane_id ]] && command -v tmux >/dev/null; then
    local cmdline=
    for e in ${envs[@]+"${envs[@]}"}; do cmdline+="${e%%=*}=$(shq "${e#*=}") "; done
    cmdline+=$(shq "$exe")
    for a in ${args[@]+"${args[@]}"}; do cmdline+=" $(shq "$a")"; done
    if tmux display -p -t "$w_pane_id" '#{pane_id}' >/dev/null 2>&1; then
      if ! tmux send-keys -t "$w_pane_id" "$cmdline" Enter; then
        echo "warning: could not send the relaunch command to tmux pane $w_target"
        leftover "conductor-web pid $pid was stopped but not relaunched; run in a terminal: $cmdline"
        return 0
      fi
      where="in tmux pane $w_target"
    else
      # The server was the pane's own command, so the pane closed with it.
      local session=${w_target%%:*} win
      if win=$(tmux new-window -d -P -F '#{session_name}:#{window_index}.#{pane_index}' \
        -t "$session:" -c "${cwd:-$HOME}" "$cmdline" 2>/dev/null); then
        where="in new tmux window $win (pane $w_target closed with the old server)"
      else
        echo "warning: tmux pane $w_target closed and a new window failed"
        leftover "conductor-web pid $pid was stopped but not relaunched; run in a terminal: $cmdline"
        return 0
      fi
    fi
  else
    if ! mkdir -p "$(dirname "$web_log")"; then
      echo "warning: could not create the log directory for $web_log"
      leftover "conductor-web pid $pid was stopped but not relaunched; run: $exe ${args[*]-}"
      return 0
    fi
    (cd "${cwd:-$HOME}" 2>/dev/null || cd "$HOME"
      env ${envs[@]+"${envs[@]}"} nohup "$exe" ${args[@]+"${args[@]}"} >>"$web_log" 2>&1 </dev/null &)
    where="detached, log $web_log"
  fi

  new=
  for ((i = 0; i < web_wait; i++)); do
    new=$(conductor dev processes --json 2>/dev/null | jq -r --argjson before "$before" \
      '[.[] | select(.kind == "web" and (.stale | not)) | .pid as $p | select(($before | index($p)) == null) | .pid] | first // empty' \
      2>/dev/null) || new=
    [[ -z $new ]] || break
    sleep 1
  done
  if [[ -n $new ]]; then
    echo "conductor-web restarted: pid $new $where"
  else
    echo "warning: no new conductor-web registered within ${web_wait}s ($where)"
    leftover "conductor-web was relaunched $where but did not register; check it (conductor dev processes)"
  fi
}

# Step 4's check after the web install: report each stale conductor-web and restart it.
restart_stale_web() {
  local records pid exe cwd reason active= active_read=0 hint
  if ! records=$(stale_web_records); then
    echo "warning: could not list conductor processes (conductor dev processes --json)"
    leftover "check for a stale conductor-web: conductor dev processes"
    return 0
  fi
  if [[ -z $records ]]; then
    echo "no running conductor-web predates the install"
    return 0
  fi
  while IFS=$fs read -r -u 3 pid exe cwd reason; do
    [[ -n $pid ]] || continue
    web_location "$pid"
    echo "conductor-web pid $pid ($w_where) runs a build that predates the install: $reason"
    if [[ -n $w_target ]] && [[ -n $w_pane_id ]]; then
      hint="restart it: kill $pid, then run $exe in tmux pane $w_target"
    elif [[ -n $w_tty ]]; then
      hint="restart it: kill $pid, then run $exe in tty $w_tty"
    else
      hint="restart it: kill $pid, then run $exe"
    fi
    if [[ $(canon_path "$exe") != "$installed_web" ]]; then
      echo "  it runs $exe, not the installed $installed_web; restarting it would not pick up the install"
      leftover "conductor-web pid $pid ($w_where) runs $exe, not $installed_web; rebuild or restart it by hand"
      continue
    fi
    if [[ $restart_web == 0 ]]; then
      echo "  --no-restart-web: $hint"
      leftover "conductor-web pid $pid ($w_where) predates the install; $hint"
      continue
    fi
    if [[ $active_read == 0 ]]; then
      active=$(conductor workflow active 2>/dev/null) || active="could not list active workflow runs (conductor workflow active failed)"
      active_read=1
    fi
    if ! grep -qxF "No active workflow runs." <<<"$active"; then
      echo "  not restarting it: conductor-web runs workflows in its own process, and runs are active:"
      printf '%s\n' "$active" | sed 's/^/    /'
      leftover "restart conductor-web pid $pid ($w_where) once the active workflow runs finish; $hint"
      continue
    fi
    restart_web "$pid" "$exe" "$cwd"
  done 3<<<"$records"
}

# Dry run of the above: what it would restart now, killing and launching nothing.
dry_run_stale_web() {
  local json records pid exe cwd reason
  if ! command -v conductor >/dev/null || ! json=$(conductor dev processes --json 2>/dev/null) \
    || ! records=$(jq -r --arg fs "$fs" \
      '.[] | select(.kind == "web") | [(.pid | tostring), .exe, (.cwd // ""), (.reason // "")] | join($fs)' \
      <<<"$json" 2>/dev/null); then
    echo "[dry-run] would check for a stale conductor-web after the install"
    return 0
  fi
  if [[ -z $records ]]; then
    echo "no conductor-web is running"
    return 0
  fi
  while IFS=$fs read -r -u 3 pid exe cwd reason; do
    [[ -n $pid ]] || continue
    web_location "$pid"
    if [[ $(canon_path "$exe") != "$installed_web" ]]; then
      echo "[dry-run] conductor-web pid $pid ($w_where) runs $exe, not the installed binary; would only report it"
    elif [[ $restart_web == 0 ]]; then
      echo "[dry-run] conductor-web pid $pid ($w_where) would predate the install; --no-restart-web: would print a restart hint"
    elif [[ -n $w_pane_id ]]; then
      echo "[dry-run] would restart conductor-web pid $pid in tmux pane $w_target (unless workflow runs are active)"
    else
      echo "[dry-run] would restart conductor-web pid $pid detached, log $web_log (unless workflow runs are active)"
    fi
  done 3<<<"$records"
}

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

if [[ $(tag_sha) == "$sha" ]] && gh release view "$tag" --repo "$repo" >/dev/null 2>&1; then
  echo "already released: tag and GitHub release exist"
else
  run_id=
  for _ in $(seq 1 30); do
    run_id=$(gh run list --repo "$repo" --workflow release.yml --limit 30 \
      --json databaseId,headSha,createdAt \
      | jq -r --arg sha "$sha" '[.[] | select(.headSha == $sha)] | sort_by(.createdAt) | last | .databaseId // empty')
    [[ -n $run_id ]] && break
    echo "waiting for the Release workflow run on ${sha:0:8}..."
    sleep 10
  done
  [[ -n $run_id ]] || die "no Release workflow run for $sha; see https://github.com/$repo/actions/workflows/release.yml"
  if ! gh run watch "$run_id" --repo "$repo" --exit-status; then
    die "Release workflow run $run_id failed; see: gh run view $run_id --repo $repo --log-failed"
  fi
  git fetch --prune --tags origin
  found=$(tag_sha)
  [[ -n $found ]] || die "tag $tag not found on origin after the Release workflow finished"
  [[ $found == "$sha" ]] || die "tag $tag points at $found, not the release commit $sha"
fi
url=$(gh release view "$tag" --repo "$repo" --json url -q .url) || die "no GitHub release $tag"
echo "tag $tag -> ${sha:0:8}; release: $url"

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
    echo "[dry-run] would close milestone $v (#$ms_num)"
  else
    gh api -X PATCH "repos/$repo/milestones/$ms_num" -f state=closed >/dev/null
    echo "closed milestone $v"
  fi
fi

# --- 3. Other open release branches ----------------------------------------
say "Step 3: other open release branches"
main_sha=$(git rev-parse origin/main)
found_any=0
for b in $(git for-each-ref --format='%(refname:strip=4)' 'refs/remotes/origin/release/*'); do
  [[ $b != "$v" ]] || continue
  [[ $(printf '%s\n%s\n' "$v" "$b" | sort -V | tail -n1) == "$b" ]] || continue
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
say "Step 4: install the CLI and web, update the plugin"
plugin_cmds="claude plugin marketplace update $marketplace && claude plugin update $plugin"
if [[ $dry == 1 ]]; then
  echo "[dry-run] would run: ./install-cli.sh"
  echo "[dry-run] would run: ./install-web.sh"
  dry_run_stale_web
  if [[ $base_ok == 1 ]]; then
    echo "[dry-run] would run: conductor pipeline fetch $v"
  else
    echo "[dry-run] would skip conductor pipeline fetch $v (release assets missing)"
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
  ./install-cli.sh
  if [[ ! -x ./install-web.sh ]]; then
    echo "warning: no ./install-web.sh in this checkout; conductor-web not installed"
    leftover "install conductor-web: build conductor-web/frontend with bun, then cargo install --path conductor-web --locked --force"
  elif ./install-web.sh; then
    restart_stale_web
  else
    echo "warning: ./install-web.sh failed; conductor-web not installed"
    leftover "install conductor-web: ./install-web.sh (needs bun)"
  fi
  if [[ $base_ok == 0 ]]; then
    echo "skipping conductor pipeline fetch $v: the release assets are missing"
  elif ! conductor pipeline fetch "$v"; then
    echo "warning: conductor pipeline fetch $v failed"
    leftover "fetch the pipeline base: conductor pipeline fetch $v"
  fi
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
echo "  restart Claude Code (loads the updated plugin), or run /mcp to reconnect the conductor MCP server"
if [[ -n $leftovers ]]; then
  echo
  echo "Left over from this run:"
  printf '%s' "$leftovers" | sed 's/^/  - /'
  exit 1
fi

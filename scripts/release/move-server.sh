#!/usr/bin/env bash
# Move a machine from conductor-web (conductor 0.42 and older) to `conductor server run`.
# finish.sh and upgrade-remote.sh run it on the machine being upgraded, from the release's checkout.
#
# Usage:
#   scripts/release/move-server.sh check
#       Exit 1, naming the file and line, when the config file
#       (${CONDUCTOR_HOME:-~/.conductor}/config.toml) has a [web] section with settings: the new
#       conductor refuses it. An empty section, or only [web.push], loads and passes. Run it
#       before the upgrade stops anything. Renaming the section first is safe, since 0.42 ignores
#       [server].
#   scripts/release/move-server.sh plist <label>
#       Make the launchd job in ~/Library/LaunchAgents/<label>.plist run `conductor server run`,
#       and load it again. When its program is conductor-web, that becomes the installed
#       conductor with `server run` and the job's old arguments; CONDUCTOR_WEB_TOKEN in its
#       environment becomes CONDUCTOR_SERVER_TOKEN. The old file is kept beside it as
#       <label>.plist.bak (.bak.1, ... when that exists). Prints `moved` when it loaded and
#       started the job again, or `unchanged` when there was nothing to do; notes go to stderr.
#       A job that runs conductor-web through a shell or a wrapper script fails with the file to
#       change by hand, and nothing is touched.
#
# launchd takes a moment to let go of the old job, so loading it is tried up to 10 times,
# MOVE_SERVER_RETRY_SECS (default 2) apart. `plist` needs python3. bash 3.2 compatible.
set -euo pipefail

usage() {
  echo "usage: $0 check | plist <launchd-label>" >&2
  exit 2
}
die() { echo "error: $*" >&2; exit 1; }
note() { echo "$*" >&2; }

# old_section_line FILE — the line where a [web] section with settings starts; empty when there
# is none. The same rule as refuse_old_server_section in conductor-core/src/config.rs.
old_section_line() {
  awk '
    # What follows the key NAME, bare or quoted, at the start of TEXT; "" for another key.
    function after(text, name,   i, q, k, rest) {
      sub(/^[ \t]+/, "", text)
      for (i = 1; i <= 3; i++) {
        q = substr("\"\047", i, 1)
        k = q name q
        if (substr(text, 1, length(k)) != k) continue
        rest = substr(text, length(k) + 1)
        sub(/^[ \t]+/, "", rest)
        if (index(".]=", substr(rest, 1, 1)) && rest != "") return rest
      }
      return ""
    }
    function found(n) { if (!line) line = n }
    line { next }
    multi != "" { if (index($0, multi)) multi = ""; next }
    { text = $0; sub(/^[ \t]+/, "", text) }
    text == "" || text ~ /^#/ { next }
    text ~ /^\[/ {
      in_table = 1
      header = 0
      sub(/^\[+/, "", text)
      rest = after(text, "web")
      if (rest ~ /^\]/) header = FNR
      else if (rest ~ /^\./ && after(substr(rest, 2), "push") == "") found(FNR)
      next
    }
    header && after(text, "push") == "" { found(header) }
    !in_table {
      rest = after(text, "web")
      if (rest ~ /^\./) { if (after(substr(rest, 2), "push") == "") found(FNR) }
      else if (rest ~ /^=/ && rest !~ /^=[ \t]*[{][ \t]*[}]/) found(FNR)
    }
    {
      copy = $0
      if (gsub(/"""/, "", copy) % 2) multi = "\"\"\""
      else if (gsub(/\047\047\047/, "", copy) % 2) multi = "\047\047\047"
    }
    END { if (line) print line }
  ' "$1"
}

check() {
  local config="${CONDUCTOR_HOME:-$HOME/.conductor}/config.toml" line
  [[ -f $config ]] || return 0
  line=$(old_section_line "$config")
  [[ -z $line ]] || die "$config:$line: the [web] section is now [server]; rename it on line $line (or move its settings, when there is a [server] section too), then run this again. Conductor 0.42 ignores [server], so this is safe before the upgrade"
}

# rewrite_plist FILE CONDUCTOR — print `moved` when FILE was rewritten, `unchanged` when it has
# nothing old. Fails, with the reason on stderr and FILE as it was, when it can't tell how.
rewrite_plist() {
  python3 -I - "$1" "$2" <<'PYEOF'
import os
import plistlib
import shutil
import sys

path, conductor = sys.argv[1:3]
OLD, OLD_ENV, NEW_ENV = "conductor-web", "CONDUCTOR_WEB_TOKEN", "CONDUCTOR_SERVER_TOKEN"


def fail(reason):
    sys.exit(f"error: {path}: {reason}")


try:
    with open(path, "rb") as f:
        raw = f.read()
    job = plistlib.loads(raw)
    args = [str(a) for a in job.get("ProgramArguments") or []]
except Exception as e:  # any unreadable or odd plist
    fail(f"can't read it: {e}")

# launchd runs Program when it is set, with ProgramArguments as its argv.
program = str(job.get("Program") or (args[0] if args else ""))
changed = False
if os.path.basename(program) == OLD:
    job.pop("Program", None)
    job["ProgramArguments"] = [conductor, "server", "run"] + args[1:]
    changed = True
else:
    by_hand = "make it run `conductor server run` by hand, then load the job again"
    for word in [program] + args:
        if OLD in word or OLD_ENV in word:
            fail(f"it runs conductor-web through another command ({word}); {by_hand}")
        try:
            with open(word, "rb") as f:
                script = f.read(65536)
        except (OSError, ValueError):
            continue
        if script.startswith(b"#!") and (OLD.encode() in script or OLD_ENV.encode() in script):
            fail(f"it runs conductor-web through the script {word}; {by_hand}")

env = job.get("EnvironmentVariables")
if isinstance(env, dict) and OLD_ENV in env:
    token = env.pop(OLD_ENV)
    env.setdefault(NEW_ENV, token)
    changed = True

if not changed:
    print("unchanged")
    sys.exit(0)

backup, n = path + ".bak", 0
while os.path.lexists(backup):
    n += 1
    backup = f"{path}.bak.{n}"
new = path + ".new"
try:
    shutil.copy2(path, backup)
    # copy2 first, so the new file has the old one's mode: it may hold a token.
    shutil.copy2(path, new)
    fmt = plistlib.FMT_BINARY if raw.startswith(b"bplist") else plistlib.FMT_XML
    with open(new, "wb") as f:
        plistlib.dump(job, f, fmt=fmt, sort_keys=False)
    os.replace(new, path)
except Exception as e:
    fail(f"can't rewrite it: {e}")
print(f"rewrote {path}; the old one is {backup}", file=sys.stderr)
print("moved")
PYEOF
}

plist() {
  local label=$1 file="$HOME/Library/LaunchAgents/$1.plist" target conductor state err tries=0
  target="gui/$(id -u)"
  if [[ ! -f $file ]]; then
    note "no $file; nothing to change"
    echo unchanged
    return 0
  fi
  command -v python3 >/dev/null || die "python3 not found on PATH; it is needed to read $file"
  conductor="${CARGO_HOME:-$HOME/.cargo}/bin/conductor"
  [[ -x $conductor ]] || die "no installed conductor at $conductor; run ./install-cli.sh first"
  state=$(rewrite_plist "$file" "$conductor") || exit 1
  # An earlier run may have rewritten the file and failed to load it.
  if [[ $state == unchanged ]] && launchctl print "$target/$label" >/dev/null 2>&1; then
    note "$file runs no conductor-web; restart the job with: launchctl kickstart -k $target/$label"
    echo unchanged
    return 0
  fi
  # Fails when the job isn't loaded, which is fine.
  launchctl bootout "$target/$label" >/dev/null 2>&1 || true
  until err=$(launchctl bootstrap "$target" "$file" 2>&1); do
    tries=$((tries + 1))
    [[ $tries -lt 10 ]] || die "launchctl bootstrap $target $file failed: ${err:-no message}. The server is not running; load it with that command"
    sleep "${MOVE_SERVER_RETRY_SECS:-2}"
  done
  # Loading starts only a job with RunAtLoad or KeepAlive; one that runs already is left alone.
  launchctl kickstart "$target/$label" >/dev/null 2>&1 || true
  note "loaded $label again"
  echo moved
}

case ${1:-} in
  check) [[ $# -eq 1 ]] || usage; check ;;
  plist) [[ $# -eq 2 && -n $2 && $2 != */* ]] || usage; plist "$2" ;;
  *) usage ;;
esac

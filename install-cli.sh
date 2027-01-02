#!/bin/sh
# Install the conductor CLI from this checkout into ~/.cargo/bin.
#
# That binary is also the conductor MCP server (`conductor mcp serve`) and the
# API server (`conductor server run`), so run this after pulling, then restart a
# running API server (`conductor dev processes` flags it as STALE). An MCP server
# from 0.52.1 on switches to the new build by itself; an older one needs
# /mcp reconnect conductor in Claude Code once.
# It works even when the installed binary is too old to have
# `conductor dev reinstall`.
#
# When conductor-web, the separate server binary of 0.42 and older, is installed,
# this uninstalls it, so that an outdated server can't be started by mistake. So it
# does conductor-tui: the TUI was removed in 0.56.0, and an old one can't open the
# new database. A conductor-tui in cargo's bin folder that cargo doesn't list is removed.
#
# With --root DIR it only builds: the same `cargo install`, with `--root DIR`, puts the
# new conductor in DIR/bin and replaces nothing installed (no uninstall, no reconnect).
# scripts/release/finish.sh builds this way before it holds the queue, to try the new
# build's migration on a copy of the database; the install after it runs the same
# command on the same CARGO_TARGET_DIR, which finds the build fresh and compiles nothing.
#
# Usage: ./install-cli.sh [--root DIR]
set -e

root=
while [ "$#" -gt 0 ]; do
  case $1 in
    --web)
      echo "error: --web was removed: the CLI install covers the server (conductor server run); run $0 without it" >&2
      exit 2 ;;
    --root)
      [ "$#" -ge 2 ] && [ -n "$2" ] || { echo "usage: $0 [--root DIR]" >&2; exit 2; }
      root=$2
      shift ;;
    *) echo "usage: $0 [--root DIR]" >&2; exit 2 ;;
  esac
  shift
done

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
# Same target dir as build.sh, so the install reuses its build cache.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.conductor/cargo-target}"

if [ -n "$root" ]; then
  echo "==> Building conductor CLI from $REPO_ROOT into $root (nothing installed is replaced)..."
  cd "$REPO_ROOT"
  cargo install --path conductor-cli --locked --force --root "$root"
  echo "==> Built: $("$root/bin/conductor" --version)"
  exit 0
fi

echo "==> Installing conductor CLI (with the MCP and API servers) from $REPO_ROOT..."
cd "$REPO_ROOT"
cargo install --path conductor-cli --locked --force

echo "==> Installed: $("${CARGO_HOME:-$HOME/.cargo}/bin/conductor" --version)"

installed=$(cargo install --list)
if printf '%s\n' "$installed" | grep '^conductor-web v' >/dev/null; then
  echo "==> Uninstalling conductor-web: the server is now \`conductor server run\`..."
  cargo uninstall conductor-web
fi
tui="${CARGO_HOME:-$HOME/.cargo}/bin/conductor-tui"
if printf '%s\n' "$installed" | grep '^conductor-tui v' >/dev/null; then
  echo "==> Uninstalling conductor-tui: the TUI was removed in 0.56.0, and an old one can't open the new database..."
  cargo uninstall conductor-tui
elif [ -f "$tui" ] || [ -L "$tui" ]; then
  echo "==> Removing $tui: the TUI was removed in 0.56.0, and an old one can't open the new database..."
  rm -f "$tui"
fi

echo "==> A conductor MCP server from 0.52.1 on switches to it by itself; reconnect an older one (/mcp reconnect conductor in Claude Code)."

#!/bin/sh
# Install the conductor CLI from this checkout into ~/.cargo/bin.
#
# That binary is also the conductor MCP server (`conductor mcp serve`) and the
# API server (`conductor server run`), so run this after pulling, then reconnect
# the MCP server (/mcp in Claude Code) and restart a running API server
# (`conductor dev processes` flags it as STALE).
# It works even when the installed binary is too old to have
# `conductor dev reinstall`.
#
# When conductor-web, the separate server binary of 0.42 and older, is installed,
# this uninstalls it, so that an outdated server can't be started by mistake.
#
# Usage: ./install-cli.sh
set -e

for arg in "$@"; do
  case $arg in
    --web)
      echo "error: --web was removed: the CLI install covers the server (conductor server run); run $0 without it" >&2
      exit 2 ;;
    *) echo "usage: $0" >&2; exit 2 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
# Same target dir as build.sh, so the install reuses its build cache.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.conductor/cargo-target}"

echo "==> Installing conductor CLI (with the MCP and API servers) from $REPO_ROOT..."
cd "$REPO_ROOT"
cargo install --path conductor-cli --locked --force

echo "==> Installed: $("${CARGO_HOME:-$HOME/.cargo}/bin/conductor" --version)"

installed=$(cargo install --list)
if printf '%s\n' "$installed" | grep '^conductor-web v' >/dev/null; then
  echo "==> Uninstalling conductor-web: the server is now \`conductor server run\`..."
  cargo uninstall conductor-web
fi

echo "==> Reconnect the conductor MCP server (/mcp in Claude Code) to use it."

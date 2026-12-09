#!/bin/sh
# Install the conductor CLI from this checkout into ~/.cargo/bin.
#
# That binary is also the conductor MCP server (`conductor mcp serve`), so run
# this after pulling, then reconnect the MCP server (/mcp in Claude Code).
# It works even when the installed binary is too old to have
# `conductor dev reinstall`.
#
# Usage: ./install-cli.sh [--web]
#   --web  also build the frontend and install conductor-web (./install-web.sh, needs bun)
set -e

web=0
for arg in "$@"; do
  case $arg in
    --web) web=1 ;;
    *) echo "usage: $0 [--web]" >&2; exit 2 ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
# Same target dir as build.sh, so the install reuses its build cache.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.conductor/cargo-target}"

echo "==> Installing conductor CLI (and MCP server) from $REPO_ROOT..."
cd "$REPO_ROOT"
cargo install --path conductor-cli --locked --force

echo "==> Installed: $("${CARGO_HOME:-$HOME/.cargo}/bin/conductor" --version)"
echo "==> Reconnect the conductor MCP server (/mcp in Claude Code) to use it."

if [ "$web" = 1 ]; then
  "$REPO_ROOT/install-web.sh"
fi

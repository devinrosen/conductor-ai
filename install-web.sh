#!/bin/sh
# Install the conductor-web API server from this checkout into ~/.cargo/bin.
#
# `./install-cli.sh --web` runs this after the CLI install, and
# scripts/release/finish.sh runs it after ./install-cli.sh. A running conductor-web keeps
# the old build until it is restarted (`conductor dev processes` flags it as STALE).
set -e

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
# Same target dir as build.sh and install-cli.sh, so the install reuses their build cache.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.conductor/cargo-target}"

echo "==> Installing conductor-web from $REPO_ROOT..."
cd "$REPO_ROOT"
cargo install --path conductor-web --bin conductor-web --locked --force

# conductor-web has no --version flag: running it starts the server.
echo "==> Installed: ${CARGO_HOME:-$HOME/.cargo}/bin/conductor-web"

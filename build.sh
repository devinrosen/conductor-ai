#!/bin/sh
# Build script: build frontend then Rust workspace.
# Run this after pulling main or setting up a new worktree.

set -e

REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.conductor/cargo-target}"

echo "==> Building frontend..."
cd "$REPO_ROOT/conductor-web/frontend"
bun install
bun run build

# Delete debug/ build units untouched for 14 days from the shared target dir (#3685). It
# skips while a cargo build holds the dir's lock, and a failed prune never fails the build.
# CONDUCTOR_CARGO_PRUNE_DAYS=N tunes the age; 0 turns it off.
"$REPO_ROOT/scripts/prune-cargo-target.sh" || echo "warning: cargo-target prune failed; continuing"

echo "==> Building Rust workspace..."
cd "$REPO_ROOT"
cargo build --workspace

echo "==> Done."

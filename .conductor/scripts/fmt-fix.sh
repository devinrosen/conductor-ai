#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)"

# Runs `cargo fmt --all` and commits only what rustfmt changed.
#
# Command mode (#3625): when .conductor/verify.toml has a [commands] table, runs each
# `fix` command (bash -c, from the repo root) instead and commits the tracked files they
# changed as "style: format". Without `fix` it formats nothing. A config error fails the
# step (exit 0 under FMT_FIX_ALLOW_FAILURE, leaving verify to report it).
#
# Every step that runs before this script (implement, implement-ticket,
# address-reviews, lint-fix-impl) commits its own work. Uncommitted changes to
# tracked files here mean that step didn't finish, so fail and name the files
# rather than commit them under a formatting message (#3178).
#
# Untracked files only produce a warning: build and test steps can leave
# artifacts that aren't gitignored, and they must not abort an otherwise clean
# run. They are never committed (git add -u below skips them).
#
# Lockfiles are the exception (#3185). Implement agents don't run cargo or bun,
# so when a change adds a dependency, the lockfile is first rewritten by a later
# build or verify step. Those changes are committed on their own as
# "chore(deps): update lockfiles" instead of failing the step.
#
# FMT_FIX_ALLOW_FAILURE=1: used before verify. If rustfmt (or a fix command) can't
# format the code (usually a parse error), leave it for verify to report instead of
# failing the run. It does not relax the tracked-changes check.

LOCKFILES=(Cargo.lock conductor-web/frontend/bun.lock)
lock_excludes=()
for f in "${LOCKFILES[@]}"; do
  lock_excludes+=(":(exclude)${f}")
done

tracked=$(git status --porcelain --untracked-files=no -- . "${lock_excludes[@]}")
if [ -n "${tracked}" ]; then
  {
    echo "fmt-fix: tracked files have uncommitted changes before formatting ran:"
    echo "${tracked}" | sed 's/^/  /'
    echo "The previous step should have committed these, so it probably ended early."
    echo "Nothing was committed. Resume the run from that step, or commit or discard"
    echo "the changes, then resume from this one."
  } >&2
  exit 1
fi

changed_locks=()
for f in "${LOCKFILES[@]}"; do
  # Assigned first so a git failure aborts under set -e instead of reading as "unchanged".
  lock_status=$(git status --porcelain --untracked-files=no -- "${f}")
  if [ -n "${lock_status}" ]; then
    changed_locks+=("${f}")
  fi
done
if [ "${#changed_locks[@]}" -gt 0 ]; then
  git add -- "${changed_locks[@]}"
  git commit -q -m "chore(deps): update lockfiles" -- "${changed_locks[@]}" >&2
  echo "fmt-fix: committed lockfile updates: ${changed_locks[*]}" >&2
fi

untracked=$(git ls-files --others --exclude-standard)
if [ -n "${untracked}" ]; then
  {
    echo "fmt-fix: warning: untracked files (not committed):"
    echo "${untracked}" | sed 's/^/  /'
    echo "If the previous step created these as part of its change, it didn't commit them."
  } >&2
fi

# Loaded after the tracked-changes check, so FMT_FIX_ALLOW_FAILURE never skips it.
if ! vc_load; then
  echo "fmt-fix: ${VC_ERROR}" >&2
  if [ -n "${FMT_FIX_ALLOW_FAILURE:-}" ]; then
    echo "fmt-fix: the verify config is invalid; leaving it to verify" >&2
    exit 0
  fi
  exit 1
fi

if vc_command_mode; then
  if [ -z "${VC_CMD_FIX}" ]; then
    echo "fmt-fix: no fix commands in verify.toml [commands]; nothing to format" >&2
    exit 0
  fi
  while IFS= read -r cmd; do
    [ -n "${cmd}" ] || continue
    if ! bash -c "${cmd}" < /dev/null >&2; then
      if [ -n "${FMT_FIX_ALLOW_FAILURE:-}" ]; then
        echo "fmt-fix: \`${cmd}\` failed; leaving it to verify" >&2
        exit 0
      fi
      echo "fmt-fix: \`${cmd}\` failed" >&2
      exit 1
    fi
  done <<< "${VC_CMD_FIX}"
  subject="style: format"
else
  if ! cargo fmt --all; then
    if [ -n "${FMT_FIX_ALLOW_FAILURE:-}" ]; then
      echo "cargo fmt failed (likely a parse error); leaving it to verify" >&2
      exit 0
    fi
    exit 1
  fi
  subject="style: cargo fmt"
fi

# The tree was clean before formatting ran, so every change is the formatter's. Stage
# only tracked files: untracked ones (listed in the warning above) are never committed.
if ! git diff --quiet; then
  git add -u
  git commit -m "${subject}"
fi

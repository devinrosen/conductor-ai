#!/usr/bin/env bash
# release-bump.sh — conductor-ai's hook-release-version (#3842): the `release: X.Y.Z` commit,
# made by scripts/release/bump.sh in the worktree; release's push-release pushes it.
#
# Idempotent: when HEAD's subject is already `release: X.Y.Z` (a resume, or a second run after the
# commit was pushed), nothing happens. bump.sh raises min_conductor itself when base.toml asks
# for it. Its refusals (a min_conductor above the version, files already at the version after a
# late change, a [patch] or a git dependency without a tag or rev) stop the run with its message.
# With DRY_RUN it runs `bump.sh --no-commit`, then restores the files. Not in the pipeline base.
#
# Env: VERSION, DRY_RUN.
set -uo pipefail

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
VERSION=$(clean VERSION)
DRY_RUN=$(clean DRY_RUN)
[[ "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "release: no valid version (got '${VERSION}')" >&2; exit 1; }

emit() { # CONTEXT
  jq -n --arg c "$1" '{markers: [], context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

ROOT=$(git rev-parse --show-toplevel) || { echo "release: not in a git worktree" >&2; exit 1; }
cd "${ROOT}" || exit 1
SUBJECT="release: ${VERSION}"
if [ "$(git log -1 --format=%s)" = "${SUBJECT}" ]; then
  emit "The version commit '${SUBJECT}' is already HEAD ($(git rev-parse --short HEAD)); nothing to do."
  exit 0
fi

# restore_files — put back the files bump.sh edits. Returns non-zero, with git's message on
# stderr, when git can't (a lock, an unknown path), so a dry run never claims a restore it didn't do.
restore_files() {
  local err
  err=$(git checkout -- Cargo.toml Cargo.lock plugin/.claude-plugin/plugin.json pipeline/base.toml 2>&1) \
    || { printf 'release: could not restore the version files: %s\n' "${err}" >&2; return 1; }
}

ARGS=("${VERSION}")
[ "${DRY_RUN}" != "true" ] || ARGS=(--no-commit "${VERSION}")
OUT=$(bash scripts/release/bump.sh "${ARGS[@]}" 2>&1)
RC=$?
printf '%s\n' "${OUT}" >&2
if [ "${RC}" -ne 0 ]; then
  [ "${DRY_RUN}" != "true" ] || restore_files || true
  WHY=$(printf '%s\n' "${OUT}" | grep -iE '^error' | head -n 3 | tr '\n' ' ')
  [ -n "${WHY}" ] || WHY=$(printf '%s\n' "${OUT}" | sed '/^[[:space:]]*$/d' | tail -n 3 | tr '\n' ' ')
  printf 'FLOW_STOP: release: scripts/release/bump.sh %s refused: %s\n' "${VERSION}" "${WHY}" >&2
  exit 1
fi
if [ "${DRY_RUN}" = "true" ]; then
  restore_files || exit 1
  emit "[dry run] bump.sh --no-commit ${VERSION} passed; the files were restored and nothing was committed."
  exit 0
fi
[ "$(git log -1 --format=%s)" = "${SUBJECT}" ] \
  || { echo "release: bump.sh exited 0 but HEAD is not '${SUBJECT}'" >&2; exit 1; }
emit "Made the version commit '${SUBJECT}' ($(git rev-parse --short HEAD))."

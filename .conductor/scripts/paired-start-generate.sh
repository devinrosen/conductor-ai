#!/usr/bin/env bash
# paired-start-generate.sh — `paired-start`'s sixth step (#4389): regenerates docs/api/ and
# docs/cli/ with the library's branch (`cargo run --bin gen-api-docs` and `gen-cli-docs`, with a
# scratch CONDUCTOR_HOME and CONDUCTOR_DB_PATH unset), and commits them when they changed. A
# resume with nothing changed commits nothing. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run), PAIRED_CARGO
#      (default cargo).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
CARGO=$(paired_clean PAIRED_CARGO)
[ -n "${CARGO}" ] || CARGO=cargo

if paired_dry_run; then
  paired_emit "[dry run] docs/api and docs/cli were not regenerated."
  exit 0
fi
ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
LOG="$(git rev-parse --absolute-git-dir)/paired-start-generate.log"
HOME_DIR=$(mktemp -d "${TMPDIR:-/tmp}/paired_start_home.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -rf "${HOME_DIR}"' EXIT
: > "${LOG}" || paired_fail "could not write ${LOG}"

[ -z "$(git status --porcelain -- docs/api docs/cli)" ] \
  || paired_refuse "docs/api or docs/cli has uncommitted changes; commit or discard them and resume"
for bin in gen-api-docs gen-cli-docs; do
  echo "== ${CARGO} run --locked --bin ${bin}" >> "${LOG}"
  env -u CONDUCTOR_DB_PATH -u DRY_RUN CONDUCTOR_HOME="${HOME_DIR}" "${CARGO}" run --locked --bin "${bin}" \
    >> "${LOG}" 2>&1 < /dev/null \
    || paired_fail "cargo run --bin ${bin} failed: $(paired_flat "$(grep -m 1 '^error' "${LOG}" || tail -n 1 "${LOG}")"); the log is ${LOG}"
done
if [ -z "$(git status --porcelain -- docs/api docs/cli)" ]; then
  paired_emit "docs/api and docs/cli are unchanged with ${LIBRARY}'s release/${LIBRARY_VERSION}."
  exit 0
fi
CHANGED=$(git status --porcelain -- docs/api docs/cli | awk '{ print $NF }')
git add -A -- docs/api docs/cli \
  && git commit --quiet -m "docs: regenerate the API and CLI reference for ${LIBRARY}'s release/${LIBRARY_VERSION}" >&2 \
  || paired_fail "could not commit docs/api and docs/cli"
paired_emit "Regenerated with ${LIBRARY}'s release/${LIBRARY_VERSION} and committed: $(paired_join ', ' "${CHANGED}")."

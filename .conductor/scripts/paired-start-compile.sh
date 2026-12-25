#!/usr/bin/env bash
# paired-start-compile.sh — `paired-start`'s fourth step (#4389): whether the workspace compiles,
# tests included, on the library's branch. It runs
#   cargo clippy --workspace --all-targets --locked -- -D warnings
# with CONDUCTOR_HOME set to a scratch folder and CONDUCTOR_DB_PATH unset, so nothing a build
# script or proc macro opens is the real home. It runs no tests: the PR's CI does. --all-targets
# builds the tests too, so changed library types show up in one round, not the library first and
# the tests after.
#
# A pass records HEAD and the working tree it passed on, and a resume on the same ones skips the
# build. On a failure outside a dry run it emits the marker compile_failed and writes the brief the
# paired-start-fix-build agent reads: the errors, the library's changelog fragments on its branch
# (they are removed at a release, so they are everything since the last one) and the blocked-by
# links. The agent has PAIRED_FIX_ROUNDS rounds (default 3): the failure after the last one
# refuses, for a person, and so does a failure in a dry run. The failures are counted in
# paired-start-compile-failures in the worktree's git directory, removed on a pass. The log is
# paired-start-compile.log in the worktree's git directory. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, LIBRARY_PATH (its checkout), LINKS (paired_links), DRY_RUN and
#      CONDUCTOR_DRY_RUN (paired_dry_run), PAIRED_CARGO (default cargo), PAIRED_FIX_ROUNDS.
# Emits: paired_build_brief (the brief's path) on a failure.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
LIBRARY_PATH=$(paired_clean LIBRARY_PATH)
LINKS=$(paired_clean LINKS)
CARGO=$(paired_clean PAIRED_CARGO)
[ -n "${CARGO}" ] || CARGO=cargo
MAX_ERROR_LINES=400
MAX_FRAGMENT_LINES=400
FIX_ROUNDS=$(paired_clean PAIRED_FIX_ROUNDS)
[[ "${FIX_ROUNDS}" =~ ^[0-9]+$ ]] || FIX_ROUNDS=3

ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
GIT_DIR_WT=$(git rev-parse --absolute-git-dir) || paired_fail "not in a git worktree"
LOG="${GIT_DIR_WT}/paired-start-compile.log"
STAMP="${GIT_DIR_WT}/paired-start-compiled"
BRIEF="${GIT_DIR_WT}/paired-start-fix-brief.md"
FAILURES="${GIT_DIR_WT}/paired-start-compile-failures"
COMMAND=("${CARGO}" clippy --workspace --all-targets --locked -- -D warnings)

KEY="$(git rev-parse HEAD) $(git diff HEAD | git hash-object --stdin)"
if [ -f "${STAMP}" ] && [ "$(cat "${STAMP}")" = "${KEY}" ]; then
  paired_emit "clippy passed on this commit already (\`cargo clippy --workspace --all-targets --locked -- -D warnings\`)."
  exit 0
fi

HOME_DIR=$(mktemp -d "${TMPDIR:-/tmp}/paired_start_home.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -rf "${HOME_DIR}"' EXIT
echo "== $(date -u +%Y-%m-%dT%H:%M:%SZ) ${COMMAND[*]}" > "${LOG}" || paired_fail "could not write ${LOG}"
if env -u CONDUCTOR_DB_PATH -u DRY_RUN CONDUCTOR_HOME="${HOME_DIR}" "${COMMAND[@]}" \
     >> "${LOG}" 2>&1 < /dev/null; then
  printf '%s' "${KEY}" > "${STAMP}"
  rm -f "${FAILURES}"
  paired_emit "The workspace compiles on ${LIBRARY}'s release/${LIBRARY_VERSION}, tests included: clippy passed (\`cargo clippy --workspace --all-targets --locked -- -D warnings\`)."
  exit 0
fi
rm -f "${STAMP}"

# The error blocks: from a line starting with `error` to the next blank line.
ERRORS=$(awk -v max="${MAX_ERROR_LINES}" '
  /^error/ { inblock = 1 }
  inblock { if (n++ < max) print; if ($0 ~ /^[ \t]*$/) inblock = 0 }
  END { if (n > max) printf "… %d more lines in the log\n", n - max }' "${LOG}")
[ -n "${ERRORS}" ] || ERRORS=$(tail -n 60 "${LOG}")
FIRST=$(grep -m 1 '^error' "${LOG}" || tail -n 1 "${LOG}")

if paired_dry_run; then
  printf '%s\n' "${ERRORS}" | head -n 40 >&2
  paired_refuse "[dry run] the workspace doesn't compile on ${LIBRARY}'s release/${LIBRARY_VERSION}: $(paired_flat "${FIRST}"); the log is ${LOG}"
fi
FAILED_BEFORE=0
[ ! -f "${FAILURES}" ] || FAILED_BEFORE=$(cat "${FAILURES}")
[[ "${FAILED_BEFORE}" =~ ^[0-9]+$ ]] || FAILED_BEFORE=0
printf '%s\n' "$((FAILED_BEFORE + 1))" > "${FAILURES}"
if [ "${FAILED_BEFORE}" -ge "${FIX_ROUNDS}" ]; then
  printf '%s\n' "${ERRORS}" | head -n 40 >&2
  paired_refuse "the workspace still doesn't compile on ${LIBRARY}'s release/${LIBRARY_VERSION} after ${FIX_ROUNDS} fix rounds: $(paired_flat "${FIRST}"). Fix it by hand in ${ROOT}, commit, and resume; the log is ${LOG}"
fi

# The library's changelog fragments on its branch.
fragments() {
  local ref="origin/release/${LIBRARY_VERSION}" files f
  if [ -z "${LIBRARY_PATH}" ] || [ ! -d "${LIBRARY_PATH}" ]; then
    echo "(${LIBRARY}'s checkout isn't known, so its changelog fragments couldn't be read.)"
    return
  fi
  if ! git -C "${LIBRARY_PATH}" fetch --quiet origin "release/${LIBRARY_VERSION}" < /dev/null 2>/dev/null; then
    echo "(Could not fetch release/${LIBRARY_VERSION} in ${LIBRARY_PATH}, so its changelog fragments couldn't be read.)"
    return
  fi
  if ! files=$(git -C "${LIBRARY_PATH}" ls-tree -r --name-only "${ref}" 2>&1); then
    echo "(Could not list ${ref} in ${LIBRARY_PATH}, so its changelog fragments couldn't be read: $(paired_flat "${files}").)"
    return
  fi
  files=$(printf '%s\n' "${files}" | awk '/(^|\/)changelog\.d\/[^\/]+\.md$/')
  if [ -z "${files}" ]; then
    echo "(No changelog fragment on ${LIBRARY}'s release/${LIBRARY_VERSION}.)"
    return
  fi
  while IFS= read -r f; do
    printf '### %s\n\n' "${f}"
    git -C "${LIBRARY_PATH}" show "${ref}:${f}"
    echo
  done <<< "${files}" | awk -v max="${MAX_FRAGMENT_LINES}" '
    n++ < max { print } END { if (n > max) printf "… %d more lines: git -C %s show\n", n - max, "the library checkout" }'
}

{
  echo "# The workspace doesn't compile on ${LIBRARY}'s release/${LIBRARY_VERSION}"
  echo
  echo "The command: \`cargo clippy --workspace --all-targets --locked -- -D warnings\`. The full log is ${LOG}."
  echo
  echo "## The errors"
  echo
  echo '```text'
  printf '%s\n' "${ERRORS}"
  echo '```'
  echo
  echo "## ${LIBRARY}'s changes since its last release (its changelog fragments)"
  echo
  fragments
  echo
  echo "## The blocked-by links"
  echo
  if [ -n "${LINKS}" ]; then
    echo "Each ${LIBRARY} issue of the milestone, and the host issue it blocks: ${LINKS}."
  else
    echo "(None were read.)"
  fi
} > "${BRIEF}" || paired_fail "could not write ${BRIEF}"

paired_emit "The workspace doesn't compile on ${LIBRARY}'s release/${LIBRARY_VERSION}: $(paired_flat "${FIRST}"). The fix agent's brief is ${BRIEF}." \
  --arg paired_build_brief "${BRIEF}" --argjson markers '["compile_failed"]'

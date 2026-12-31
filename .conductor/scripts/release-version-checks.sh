#!/usr/bin/env bash
# release-version-checks.sh — conductor-ai's hook-release-version, after release-bump (#4322): the
# tests that depend on the version, run on the release commit before push-release pushes it.
# Without this step they first fail in the release PR's CI, once the commit is on the branch.
#
# It runs every test in a module named `release_version` (docs/development.md, "Tests that depend
# on the version"), with `cargo nextest` when it is installed and `cargo test` otherwise, as
# release-test-suite.sh does. A failure stops the run with nothing pushed and names the tests.
# HEAD must be the release commit: after a fix the commit was dropped, and a plain resume wouldn't
# make it again. No matching test is a failure too: `cargo test` exits 0 then. Not in the pipeline base.
#
# First, the `conductor` on PATH, the one the run's own steps use, reads the release commit's
# settings (`workflow validate --path . release`, #4697): one it refuses would stop the run at its
# next agent step with the commit pushed. A refusal stops here with conductor's message and version.
# It comes before the tests because it takes a second and they take minutes. No conductor on PATH
# warns and goes on.
#
# Env: VERSION, RELEASE_BRANCH, DRY_RUN ("true" runs nothing: the dry run restored the files, so
# there is no new version to test).
set -uo pipefail

VERSION=${VERSION:-}
RELEASE=${RELEASE_BRANCH:-}
DRY_RUN=${DRY_RUN:-}
[[ "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "release: no valid version (got '${VERSION}')" >&2; exit 1; }
RELEASE="${RELEASE:-release/${VERSION}}"

emit() { # CONTEXT
  jq -n --arg c "$1" '{markers: [], context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}
stop() { printf 'FLOW_STOP: release not pushed: %s\n' "$*" >&2; exit 1; }
# next_step DEFAULT — what to do after a stop: DEFAULT, or the force-push section once the release
# commit is on origin, since dropping it then takes a force-push.
next_step() {
  git fetch --quiet origin "${RELEASE}" 2>/dev/null || true
  if git merge-base --is-ancestor HEAD "origin/${RELEASE}" 2>/dev/null; then
    echo "the release commit is already on ${RELEASE}: see \"A change that must land after the release commit\" in docs/releasing.md"
  else
    echo "$1"
  fi
}

if [ "${DRY_RUN}" = "true" ]; then
  emit "[dry run] the version checks did not run."
  exit 0
fi

ROOT=$(git rev-parse --show-toplevel) || { echo "release: not in a git worktree" >&2; exit 1; }
cd "${ROOT}" || exit 1
[ "$(git log -1 --format=%s)" = "release: ${VERSION}" ] \
  || stop "HEAD is not the release commit 'release: ${VERSION}', so there is no new version to check; resume with --from-step workflow:hook-release-test, which tests the branch and makes the commit again"

if command -v conductor >/dev/null 2>&1; then
  INSTALLED=$(conductor --version 2>/dev/null | head -n 1)
  if ! OUT=$(conductor workflow validate --path . release 2>&1); then
    printf '%s\n' "${OUT}" >&2
    stop "the installed ${INSTALLED:-conductor} can't read the release commit's settings: $(printf '%s' "${OUT}" | tr '\n' ' ' | tr -s ' ' | sed 's/ *$//'); $(next_step 'let the rename wait for the next release: see the setting that gets its new name with the release, under "Release commit" in docs/releasing.md')"
  fi
else
  echo "release-version-checks: no conductor on PATH, so the release commit's settings were not checked" >&2
fi

LOG_DIR=$(git rev-parse --absolute-git-dir) || { echo "release: not in a git worktree" >&2; exit 1; }
LOG="${LOG_DIR}/release-version-checks.log"
if cargo nextest --version >/dev/null 2>&1; then
  CMD=(cargo nextest run --workspace --no-fail-fast release_version::)
else
  CMD=(cargo test --workspace --lib --bins --tests --no-fail-fast release_version::)
fi
SECONDS=0
CARGO_TERM_COLOR=never "${CMD[@]}" > "${LOG}" 2>&1
RC=$?
TOOK="${SECONDS}"

# cargo test: "test result: ok. N passed" per binary; nextest: "Summary [...] N tests run: N passed".
PASSED=$( { grep -oE '^test result: ok\. [0-9]+ passed' "${LOG}" | awk '{ print $4 }'
            grep -oE 'tests? run: [0-9]+ passed' "${LOG}" | awk '{ print $3 }'; } \
          | awk '{ n += $1 } END { print n + 0 }')
if [ "${RC}" -eq 0 ] && [ "${PASSED}" -gt 0 ]; then
  emit "${PASSED} version tests passed at ${VERSION} in ${TOOK}s, the build included."
  exit 0
fi

echo "release-version-checks: \`${CMD[*]}\` exited ${RC}; the last lines of ${LOG}:" >&2
tail -n 30 "${LOG}" >&2

# The failed tests, once each. nextest: "FAIL [ 0.012s] (1/6) <binary> <test>", with TIMEOUT,
# LEAK-FAIL or a signal's name for FAIL, printed again under the summary; cargo test:
# "test <test> ... FAILED".
FAILED=$(awk '
  /^[[:space:]]*(FAIL|TIMEOUT|LEAK-FAIL|ABORT|SIG[A-Z]+) \[/ { name = $NF }
  /^test .* \.\.\. FAILED$/ { name = $2 }
  name != "" && !(name in seen) { seen[name] = 1; out = out (out == "" ? "" : ", ") name }
  { name = "" }
  END { print out }
' "${LOG}")

NEXT=$(next_step 'see "When a version check fails" in docs/releasing.md')

if [ -n "${FAILED}" ]; then
  stop "version check failed at ${VERSION}: ${FAILED}; ${NEXT}"
elif [ "${RC}" -eq 0 ] || grep -q 'no tests to run' "${LOG}"; then
  stop "no test in a release_version module ran at ${VERSION} (log: ${LOG}); ${NEXT}"
fi
stop "the version checks did not build or run at ${VERSION} (log: ${LOG}); ${NEXT}"

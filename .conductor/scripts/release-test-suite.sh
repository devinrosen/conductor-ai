#!/usr/bin/env bash
# release-test-suite.sh — conductor-ai's release-test-suite step (hook-release-test, #3842): the
# CI gates on the release branch, in order: build, the workspace tests, clippy, the format check
# and the pipeline script tests. Stops at the first failure with the command and the end of its
# output; the run then stops before anything is pushed. The context is the one-line result the
# release PR and the gate show. Not in the pipeline base: it is conductor-ai's cargo suite.
#
# Env: DRY_RUN ("true" runs nothing).
set -uo pipefail

if [ "${DRY_RUN:-}" = "true" ]; then
  jq -n '{markers: [], context: "[dry run] the suite did not run."}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
fi

LOG_DIR=$(git rev-parse --absolute-git-dir) || { echo "release: not in a git worktree" >&2; exit 1; }
LOG="${LOG_DIR}/release-test-suite.log"
: > "${LOG}"

run() { # LABEL COMMAND...
  local label="$1"; shift
  echo "== ${label}: $*" >> "${LOG}"
  if ! "$@" >> "${LOG}" 2>&1; then
    echo "release-test-suite: ${label} failed (\`$*\`); the last lines of ${LOG}:" >&2
    tail -n 30 "${LOG}" >&2
    echo "release: ${label} failed: \`$*\`" >&2
    exit 1
  fi
}

run build cargo build --workspace
run tests cargo test --workspace
run clippy cargo clippy --workspace --all-targets -- -D warnings
run fmt cargo fmt --all --check
run "pipeline script tests" .conductor/tests/run.sh

TESTS=$(grep -oE '^test result: ok\. [0-9]+ passed' "${LOG}" | awk '{ n += $4 } END { print n + 0 }')
CHECKS=$(grep -cE '^PASS  ' "${LOG}" || true)
jq -n --arg t "${TESTS}" --arg c "${CHECKS}" \
  '{markers: [], context: "Build, \($t) workspace tests, clippy, fmt and \($c) pipeline script checks passed."}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

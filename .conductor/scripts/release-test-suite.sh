#!/usr/bin/env bash
# release-test-suite.sh — conductor-ai's release-test-suite step (hook-release-test, #3842). It runs
# only with the release's local_suite input: normally the release PR's CI runs these checks and
# release-ci-checks.sh runs what CI didn't (#4368). It runs the CI gates on the release branch, in order: build, the workspace tests, clippy, the format check
# and the pipeline script tests, with PIPELINE_BASE_FULL=1 so test-pipeline-base.sh also runs
# the packaged base's own fixture tests standalone (#4234). The workspace tests run with
# `cargo nextest`, as CI does, when it is installed, and with `cargo test` otherwise (#3912). Stops at the first failure with the
# command and the end of its output; the run then stops before anything is pushed. The context
# is the one-line result the release PR and the gate show. Not in the pipeline base: it is conductor-ai's cargo suite.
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
# nextest runs each test in its own process, as CI does; plain cargo test runs them as threads of
# one process, where tests sharing process-wide state (such as the test home's base cache) can
# collide (#3912).
if cargo nextest --version >/dev/null 2>&1; then
  run tests cargo nextest run --workspace
else
  run tests cargo test --workspace
fi
run clippy cargo clippy --workspace --all-targets -- -D warnings
run fmt cargo fmt --all --check
run "pipeline script tests" env PIPELINE_BASE_FULL=1 .conductor/tests/run.sh

# cargo test: "test result: ok. N passed" per binary; nextest: "Summary [...] N tests run: N passed".
TESTS=$( { grep -oE '^test result: ok\. [0-9]+ passed' "${LOG}" | awk '{ print $4 }'
           grep -oE 'tests? run: [0-9]+ passed' "${LOG}" | awk '{ print $3 }'; } \
         | awk '{ n += $1 } END { print n + 0 }')
CHECKS=$(grep -cE '^PASS  ' "${LOG}" || true)
jq -n --arg t "${TESTS}" --arg c "${CHECKS}" \
  '{markers: [], context: "Build, \($t) workspace tests, clippy, fmt and \($c) pipeline script checks passed."}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

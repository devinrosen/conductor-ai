#!/usr/bin/env bash
# release-test-downstream.sh — conductor-ai's release-test-downstream step (hook-release-test,
# #3842): scripts/release/smoke-downstream.sh with the release branch's build, which packages the
# base from HEAD and smokes every registered repo that pins one.
#
# The branch build opens the conductor database, so it runs through lib-branch-home.sh: when the
# branch adds a migration the real database lacks, against a copy of the home (it holds the
# registered repos); when the real database is newer, or its version can't be read, the step
# fails with the reason instead of touching the real home. Not in the pipeline base.
#
# Env: DRY_RUN ("true" runs nothing).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1

emit() { # CONTEXT
  jq -n --arg c "$1" '{markers: [], context: $c}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}
if [ "${DRY_RUN:-}" = "true" ]; then
  emit "[dry run] the downstream smokes did not run."
  exit 0
fi

if ! cargo build -q --bin conductor >&2; then
  echo "release: cargo build --bin conductor failed" >&2
  exit 1
fi
TARGET=$(cargo metadata -q --format-version 1 --no-deps | jq -r '.target_directory') \
  || { echo "release: could not find cargo's target directory" >&2; exit 1; }
BIN="${TARGET}/debug/conductor"
[ -x "${BIN}" ] || { echo "release: no conductor binary at ${BIN}" >&2; exit 1; }

trap branch_home_cleanup EXIT
if ! branch_home_setup; then
  echo "release: downstream smokes not run: ${BRANCH_HOME_NOTE}" >&2
  exit 1
fi
NOTE=""
[ "${BRANCH_HOME_MODE}" != copy ] || NOTE=" ${BRANCH_HOME_NOTE}"

OUT=$(CONDUCTOR_BIN="${BIN}" bash scripts/release/smoke-downstream.sh 2>&1)
RC=$?
printf '%s\n' "${OUT}" >&2
LAST=$(printf '%s\n' "${OUT}" | sed '/^[[:space:]]*$/d' | tail -n 1)
if [ "${RC}" -ne 0 ]; then
  echo "release: smoke-downstream.sh failed (exit ${RC}): ${LAST}" >&2
  exit 1
fi
emit "Downstream smokes against the base packaged from this branch passed: ${LAST}${NOTE}"

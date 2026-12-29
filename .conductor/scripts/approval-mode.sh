#!/usr/bin/env bash
# approval-mode.sh — iterate-pr, when the review approved: who runs the tests the review rounds
# left out (#4367)?
#
# With checks_after_review = "quick" in verify.toml CI does: the marker ci_at_approval makes iterate-pr
# call ci-at-approval, which waits for CI on the approved commit and runs here only what CI has no
# result for. Without it (the default, or a verify.toml this conductor can't read, with a warning)
# iterate-pr calls verify-at-approval, as before.
#
# Emits: the marker ci_at_approval; ci_fix_rounds, how many CI fixes this run already made (the
# fix-ci-failures entries in PRIOR_CONTEXTS). A child workflow starts without contexts, so
# ci-at-approval gets the count as an input for its cap.
#
# Env: PRIOR_CONTEXTS; VERIFY_CONFIG and VERIFY_CONFIG_CONDUCTOR as in lib-verify-config.sh.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)" || exit 1

markers='[]'
context="The device stage runs when it is pending."
if vc_after_review_quick approval-mode; then
  markers='["ci_at_approval"]'
  context="checks_after_review is quick: CI's result on the approved commit decides."
fi

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read counts as unreadable JSON.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS="not readable"
rounds=$(jq -r '[.[]? | objects | select(.step == "fix-ci-failures")] | length' <<< "${PRIOR_CONTEXTS:-[]}" 2>/dev/null) \
  || rounds=""
if ! [[ "${rounds}" =~ ^[0-9]+$ ]]; then
  # The cap on CI fixes can't be kept without it.
  if [ "${markers}" != '[]' ]; then
    echo "approval-mode: PRIOR_CONTEXTS can't be read, so the CI fixes made so far aren't known" >&2
    exit 1
  fi
  rounds=0
fi

printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
  "$(jq -cn --argjson m "${markers}" --arg c "${context}" --arg r "${rounds}" \
    '{markers: $m, context: $c, ci_fix_rounds: $r}')"

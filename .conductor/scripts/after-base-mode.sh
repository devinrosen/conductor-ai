#!/usr/bin/env bash
# after-base-mode.sh — merge-prepared, after a clean base merge: who runs the tests on the merged
# head (#4367)?
#
# With checks_after_review = "quick" in verify.toml CI does: the marker ci_after_base makes merge-prepared
# build on the machine, wait for CI and run here only what CI has no result for. Without it (the
# default, or a verify.toml this conductor can't read, with a warning) it runs the suites and the
# full verify here, as before.
#
# Emits: the marker ci_after_base, and ci_after_base ("true" or "false") for post-prepared.
#
# Env: VERIFY_CONFIG and VERIFY_CONFIG_CONDUCTOR as in lib-verify-config.sh.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1

out='{"markers": [], "context": "The full verify runs on the merged head.", "ci_after_base": "false"}'
if vc_after_review_quick after-base-mode; then
  out='{"markers": ["ci_after_base"], "context": "checks_after_review is quick: a build here, and CI runs the tests on the merged head.", "ci_after_base": "true"}'
fi
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${out}"

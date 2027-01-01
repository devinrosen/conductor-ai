#!/usr/bin/env bash
# quick-check.sh — after a review fix: check it quickly on the machine and leave the full tests to
# CI, in a repo whose verify.toml says checks_after_review = "quick" (#4367).
#
# iterate-pr runs it between the fix and the push, and ci-at-approval after a CI fix. Both call the
# verify workflow `unless quick-check.quick_passed`, so a missing marker always means the full
# verify, with its fix loop. The marker is missing when:
#   - checks_after_review isn't "quick", or verify.toml can't be read (a conductor older than 0.44.0
#     refuses the key; a warning says so);
#   - the conductor has no `pipeline quick-check` (a warning says so), or it could not run;
#   - the fix can't be placed (`mode` full: a changed Cargo.toml, a repo with [commands], a branch
#     whose last pushed commit is unknown);
#   - a check failed.
#
# `conductor pipeline quick-check` (conductor 0.44.0) decides and runs: the test targets compile,
# lint, the tests near the files changed since the last pushed commit, which is the last reviewed
# one (#4170), and the flaky rerun of the tests changed since then. It keeps no verify result.
#
# Emits: the marker quick_passed, and the command's result: mode, reason, head, passed, checks,
# failures. pr-body.sh writes the PR's ## Verification from it. Exit 0 with a result; 143, with
# no result, when a signal stopped the command or its probe (exit 143, 130 or 129: SIGTERM,
# SIGINT or SIGHUP, #4767), so a shutdown never runs the full verify and its fix loop.
#
# Env: FEATURE_BASE_BRANCH (default main); VERIFY_CONFIG overrides the config path,
# VERIFY_CONFIG_CONDUCTOR the command (tests).
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1

# emit MARKERS(JSON) RESULT(JSON object)
emit() {
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --argjson r "$2" '{markers: $m} + $r')"
  exit 0
}
# full REASON — nothing was checked here: the caller runs the full verify.
full() {
  emit '[]' "$(jq -cn --arg why "$1" '{context: ("The full verify runs: " + $why + "."),
    mode: "full", reason: $why, head: "", passed: false, checks: [], failures: []}')"
}

rc=0
vc_after_review_quick quick-check || rc=$?
case "${rc}" in
  0) ;;
  2) full "verify.toml can't be read: ${VC_ERROR}" ;;
  *) full 'checks_after_review isn'\''t "quick" in .conductor/verify.toml' ;;
esac

cmd=()
[ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ] || read -ra cmd <<< "${VERIFY_CONFIG_CONDUCTOR}"
[ "${#cmd[@]}" -gt 0 ] || cmd=(conductor)
prc=0
probe=$("${cmd[@]}" pipeline quick-check --help 2>&1) || prc=$?
case "${prc}" in 129 | 130 | 143) exit 143 ;; esac
if [ "${prc}" -ne 0 ]; then
  case "${probe}" in
    *"unrecognized subcommand"*) why="\`${cmd[*]}\` has no \`pipeline quick-check\` (conductor older than 0.44.0)" ;;
    *) why="\`${cmd[*]}\` failed probing for \`pipeline quick-check\`: $(printf '%s' "${probe:0:300}" | tr '\r\n' '  ')" ;;
  esac
  echo "WARNING: quick-check: ${why}; running the full verify" >&2
  full "${why}"
fi

branch=$(git rev-parse --abbrev-ref HEAD 2>/dev/null) || branch=""
since=$(git rev-parse --verify --quiet "refs/remotes/origin/${branch}^{commit}" 2>/dev/null) || since=""
[ -n "${since}" ] || full "the last pushed commit of ${branch:-this checkout} isn't known"

base="${FEATURE_BASE_BRANCH:-}"
case "${base}" in "") base=main ;; esac
rc=0
out=$("${cmd[@]}" pipeline quick-check --base "${base}" --since "${since}") || rc=$?
case "${rc}" in 129 | 130 | 143) exit 143 ;; esac
if [ "${rc}" -ne 0 ]; then
  echo "WARNING: quick-check: conductor pipeline quick-check exited ${rc}; running the full verify" >&2
  full "the quick check could not run (exit ${rc}; see the step's log)"
fi
if ! jq -e 'type == "object" and (.mode | type) == "string" and (.passed | type) == "boolean"
    and (.checks | type) == "array"' <<< "${out}" > /dev/null 2>&1; then
  echo "WARNING: quick-check: conductor pipeline quick-check printed no readable result; running the full verify" >&2
  full "the quick check printed no readable result"
fi

# A pass counts only in mode quick and with no failed check in it.
if jq -e '.mode == "quick" and .passed and all(.checks[]; .status != "fail")' <<< "${out}" > /dev/null; then
  emit '["quick_passed"]' "$(jq -c '.context = "Quick check since the last review: " + (.context // "")' <<< "${out}")"
fi
emit '[]' "$(jq -c '.passed = false
  | .context = (if .mode == "quick" then "The quick check failed, so the full verify runs. " else "" end) + (.context // "")' <<< "${out}")"

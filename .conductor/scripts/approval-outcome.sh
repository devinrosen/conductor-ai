#!/usr/bin/env bash
# approval-outcome.sh — ci-at-approval: does the approved commit pass, or does CI's result need a
# fix (#4367)?
#
# OUTCOME says which question:
#   checks (default)  after the checks. Reads the last wait-for-approval-checks,
#           wait-for-approval-results, approval-checks, device-pending and verify-device entries
#           of PRIOR_CONTEXTS. The checks' result is wait-for-approval-results' when it ran
#           without the marker checks_left (it ended the checks itself, #4617), else
#           approval-checks', which must then have run. A run stored before the split has no
#           wait-for-approval-results, and its approval-checks did both. A failure reads the same
#           on both paths:
#             - all passed: no marker, the run goes on as approved;
#             - a required CI check failed, a check of verify.toml failed, or the device stage
#               failed: the marker needs_ci_fix, and ci_failures for the fix-ci-failures brief: the
#               failed CI checks, the failed `ran:` checks and the failing tests, from
#               ci-check-result.sh --report, the checks' suite_report or the device result.
#               When CI's report can't be read it names the failed CI checks and says so;
#             - it fails (exit 1) when CI hadn't finished at the wait's limit, since nothing is
#               known to be broken; when a result is missing; and when CI_FIX_ROUNDS says that this
#               run already made MAX_CI_FIXES (default 3) fixes.
#   fixed   after the fix. Fails (exit 1) when HEAD has no commit that isn't pushed: the agent
#           committed nothing, or pushed by itself. Either way the push step would push nothing
#           and iterate-pr would end approved, with a red CI or an unreviewed commit.
#
# Env: PRIOR_CONTEXTS, HEAD_SHA (the approved commit), CI_FIX_ROUNDS (approval-mode's
# ci_fix_rounds), OUTCOME, MAX_CI_FIXES.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

fail() { printf 'approval-outcome: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

# emit MARKERS(JSON) CONTEXT CI_FAILURES
emit() {
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --arg c "$2" --arg f "$3" '{markers: $m, context: $c, ci_failures: $f}')"
  exit 0
}

OUTCOME="${OUTCOME:-checks}"
if [ "${OUTCOME}" = "fixed" ]; then
  branch=$(git rev-parse --abbrev-ref HEAD) || fail "could not read the current branch"
  pushed=$(git rev-parse --verify --quiet "refs/remotes/origin/${branch}^{commit}") \
    || fail "${branch} has no tracking ref origin/${branch}, so the fix can't be told from what is pushed"
  count=$(git rev-list --count "${pushed}..HEAD") || fail "could not compare HEAD with origin/${branch}"
  [ "${count}" -gt 0 ] \
    || fail "CI's failures weren't fixed: there is no new commit to push on ${branch}. Fix them by hand, commit, and resume the run"
  emit '[]' "The fix for CI is ${count} commit(s) on top of ${pushed:0:7}." ""
fi
[ "${OUTCOME}" = "checks" ] || fail "OUTCOME must be checks or fixed, got '${OUTCOME}'"

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so nothing says whether CI passed"
CTX="${PRIOR_CONTEXTS}"
jq -e 'type == "array"' <<< "${CTX}" > /dev/null 2>&1 \
  || fail "could not read prior_contexts, so nothing says whether CI passed"

# step NAME — the last entry of step NAME as {ran, markers, context, out}.
step() {
  jq -c --arg n "$1" '
    ([.[] | objects | select(.step == $n)] | last) as $e
    | if $e == null then {ran: false, markers: [], context: "", out: {}}
      else
        (([$e.structured_output, $e.context] | map(if type == "string" then (try fromjson catch null) else . end)
          | map(objects) | first) // {}) as $out
        | {ran: true, context: ($e.context // "" | tostring), out: $out,
           markers: (($e.markers // []) + ($out.markers // []) | map(strings) | unique)}
      end' <<< "${CTX}"
}
has() { jq -e --arg m "$2" '.markers | any(.[]; . == $m)' <<< "$1" > /dev/null; }
ran() { jq -e '.ran' <<< "$1" > /dev/null; }

WAIT=$(step wait-for-approval-checks) || fail "could not read the wait for CI"
RESULTS=$(step wait-for-approval-results) || fail "could not read the wait for CI's results"
# The step that reported the checks' result: see the top of this file.
if ran "${RESULTS}" && ! has "${RESULTS}" checks_left; then
  CHECKS="${RESULTS}"
  CHECKS_STEP="wait-for-approval-results"
else
  CHECKS=$(step approval-checks) || fail "could not read the checks' result"
  CHECKS_STEP="approval-checks"
fi
PENDING=$(step device-pending) || fail "could not read device-pending"
DEVICE=$(step verify-device) || fail "could not read the device stage's result"
SHORT="${HEAD_SHA:-}"
SHORT="${SHORT:0:7}"

# ci_report NAMES — what CI's own report says about the failure on HEAD_SHA, as text.
ci_report() {
  local script dir
  dir=$(mktemp -d "${TMPDIR:-/tmp}/approval-outcome.XXXXXX") || return 1
  if ! script=$(lib_path ci-check-result) \
    || ! lib_run "${script}" --report "${HEAD_SHA:-}" --dir "${dir}" \
    || ! jq -e '(.checks | type) == "object"' "${dir}/report.json" > /dev/null 2>&1; then
    rm -rf "${dir}"
    return 1
  fi
  jq -r '[.checks | to_entries[] | select(.value.result == "fail")
      | "- `\(.key)`" + (if .value.url == "" then "" else " (\(.value.url))" end)]
    | if length == 0 then empty else "Checks that failed in CI:", .[] end' "${dir}/report.json"
  if [ "$(jq -r '.tests.result // ""' "${dir}/report.json")" = "pass" ]; then
    if [ -s "${dir}/failed-tests.txt" ]; then
      echo "Tests that failed in CI (\`<binary> <test>\`):"
      awk 'NF { n++; if (n <= 50) print "- " $0 } END { if (n > 50) print "- and " n - 50 " more" }' "${dir}/failed-tests.txt"
    fi
  else
    echo "CI has no readable list of the failing tests; read the jobs' logs."
  fi
  rm -rf "${dir}"
}

FAILURES=""
if has "${WAIT}" checks_failed; then
  case "$(jq -r '.context' <<< "${WAIT}")" in
    *"required checks still running"*)
      fail "CI did not finish on ${SHORT}: $(jq -r '.out.failed_checks // "" | tostring' <<< "${WAIT}"). When it has, resume the run with --from-step workflow:iterate-pr, or workflow:ci-at-approval in an iterate-pr run" ;;
  esac
  names=$(jq -r '.out.failed_checks // "" | tostring' <<< "${WAIT}")
  FAILURES="Required CI checks that failed on ${SHORT}: ${names:-unknown}."
  if more=$(ci_report); then
    FAILURES="${FAILURES}${more:+
${more}}"
  else
    echo "WARNING: approval-outcome: CI's report for ${SHORT} can't be read; the failing tests are unknown" >&2
    FAILURES="${FAILURES}
CI's report could not be read, so the failing tests are unknown; read the jobs' logs."
  fi
elif ! has "${WAIT}" checks_green; then
  fail "nothing says whether CI passed on ${SHORT}"
elif ! ran "${CHECKS}"; then
  fail "the checks CI has no result for did not run on ${SHORT}"
elif has "${CHECKS}" suites_failed; then
  FAILURES=$(jq -r --arg sha "${SHORT}" --arg step "${CHECKS_STEP}" '
    (.out.suite_report // "" | if type == "string" then (try fromjson catch {}) else . end) as $r
    | "Checks of .conductor/verify.toml that failed on \($sha):",
      ([($r.checks // [])[]? | objects | select(.result == "fail")
        | "- `\(.command)`" + (if (.tests // "") == "" then "" else ": failing tests: \(.tests)" end)
          + (if (.excerpt // "") == "" then "" else "\n\n" + (.excerpt | tostring)[0:2000] + "\n" end)]
       | if length == 0 then "- \($r.summary // "unknown; see the step \($step)")" else .[] end)' <<< "${CHECKS}") \
    || fail "could not read which check failed on ${SHORT}"
elif ! ran "${PENDING}"; then
  fail "nothing says whether the device stage is pending on ${SHORT}"
elif has "${PENDING}" device_pending; then
  ran "${DEVICE}" || fail "the device stage is pending on ${SHORT} and did not run"
  if has "${DEVICE}" has_failures || ! jq -e '.out.passed == true' <<< "${DEVICE}" > /dev/null; then
    FAILURES=$(jq -r --arg sha "${SHORT}" '
      "The device stage failed on \($sha): \((.out.failures // []) | if type == "array" then map(tostring) | join(", ") else "" end)",
      (.context | .[0:4000])' <<< "${DEVICE}") || fail "could not read the device stage's failure"
  fi
fi

if [ -z "${FAILURES}" ]; then
  emit '[]' "CI and the checks it has no result for passed on ${SHORT}." ""
fi

rounds="${CI_FIX_ROUNDS:-0}"
[[ "${rounds}" =~ ^[0-9]+$ ]] || fail "CI_FIX_ROUNDS must be a number, got '${rounds}'"
max="${MAX_CI_FIXES:-3}"
if [ "${rounds}" -ge "${max}" ]; then
  printf '%s\n' "${FAILURES}" >&2
  fail "the approved commit ${SHORT} still fails after ${rounds} CI fixes: ${FAILURES%%$'\n'*}"
fi
[ "${#FAILURES}" -le 8000 ] || FAILURES="${FAILURES:0:8000} [...]"
emit '["needs_ci_fix"]' "The approved commit ${SHORT} needs a fix (CI fix $((rounds + 1)) of ${max}): ${FAILURES%%$'\n'*}" "${FAILURES}"

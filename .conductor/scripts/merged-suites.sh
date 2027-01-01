#!/usr/bin/env bash
# merged-suites.sh — verify-and-merge: run the matching [[test_when]] suites of verify.toml
# (#3785) on the head a base merge made (#3980). merge-prepared (merged-base-suites) and
# reverify-resolved-base (resolved-suites) run it. The steps before the acceptance criteria run
# acceptance-checks.sh instead (#4364).
#
# A merge of the base can bring in a test from another PR that fails against this one, with
# neither PR wrong on its own. iterate-pr's review of the merged head finds nothing to fix, so
# verify never runs, and the failure used to surface deep inside verify-acceptance.
#
# Does nothing (empty outputs, no marker) when MERGED_FROM is empty (no base merge on the
# branch), in a dry run, or when the repo has no verify.toml.
# Otherwise:
#   - refuses a working tree with changes, and fails when HEAD is not HEAD_SHA;
#   - lists the changed paths: the PR's own diff (from its merge base with origin/BASE_BRANCH
#     to HEAD) and what came in since MERGED_FROM (`git diff MERGED_FROM HEAD`: the merge, plus
#     anything a review round added on top). A suite matches when either touches its `paths`,
#     so a merge that brings in changes under them runs it even when the PR has none there;
#   - asks `conductor pipeline verify-plan --paths` (lib-verify-config.sh's vc_plan) which
#     entries match, so the globs and check names are verify's. When a git listing fails,
#     every entry runs, as in verify;
#   - runs each matching entry with lib-test-when.sh's tw_run (repeat, stop at the first
#     failure, FEATURE_BASE_BRANCH = BASE_BRANCH), with the engine's CONDUCTOR_/FLOW_
#     variables unset as for verify's commands: only those in KEPT_ENV below stay. An entry
#     that doesn't match is listed as skipped.
#
# ON_FAIL decides what a failing suite does:
#   report  emits suites_failed and suite_report, a failed verification report (verified
#           false, criteria [], one check per suite that ran, suite_failure true), which
#           post-verification.sh (SUITE_REPORT) posts and acts on as on any failed
#           verification: one fix attempt with auto_fix, otherwise a stop. The workflow skips
#           verify-acceptance (`unless <step>.suites_failed`). A failed check also carries
#           `tests`, the failing test names, comma-separated (empty when none were recognised).
#   stop    stops the run (FLOW_STOP) naming the suite and its failing tests. After sync-base's
#           merge that follows the gate: no fix attempt, since the person answered for the
#           earlier head.
# A config error (verify.toml or the plan) fails the step with no stop marker.
# A suite stopped by SIGTERM, SIGINT or SIGHUP (exit 143, 130 or 129, #4767) makes the script
# exit 143 in either mode, with no output, no suites_failed and no FLOW_STOP: the run was
# interrupted, not failed, and a resume runs the step again.
#
# Always emits suite_report (empty unless report mode failed), suites_passed (a Markdown list of
# the suites that passed, `- \`<check>\`: \`<command>\` (<summary>)`; empty when none ran) and
# suites_head (the head they ran on; empty when none ran). The verify-acceptance brief reads the
# last two: on that head it records each passing suite as a check and doesn't run it again.
# Always emits suites_passed_record (#4410) too: JSON {"run", "step", "head", "suites"}, the
# run and step from CONDUCTOR_WORKFLOW_RUN_ID and CONDUCTOR_STEP, the full head and the names
# of the suites that passed, as verify names its checks. It is empty when none passed, on every
# early exit, and when the tree has changes or HEAD moved by the end of the suites. merge-prepared
# passes it to verify (VERIFY_PASSED_SUITES), which then doesn't run those suites again on the
# same commit in the same run.
# Also always emits verified_sha_script, the path of verified-sha.sh (#4022): a repo's
# verify-recipe.md may run it, the verify-acceptance agent gets no CONDUCTOR_PIPELINE_BASE, and
# in a repo that pins the pipeline base the script is only in the base cache.
# Also always emits probe_copy_script, the path of probe-copy.sh (#4563), for the same reason:
# the verify-acceptance brief runs it to warm a probe worktree ("" when it isn't found).
# A long suite blocks the step: give the step a timeout (in seconds) that fits it.
#
# DEVICE_ON_BASE "true" (merge-prepared, device-on-base.sh's output, #4492): the entries with
# stage = "device" don't run, whether or not they match. The queue runs the device suites on the
# base branch. They are listed as left to the base branch in the context, and are never in
# suites_passed_record, so verify doesn't count them as passed either. Empty or anything else
# runs them as before.
#
# Env: MERGED_FROM (the head before the merge: check-pr-ready's merged_from, sync-base's
# synced_from, or the reverify workflows' suites_from), HEAD_SHA, BASE_BRANCH, ON_FAIL
# (report or stop), DEVICE_ON_BASE, DRY_RUN; VERIFY_CONFIG overrides the config path (tests).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1
# shellcheck source=lib-test-when.sh
source "$(lib_path lib-test-when.sh)" || exit 1
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)" || exit 1

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

ON_FAIL="${ON_FAIL:-}"
case "${ON_FAIL}" in report | stop) ;; *) fail "ON_FAIL must be report or stop, got '${ON_FAIL}'" ;; esac
FROM="${MERGED_FROM:-}"
BASE="${BASE_BRANCH:-}"
DEVICE_LEFT=0
[ "${DEVICE_ON_BASE:-}" != "true" ] || DEVICE_LEFT=1

# Resolved here: the unset loop below removes the pipeline layer variables lib_path searches.
VERIFIED_SHA_SCRIPT=$(lib_path verified-sha) || VERIFIED_SHA_SCRIPT=""
PROBE_COPY_SCRIPT=$(lib_path probe-copy) || PROBE_COPY_SCRIPT=""

# Read here: the unset loop below keeps them, but the record names the step's own run.
RUN_ID="${CONDUCTOR_WORKFLOW_RUN_ID:-}"
STEP_NAME="${CONDUCTOR_STEP:-}"

# emit MARKERS(JSON) CONTEXT REPORT PASSED SUITES_HEAD [PASSED_RECORD]
emit() {
  local out
  out=$(jq -n --arg helper "${VERIFIED_SHA_SCRIPT}" --argjson markers "$1" --arg ctx "$2" --arg report "$3" --arg passed "$4" --arg head "$5" --arg record "${6:-}" \
    --arg probe "${PROBE_COPY_SCRIPT}" \
    '{markers: $markers, context: $ctx, suite_report: $report, suites_passed: $passed, suites_head: $head, suites_passed_record: $record, verified_sha_script: $helper, probe_copy_script: $probe}') \
    || fail "could not write the suites result"
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${out}"
  exit 0
}

[ -n "${FROM}" ] || emit '[]' "No base merge to check, so no path-triggered suite runs here." "" "" ""
[ "${DRY_RUN:-}" != "true" ] || emit '[]' "dry run: would run the [[test_when]] suites that match the PR or the base merge since ${FROM:0:7}" "" "" ""
[ -f "${VERIFY_CONFIG:-.conductor/verify.toml}" ] \
  || emit '[]' "No .conductor/verify.toml, so there are no [[test_when]] suites to run." "" "" ""

[ -n "${BASE}" ] || fail "no base branch"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{7,40}$ ]] || fail "no valid head SHA"
[ -z "$(git status --porcelain)" ] \
  || refuse "the worktree has uncommitted changes, so the path-triggered suites can't run on ${HEAD_SHA:0:7}: $(dirty_files)"
HEAD=$(git rev-parse HEAD) || fail "could not read the local HEAD"
[ "${HEAD}" = "${HEAD_SHA}" ] \
  || fail "the local HEAD ${HEAD:0:7} is not the PR head ${HEAD_SHA:0:7}, so the suites would test something else"

# The suites see the developer's environment, not the engine's (verify.sh, #3311), except for:
#   - CONDUCTOR_HOME and CONDUCTOR_DB_PATH: whoever runs the workflow sets those;
#   - the other three: `conductor queue pool run` finds the places its run already has with them.
#     Without them a suite waits for the place of its own step (#4153, #4403).
# The same list as KEPT_ENV in conductor-verify/src/pipeline/verify_run/exec.rs. A test there reads
# this line and compares the two, so keep it on one line.
KEPT_ENV="CONDUCTOR_HOME CONDUCTOR_DB_PATH CONDUCTOR_WORKFLOW_RUN_ID CONDUCTOR_STEP CONDUCTOR_POOL_HOLDER"
while IFS= read -r var; do
  case " ${KEPT_ENV} " in *" ${var} "*) continue ;; esac
  unset "${var}"
done < <(compgen -e | grep -E '^(CONDUCTOR|FLOW)_')

logs=$(mktemp -d "${TMPDIR:-/tmp}/merged-suites.XXXXXX") || fail "could not create a temp dir"
trap 'rm -rf "${logs}"' EXIT

# --- The changed paths: the PR's own diff and what came in since FROM ----------------------
listed=1
list_err=""
: > "${logs}/paths"
: > "${logs}/diff.err" # git's own errors, printed with the warning
if mb=$(git merge-base HEAD "origin/${BASE}" 2>> "${logs}/diff.err") \
  && git diff --name-only --no-renames "${mb}" HEAD >> "${logs}/paths" 2>> "${logs}/diff.err"; then
  :
else
  listed=0
  list_err="the PR's diff against origin/${BASE}"
fi
if git cat-file -e "${FROM}^{commit}" 2>> "${logs}/diff.err" \
  && git diff --name-only --no-renames "${FROM}" HEAD >> "${logs}/paths" 2>> "${logs}/diff.err"; then
  :
else
  listed=0
  list_err="${list_err:+${list_err} and }the changes since ${FROM:0:7}"
fi
sort -u -o "${logs}/paths" "${logs}/paths"
if [ "${listed}" -ne 1 ]; then
  echo "WARNING: could not list ${list_err}; running every [[test_when]] suite" >&2
  cat "${logs}/diff.err" >&2
fi

if ! vc_plan --paths "${logs}/paths"; then
  fail "could not decide which suites to run: ${VC_ERROR}"
fi
if ! plan_vars=$(jq -r '"tw_count=\(.test_when // [] | length)",
    @sh "tw_names=(\(.test_when // [] | map(.name)))",
    @sh "tw_matched=(\(.test_when // [] | map(if .matched then 1 else 0 end)))",
    @sh "tw_repeat=(\(.test_when // [] | map(.repeat)))",
    @sh "tw_cmds=(\(.test_when // [] | map(.run)))",
    @sh "tw_stages=(\(.test_when // [] | map(.stage // "test")))",
    @sh "tw_paths=(\(.test_when // [] | map(.paths | join(", "))))"' <<< "${VC_PLAN}" 2>&1); then
  fail "verify-plan printed an unreadable plan: ${plan_vars}"
fi
tw_count=0
tw_names=()
tw_matched=()
tw_repeat=()
tw_cmds=()
tw_stages=()
tw_paths=()
eval "${plan_vars}"
[ "${tw_count}" -gt 0 ] \
  || emit '[]' "No [[test_when]] suites in .conductor/verify.toml, so none runs after the base merge." "" "" ""

# --- Run the matching suites -----------------------------------------------------------------
passed_md=""
passed_names='[]'
ran=""
skipped=""
on_base=""
failed_n=0
fail_lines=""
checks='[]'
i=0
while [ "${i}" -lt "${tw_count}" ]; do
  name="${tw_names[${i}]}"
  cmd="${tw_cmds[${i}]}"
  if [ "${DEVICE_LEFT}" -eq 1 ] && [ "${tw_stages[${i}]}" = "device" ]; then
    on_base="${on_base:+${on_base}; }${name}"
    i=$((i + 1))
    continue
  fi
  if [ "${listed}" -eq 1 ] && [ "${tw_matched[${i}]}" -ne 1 ]; then
    skipped="${skipped:+${skipped}; }${name} (no change under ${tw_paths[${i}]})"
    i=$((i + 1))
    continue
  fi
  FEATURE_BASE_BRANCH="${BASE}" tw_run "${name}" "${cmd}" "${tw_repeat[${i}]}" "${logs}" "$((i + 1))"
  # A suite a signal stopped (a shutdown, #4767) is no failure: exit 143 with no result, so the
  # engine leaves the step to a resume and no fix starts.
  if [ "${TW_STATUS}" = "signal" ]; then
    echo "merged-suites: ${name} ${TW_SUMMARY}; exiting 143 with no result" >&2
    exit 143
  fi
  if [ "${TW_STATUS}" = "pass" ]; then
    ran="${ran:+${ran}; }${name}: ${TW_SUMMARY}"
    passed_md="${passed_md:+${passed_md}
}- \`${name}\`: \`${cmd}\` (${TW_SUMMARY})"
    passed_names=$(jq -c --arg n "${name}" '. + [$n]' <<< "${passed_names}") \
      || fail "could not list the suites that passed"
    checks=$(jq -c --arg c "${name}" --arg e "${TW_SUMMARY} on ${HEAD:0:7} after the base merge" \
      '. + [{command: $c, result: "pass", excerpt: $e}]' <<< "${checks}") \
      || fail "could not build the suite report for ${name}"
  else
    failed_n=$((failed_n + 1))
    ran="${ran:+${ran}; }${name}: ${TW_SUMMARY}"
    fail_lines="${fail_lines:+${fail_lines}; }${name} ${TW_SUMMARY}, failing tests: ${TW_TESTS:-not recognised in the output}"
    checks=$(jq -c --arg c "${name}" --arg t "${TW_TESTS}" --arg e "${TW_SUMMARY}
${TW_DETAIL}" '. + [{command: $c, result: "fail", tests: $t, excerpt: ($e | if length > 4000 then .[0:4000] + " [...]" else . end)}]' <<< "${checks}") \
      || fail "could not build the suite report for ${name}"
    # The step log keeps the whole detail; the stop reason or the report has the short form.
    printf '%s failed on %s:\n%s\n' "${name}" "${HEAD:0:7}" "${TW_DETAIL}" >&2
  fi
  i=$((i + 1))
done

context="Path-triggered suites on ${HEAD:0:7} after the base merge (changes since ${FROM:0:7} and the PR's own diff)."
[ -z "${ran}" ] || context="${context} Ran: ${ran}."
[ -z "${skipped}" ] || context="${context} Skipped: ${skipped}."
[ -z "${on_base}" ] || context="${context} Left to the base branch, where the queue runs the device suites: ${on_base}."
[ "${listed}" -eq 1 ] || context="${context} Every suite ran: could not list ${list_err}."
suites_head="${HEAD}"
[ -n "${ran}" ] || suites_head=""

# The suites that passed, for verify in the same run (#4410): only on a clean tree still on HEAD.
record=""
if [ "${passed_names}" != '[]' ] && [ -z "$(git status --porcelain)" ] \
  && [ "$(git rev-parse HEAD 2> /dev/null)" = "${HEAD}" ]; then
  record=$(jq -c -n --arg run "${RUN_ID}" --arg step "${STEP_NAME}" --arg head "${HEAD}" \
    --argjson suites "${passed_names}" '{run: $run, step: $step, head: $head, suites: $suites}') \
    || fail "could not write the record of the suites that passed"
fi

if [ "${failed_n}" -eq 0 ]; then
  emit '[]' "${context}" "" "${passed_md}" "${suites_head}" "${record}"
fi

if [ "${ON_FAIL}" = "stop" ]; then
  refuse "a path-triggered suite failed on ${HEAD:0:7} after the merge of ${BASE}: ${fail_lines}; the PR is left open"
fi

summary="A path-triggered test suite failed on ${HEAD:0:7} after the merge of ${BASE}, so the acceptance criteria weren't checked: ${fail_lines}."
report=$(jq -c -n --arg s "${summary}" --argjson checks "${checks}" \
  '{verified: false, suite_failure: true, issues: [], criteria: [], checks: $checks, summary: $s, defects: []}') \
  || fail "could not build the suite report"
emit '["suites_failed"]' "${context} FAILED: ${fail_lines}." "${report}" "${passed_md}" "${suites_head}" "${record}"

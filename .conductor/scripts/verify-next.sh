#!/usr/bin/env bash
# verify-next.sh — what verify.wf does after a round of stages failed (#4115).
#
# verify.wf runs the stages (verify-build, verify-lint, verify-test, verify-device, each only
# when the one before passed), then `verify`, which adds up their results. When that fails,
# this script picks exactly one marker:
#
#   lint_failed    the failed stage is lint: lint-fix-impl (the cheap agent) fixes it
#   check_failed   any other stage failed: fix-verify fixes it
#   out_of_fixes   no further fix: fail-verify stops the run
#
# It reads PRIOR_CONTEXTS (JSON, the verify run's own steps). Each `verify` entry with a
# structured output is one round. A round's failed stage is the first `stages[]` entry whose
# status is `fail`; a summary without `stages` (an override) counts as a failure of a stage
# other than lint. The rules, in order:
#
#   1. The previous round failed at the same stage: no further fix unless the failure list
#      changed and failure_count went down (verify-progress's rule, #3486). A round that
#      failed at another stage goes on: reaching a later stage is progress, and an earlier
#      one is a fix that broke something the loop checks first. It is also progress when no
#      check that failed in the previous round fails now and each check that fails now was
#      `skipped` in it: the fix worked and a check that couldn't run before ran (pending
#      snapshots once the test targets compile, #4656). This reads both rounds' `checks`
#      (`name`, `status`); without `checks` in either round, or with a failing check missing
#      from the previous list, the count rule decides.
#   2. A lint failure: lint_failed while fewer than 2 lint-fix-impl runs happened.
#   3. Any other failure: check_failed while fewer than 3 fix-verify runs happened.
#   4. Otherwise, or when the input can't be read: out_of_fixes (fail closed).
#
# The context is a one-line decision followed by the last verify's context, so fix-verify,
# lint-fix-impl and fail-verify, which read {{prior_context}}, still see the failures. On the
# lint route it also lists the summary's fix_checks, where lint-fix-impl finds the command
# that reproduces each failing check. The script always exits 0.
#
# Env: PRIOR_CONTEXTS (JSON array of {step, context, structured_output, ...}),
#      VERIFY_MAX_FIXES (default 3), VERIFY_MAX_LINT_FIXES (default 2).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read fails the step: the history is there but unknown.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || {
  echo "verify-next: PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the fix rounds aren't known, so their caps can't be kept" >&2
  exit 1
}

MAX_FIXES="${VERIFY_MAX_FIXES:-3}"
MAX_LINT_FIXES="${VERIFY_MAX_LINT_FIXES:-2}"
case "${MAX_FIXES}" in '' | *[!0-9]*) MAX_FIXES=3 ;; esac
case "${MAX_LINT_FIXES}" in '' | *[!0-9]*) MAX_LINT_FIXES=2 ;; esac

emit() {
  # $1 = markers JSON, $2 = context
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --argjson markers "$1" --arg ctx "$2" '{markers: $markers, context: $ctx}'
  echo "<<<END_FLOW_OUTPUT>>>"
}

result=$(printf '%s' "${PRIOR_CONTEXTS}" | jq -c '
  def so: (.structured_output | if type == "string" then (try fromjson catch null) else . end);
  def failed_stage: if (.stages | type) == "array"
    then ([.stages[]? | select(type == "object" and .status == "fail") | .stage] | first // "unknown")
    else "unknown" end;
  def fails: [.checks[]? | select(type == "object" and .status == "fail") | .name];
  def names: [unique[] | tojson] | join(", ");
  if type != "array" then error("not an array") else . end
  | [.[] | select(type == "object")] as $all
  | [$all[] | select(.step == "verify") | {ctx: (.context // ""), out: so}
     | select((.out | type) == "object")] as $rounds
  | ($rounds | last) as $last
  | ($rounds | if length >= 2 then .[length - 2] else null end) as $prev
  | if $last == null then error("no verify result") else . end
  | {ctx: $last.ctx,
     passed: ($last.out.passed == true),
     stage: ($last.out | failed_stage),
     prev_stage: (if $prev == null then null else ($prev.out | failed_stage) end),
     count: ($last.out.failure_count // null),
     prev_count: (if $prev == null then null else ($prev.out.failure_count // null) end),
     same_list: ($prev != null and $prev.out.failures == $last.out.failures),
     unblocked: ($prev != null and ($prev.out.checks | type) == "array"
       and ($last.out.checks | type) == "array"
       and (($prev.out | fails) as $pf | ($last.out | fails) as $lf
         | ($pf | length) > 0 and ($lf | length) > 0
           and all($pf[]; . as $n | $lf | any(.[]; . == $n) | not)
           and all($lf[]; . as $n
             | [$prev.out.checks[] | select(type == "object" and .name == $n) | .status]
             | length > 0 and all(.[]; . == "skipped")))),
     moved_from: (if $prev == null then "" else ($prev.out | fails | names) end),
     moved_to: ($last.out | fails | names),
     fix_checks: ($last.out.fix_checks // "" | if type == "string" then . else "" end),
     lint_fixes: ([$all[] | select(.step == "lint-fix-impl")] | length),
     fixes: ([$all[] | select(.step == "fix-verify")] | length),
     rounds: ($rounds | length)}
' 2> /dev/null) || result=""

if [ -z "${result}" ]; then
  emit '["out_of_fixes"]' "Could not read the verify results; stopping."
  exit 0
fi

field() { jq -r ".$1 // \"\"" <<< "${result}"; }
ctx=$(field ctx)
passed=$(field passed)
stage=$(field stage)
prev_stage=$(field prev_stage)
count=$(field count)
prev_count=$(field prev_count)
same_list=$(field same_list)
unblocked=$(field unblocked)
moved_from=$(field moved_from)
moved_to=$(field moved_to)
fix_checks=$(field fix_checks)
lint_fixes=$(field lint_fixes)
fixes=$(field fixes)
rounds=$(field rounds)

stop() {
  emit '["out_of_fixes"]' "No further fix after round ${rounds} (${stage} failed; ${fixes} of ${MAX_FIXES} fix-verify and ${lint_fixes} of ${MAX_LINT_FIXES} lint fixes ran): $1; stopping.
${ctx}"
  exit 0
}

if [ "${passed}" = "true" ]; then
  stop "the last verify passed, so there is nothing to fix"
fi

# Rule 1: the same stage failed again.
if [ -n "${prev_stage}" ] && [ "${prev_stage}" = "${stage}" ]; then
  if [ "${unblocked}" = "true" ]; then
    progress="the ${stage} stage's failure moved from ${moved_from} to ${moved_to}, which couldn't run before"
  elif [ "${same_list}" = "true" ]; then
    stop "the ${stage} stage failed again with the same failures (${prev_count} → ${count})"
  elif ! [[ "${count}" =~ ^[0-9]+$ && "${prev_count}" =~ ^[0-9]+$ ]] || [ "${count}" -ge "${prev_count}" ]; then
    stop "the ${stage} stage failed again and its failures didn't shrink (${prev_count:-?} → ${count:-?})"
  else
    progress="the ${stage} stage's failures shrank (${prev_count} → ${count})"
  fi
elif [ -n "${prev_stage}" ]; then
  progress="the failure moved from the ${prev_stage} stage to the ${stage} stage"
else
  progress="first failure, in the ${stage} stage"
fi

if [ "${stage}" = "lint" ]; then
  if [ "${lint_fixes}" -ge "${MAX_LINT_FIXES}" ]; then
    stop "the lint fixes are used up"
  fi
  checks=""
  [ -z "${fix_checks}" ] || checks="

Commands that reproduce each failing check:
${fix_checks}"
  emit '["lint_failed"]' "Lint fix $((lint_fixes + 1)) of ${MAX_LINT_FIXES}: ${progress}.
${ctx}${checks}"
  exit 0
fi

if [ "${fixes}" -ge "${MAX_FIXES}" ]; then
  stop "the fix-verify attempts are used up"
fi
emit '["check_failed"]' "Fix $((fixes + 1)) of ${MAX_FIXES}: ${progress}.
${ctx}"
exit 0

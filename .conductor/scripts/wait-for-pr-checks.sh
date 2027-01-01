#!/usr/bin/env bash
# wait-for-pr-checks.sh — verify-and-merge, after a base merge (#3436) or a checks_pending result (#3480), and the release workflow, before its gate (#3842). Polls the PR's
# required checks until they are green on the local HEAD. Refuses, with a one-line reason
# on stderr and exit 1, on a failing check, unreadable gh output, the timeout or a PR that
# conflicts with its base before its checks registered (ON_CONFLICT, below).
# Env vars: PR_NUMBER (required), REQUIRED_CHECKS (comma-separated names that must be
# present and passing; the names check-pr-ready saw before the merge, may be empty),
# WAIT_TIMEOUT (seconds, default 2700), POLL_INTERVAL (seconds, default 30),
# EMPTY_GRACE (seconds to keep polling when no check is reported and none is named,
# default 300), WAIT_ALL_CHECKS (true or false, default false; below), ON_FAIL and
# ON_CONFLICT (below), DRY_RUN.
#
# A name that hasn't appeared yet counts as pending: right after a push only some checks
# are registered, so "nothing pending" alone would pass too early. Besides REQUIRED_CHECKS, the
# names are the contexts the PR's base branch requires in its rules (rulesets and classic
# protection, add_unregistered_required in lib-pr-checks.sh, #4269): gh pr checks --required
# lists only the required checks that exist, so one that registers late (a job that needs
# others) would otherwise read green before it exists. One that never registers keeps the wait
# pending until WAIT_TIMEOUT, which ends as still running, never green. When the rules can't be
# read it warns once and waits only for the required checks gh reports.
#
# Only the checks of the PR's head count, and a cancelled check that a newer run of the same commit
# replaced counts as that newer run (read_required_checks in lib-pr-checks.sh, #4775).
#
# When no check is reported and none is named, and the PR's base branch says `[ci] runs_on_prs =
# false` in .conductor/pipeline.toml (the repo's PRs run no CI, #3812; pr_runs_no_ci in
# lib-pr-checks.sh), it doesn't wait out EMPTY_GRACE. Reported and named checks always count.
#
# Checks that aren't required never refuse (#4105): a failing one stays a note here. One whose job
# has a `ran: <check>` step is acceptance-checks.sh's to fail, which reads CI's `ran:` steps on the
# head also when the check passed on this machine (#4780). Once the required ones have settled:
# - By default it reads all checks once, without waiting for any, and names the failing ones that
#   aren't required in the context. When they can't be read it prints a note and passes.
# - With WAIT_ALL_CHECKS=true (the release workflow) it polls until every check has finished, or
#   WAIT_TIMEOUT passes, and emits what it found for the gate prompt (lib-release-config.sh,
#   release_check_lines):
#     check_results: {total, passed, skipped, failed: [{name, link, bucket}], unfinished: [{name, link}]}
#   Two finished reads in a row must show the same checks, because a job that needs another one
#   registers only when that one ends. An unreadable list fails the step. With `[ci] runs_on_prs =
#   false` it doesn't wait for these checks and reports them as they are.
#
# ON_FAIL (refuse or report, default refuse; #4216): with report, a failing or cancelled required
# check, or the timeout while required checks still run, doesn't refuse. It emits the marker
# checks_failed and failed_checks (the comma-separated names) and exits 0, so that merge-prepared
# can end with "prepare again" instead of a stop. Unreadable gh output, a bad input and a PR head
# that never matches the local head still fail or refuse as before.
#
# ON_CONFLICT (refuse or report, default refuse; #4628): GitHub starts no checks for a PR that
# conflicts with its base, so a wait after a push to such a PR would last its whole WAIT_TIMEOUT.
# Each poll also reads the PR's mergeable. When the PR head is the local head, mergeable is
# CONFLICTING and a required check hasn't registered on the head (unregistered_required in
# lib-pr-checks.sh), on two polls in a row (GitHub's value can lag a push), the wait can't
# succeed. With refuse it stops at once (FLOW_STOP, whatever ON_FAIL is: checks_failed would
# start a CI fix for checks that never ran) with a reason naming the conflict and the base
# branch; with report it emits the marker base_conflict with that reason as its context and
# exits 0 (prepare-merge, which then prepares the PR again). UNKNOWN, MERGEABLE or an unreadable
# value waits as before, and so does a conflict while every required check has registered: they
# can still finish, and the conflict is merge-prepared's.
#
# A required check that failed on an infrastructure error (a download, DNS, connection, TLS, HTTP
# 429 or 5xx error, or a lost runner) is rerun once before any of that (#4304, lib-ci-rerun.sh):
# the script reruns the failed jobs once their run has finished, and polls on. WAIT_TIMEOUT covers
# the whole wait, rerun included: at the timeout a check that still waits for its rerun counts as
# failing, and one that was rerun as still running. The context names the job, the matched line and
# the rerun. A refusal or report after it adds "(rerun once after an infrastructure error)".
#
# Every poll prints one progress line on stderr (#4329), which the engine shows for the step:
#   <<<PROGRESS>>> {"doing":"PR checks: Test, Build and 2 more","done":3,"total":7}
# done and total count the checks it waits for: the required ones, or all of them once
# WAIT_ALL_CHECKS waits for the rest. A named check that hasn't registered yet counts as unfinished.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)"
# shellcheck source=lib-ci-rerun.sh
source "$(lib_path lib-ci-rerun.sh)"

# A deliberate refusal: the PR is left as it is. The `FLOW_STOP:` marker (as the last stderr
# line, with a non-zero exit) makes the engine end the run `stopped`, with this reason, instead
# of failed (#3747; older conductors read the `conductor-stop:` form). Both helpers
# flatten their message to one line, so embedded command output can neither push the marker off
# the last line nor put a line of its own that starts with it.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# An error (a failed gh/git call, a bad input): no marker, so the run still shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

# pr_number is injected only when the branch has a PR and required_checks is a step
# output; neither is a declared input, so either can be missing (#3454).
PR_NUMBER=${PR_NUMBER:-}
REQUIRED_CHECKS=${REQUIRED_CHECKS:-}
# dry_run is an engine built-in, always set.
DRY_RUN="${DRY_RUN:-}"
# A numeric knob: an unset or empty value takes the default; any
# other non-integer is refused, since a non-numeric value would make the `[ -ge ]` timeout
# test error inside a `&&` list (ignored by errexit) and the loop would never end.
number_or_default() { # NAME DEFAULT
  local v; v=${!1:-}
  [ -n "${v}" ] || v="$2"
  [[ "${v}" =~ ^[0-9]+$ ]] || fail "$1 must be a number of seconds, got '${v}'"
  printf '%s' "${v}"
}
WAIT_TIMEOUT=$(number_or_default WAIT_TIMEOUT 2700)
POLL_INTERVAL=$(number_or_default POLL_INTERVAL 30)
EMPTY_GRACE=$(number_or_default EMPTY_GRACE 300)
WAIT_ALL_CHECKS=${WAIT_ALL_CHECKS:-}
case "${WAIT_ALL_CHECKS:=false}" in
  true|false) ;;
  *) fail "WAIT_ALL_CHECKS must be true or false, got '${WAIT_ALL_CHECKS}'" ;;
esac
ON_FAIL=${ON_FAIL:-}
case "${ON_FAIL:=refuse}" in
  refuse|report) ;;
  *) fail "ON_FAIL must be refuse or report, got '${ON_FAIL}'" ;;
esac
ON_CONFLICT=${ON_CONFLICT:-}
case "${ON_CONFLICT:=refuse}" in
  refuse|report) ;;
  *) fail "ON_CONFLICT must be refuse or report, got '${ON_CONFLICT}'" ;;
esac

emit() { # CONTEXT [CHECK_RESULTS_JSON]
  jq -n --arg c "$1${CI_RERUN_CONTEXT:+; ${CI_RERUN_CONTEXT}}" --argjson r "${2:-null}" \
    '{markers: ["checks_green"], context: $c} + (if $r == null then {} else {check_results: $r} end)' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# checks_failed NAMES REASON — a required check failed or didn't finish: refuse, or with
# ON_FAIL=report emit checks_failed and failed_checks and exit 0. The reason says when the checks
# were rerun; the rerun's matched line goes only in the report's context, never in a refusal.
checks_failed() {
  [ "${ON_FAIL}" = "report" ] || refuse "$2${CI_RERUN_SUFFIX}"
  jq -n --arg c "$2${CI_RERUN_SUFFIX}${CI_RERUN_CONTEXT:+; ${CI_RERUN_CONTEXT}}" --arg f "$1" '{markers: ["checks_failed"], context: $c, failed_checks: $f}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

# rerun_or_fail NAMES CHECKS_JSON — required checks are failing (CHECKS_JSON: [{name, bucket,
# link}]). Returns when they were or will be rerun, for another poll; otherwise ends the script.
# base_conflict NAMES — the PR conflicts with its base and NAMES haven't registered: see ON_CONFLICT.
base_conflict() {
  local r; r="PR #${PR_NUMBER} conflicts with its base $(printf '%s' "${PR_JSON}" | jq -r '.baseRefName // ""'), and GitHub starts no checks until that is resolved (not registered yet: $1)"
  [ "${ON_CONFLICT}" = "report" ] || refuse "${r}"
  jq -n --arg c "${r}" '{markers: ["base_conflict"], context: $c}' | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

rerun_or_fail() {
  local n
  ci_rerun_failing "$2" "${LOCAL_HEAD}"
  if [ "${CI_RERUN_VERDICT}" = "wait" ]; then
    if ! ${TIMED_OUT}; then
      LAST="$1"
      # GitHub can leave a check out while its rerun is queued: named, it is waited for.
      while IFS= read -r n; do
        case ",${REQUIRED_CHECKS}," in *",${n},"*) ;; *) REQUIRED_CHECKS="${REQUIRED_CHECKS:+${REQUIRED_CHECKS},}${n}" ;; esac
      done <<< "$(jq -r '.[].name' <<< "$2")"
      return 0
    fi
    [ -z "${CI_RERUN_SUFFIX}" ] || checks_failed "$1" "required checks still running on ${SHORT} after ${ELAPSED}s: $1"
  fi
  checks_failed "$1" "required check failing on ${SHORT}: $1"
}

if [ "${DRY_RUN}" = "true" ]; then
  echo "dry run: would wait up to ${WAIT_TIMEOUT}s for required checks (${REQUIRED_CHECKS:-none named}) on PR #${PR_NUMBER:-?}" >&2
  emit "dry run: not waiting for checks"
  exit 0
fi

[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "wait-for-pr-checks needs PR_NUMBER"
# Tell the engine it waits quietly, up to its timeout, so the queue calls it slow, not stalled
# (#4616). Without RUNKON_EVENT (an older conductor, a run by hand) the calls do nothing.
event() { "${RUNKON_EVENT:-true}" "$@" 2>/dev/null || true; }
trap 'event wait clear' EXIT
event wait quiet "CI checks" --until "${WAIT_TIMEOUT}s"
LOCAL_HEAD=$(git rev-parse HEAD)
SHORT="${LOCAL_HEAD:0:7}"
START=$(date +%s)
LAST=""
# Whether the base branch says PRs run no CI: looked up at most once ("" until then).
NO_CI=""
base_runs_no_ci() { # WHAT_ISN'T_WAITED_FOR
  if [ -z "${NO_CI}" ]; then
    NO_CI=false
    if pr_runs_no_ci "$(printf '%s' "${PR_JSON}" | jq -r '.baseRefName // ""')"; then
      NO_CI=true
      echo "Note: the base branch sets [ci] ${SETTING_KEY_USED} = false; not waiting for $1." >&2
    fi
  fi
  ${NO_CI}
}

# describe_all — ALL_CHECKS as {results, required_failing, required_failing_checks, required_waiting, names, failed_note,
# unfinished_note}.
# results is check_results; a name in CHECKS or REQUIRED_CHECKS is required and is kept out of its
# failed and unfinished lists. The notes are what the context says about the others.
describe_all() {
  printf '%s' "${ALL_CHECKS}" | jq -c --argjson reported "${CHECKS}" --arg named "${REQUIRED_CHECKS}" '
    def flat: tostring | gsub("[\\r\\n\\t]+"; " ");
    def listed: map(.name + (if .link == "" then "" else " (" + .link + ")" end)) | join(", ");
    def names: map(.name) | join(", ");
    (($reported | map(.name)) + ($named | split(",") | map(sub("^ +"; "") | sub(" +$"; "")))) as $required
    | map(.name as $n | {
        name: ($n // "" | flat), link: (.link // "" | flat), bucket: (.bucket // ""),
        required: any($required[]; . == $n)
      } | .state = (if .bucket == "pass" then "passed" elif .bucket == "skipping" then "skipped"
                    elif .bucket == "fail" or .bucket == "cancel" then "failed" else "unfinished" end))
    | map(select(.state == "failed" and (.required | not))) as $failed
    | map(select(.state == "unfinished" and (.required | not))) as $unfinished
    | {
        results: {
          total: length,
          passed: (map(select(.state == "passed")) | length),
          skipped: (map(select(.state == "skipped")) | length),
          failed: ($failed | map({name, link, bucket})),
          unfinished: ($unfinished | map({name, link}))
        },
        required_failing: (map(select(.state == "failed" and .required)) | names),
        required_failing_checks: (map(select(.state == "failed" and .required)) | map({name, bucket, link})),
        required_waiting: (map(select(.state == "unfinished" and .required)) | names),
        names: (map(.name) | sort),
        failed_note: (if ($failed | length) == 0 then "" else "; failing, not required: " + ($failed | listed) end),
        unfinished_note: (if ($unfinished | length) == 0 then "" else "; not finished, not required: " + ($unfinished | listed) end)
      }'
}
field() { printf '%s' "${ALL}" | jq -r "$1"; }

# report_progress CHECKS_JSON ALL_JSON NAMED — one progress line on stderr for the checks waited
# for: those of ALL_JSON, then those of CHECKS_JSON and the comma-separated NAMED that aren't in it
# yet. Called once per poll, before anything that can end the script, so that a FLOW_STOP line
# stays the last one. It never fails the wait.
report_progress() {
  jq -rn --argjson reported "$1" --argjson all "$2" --arg named "$3" '
    ($all + [$reported[] | select(.name as $n | all($all[]; .name != $n))]) as $read
    | ($named | split(",") | map(sub("^ +"; "") | sub(" +$"; "") | select(. != ""))) as $names
    | ($read + [$names[] | select(. as $n | all($read[]; .name != $n)) | {name: ., bucket: "pending"}]) as $checks
    | ($checks | map(select(.bucket | IN("pass", "skipping", "fail", "cancel") | not))
        | map(.name // "" | tostring | if length > 40 then .[0:39] + "…" else . end)) as $running
    | (if ($checks | length) == 0 then {doing: "PR checks: waiting for them to register"}
       else {
         doing: ("PR checks: " + (if ($running | length) == 0 then "all finished"
           else ($running[0:3] | join(", "))
             + (if ($running | length) > 3 then " and " + (($running | length) - 3 | tostring) + " more" else "" end)
           end)),
         done: (($checks | length) - ($running | length)),
         total: ($checks | length)
       } end)
    | "<<<PROGRESS>>> " + tojson' >&2 2>/dev/null || true
}

# The names of the last poll's checks when it found them all finished, "" otherwise.
FINISHED_NAMES=""
# How many polls in a row found a conflict with a required check not registered (ON_CONFLICT).
CONFLICT_READS=0

while :; do
  PREV_NAMES="${FINISHED_NAMES}"
  FINISHED_NAMES=""
  PREV_CONFLICTS="${CONFLICT_READS}"
  CONFLICT_READS=0
  ELAPSED=$(( $(date +%s) - START ))
  TIMED_OUT=false
  [ "${ELAPSED}" -ge "${WAIT_TIMEOUT}" ] && TIMED_OUT=true

  PR_JSON=$(gh_retry gh pr view "${PR_NUMBER}" --json headRefOid,baseRefName,mergeable) \
    || fail "could not read PR #${PR_NUMBER}"
  PR_HEAD=$(printf '%s' "${PR_JSON}" | jq -r '.headRefOid // ""')
  if [ "${PR_HEAD}" != "${LOCAL_HEAD}" ]; then
    # GitHub can lag a push; keep polling until the deadline.
    LAST="PR head ${PR_HEAD:0:7} is not the local head ${SHORT}"
    # The checks of this head aren't known yet.
    report_progress "[]" "[]" ""
    ${TIMED_OUT} && refuse "${LAST} after ${ELAPSED}s"
  else
    read_required_checks "${PR_NUMBER}" || fail "${CHECKS_ERROR}"
    add_unregistered_required "$(printf '%s' "${PR_JSON}" | jq -r '.baseRefName // ""')"
    FAILING=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket == "fail" or .bucket == "cancel") | .name] | join(", ")')
    if [ -n "${FAILING}" ]; then
      report_progress "${CHECKS}" "[]" "${REQUIRED_CHECKS}"
      rerun_or_fail "${FAILING}" "$(printf '%s' "${CHECKS}" | jq -c '[.[] | select(.bucket == "fail" or .bucket == "cancel")]')"
      sleep "${POLL_INTERVAL}"
      continue
    fi
    # Pending: reported not passing, or named before the merge and not passing yet.
    WAITING=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket != "pass" and .bucket != "skipping") | .name] | join(", ")')
    PASSED=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket == "pass" or .bucket == "skipping") | .name] | join("\n")')
    OLDIFS="${IFS}"; IFS=','
    for n in ${REQUIRED_CHECKS}; do
      n="${n# }"; n="${n% }"
      [ -n "${n}" ] || continue
      if ! grep -qxF -- "${n}" <<< "${PASSED}"; then
        case ", ${WAITING}, " in *", ${n}, "*) ;; *) WAITING="${WAITING:+${WAITING}, }${n}" ;; esac
      fi
    done
    IFS="${OLDIFS}"

    # Settled: the required checks are green, or none are reported and none is to be waited for.
    SETTLED=""
    SETTLED_WARNING=""
    LAST_NOTE=""
    if [ -n "${WAITING}" ]; then
      LAST="${WAITING}"
      UNREGISTERED=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.unregistered == true) | .name] | join(", ")')
      [ -z "${UNREGISTERED}" ] || LAST_NOTE=" (not registered yet: ${UNREGISTERED})"
      NOT_REG=$(unregistered_required "${CHECKS}" "${REQUIRED_CHECKS}")
      [ "$(printf '%s' "${PR_JSON}" | jq -r '.mergeable // ""')" != CONFLICTING ] || [ -z "${NOT_REG}" ] || CONFLICT_READS=$((PREV_CONFLICTS + 1))
    elif [ "$(printf '%s' "${CHECKS}" | jq 'length')" -gt 0 ]; then
      SETTLED="required checks green on ${SHORT}"
    # Nothing reported and nothing named: the repo may have no required checks or no CI, or
    # they aren't registered yet. Wait out the grace period, unless the base branch says
    # that PRs run no CI.
    elif base_runs_no_ci "checks to register" || [ "${ELAPSED}" -ge "${EMPTY_GRACE}" ]; then
      SETTLED="${CHECKS_EMPTY_REASON:-no required checks reported} for ${SHORT}"
      SETTLED_WARNING="Warning: ${CHECKS_EMPTY_REASON:-no required checks reported} for PR #${PR_NUMBER}; continuing."
    else
      LAST="${CHECKS_EMPTY_REASON:-no required checks reported} yet"
    fi

    if [ -n "${SETTLED}" ]; then
      # With no checks at all there is nothing more to read.
      ALL_CHECKS="[]"
      ALL_READ=true
      if [ "$(printf '%s' "${CHECKS}" | jq 'length')" -gt 0 ] || [ "${CHECKS_EMPTY_REASON:-}" != "no checks reported" ]; then
        read_all_checks "${PR_NUMBER}" || ALL_READ=false
      fi
      if [ "${WAIT_ALL_CHECKS}" = "true" ] && ${ALL_READ}; then
        report_progress "${CHECKS}" "${ALL_CHECKS}" "${REQUIRED_CHECKS}"
      else
        report_progress "${CHECKS}" "[]" "${REQUIRED_CHECKS}"
      fi

      if [ "${WAIT_ALL_CHECKS}" != "true" ]; then
        # Only information: nothing here may change the result.
        NOTE=""
        if ! ${ALL_READ}; then
          echo "Note: ${ALL_CHECKS_ERROR:-could not read all checks}; not naming failing checks that aren't required." >&2
        elif ALL=$(describe_all); then
          NOTE=$(field '.failed_note') || NOTE=""
        fi
        [ -z "${SETTLED_WARNING}" ] || echo "${SETTLED_WARNING}" >&2
        emit "${SETTLED}${NOTE}"
        exit 0
      fi

      ${ALL_READ} || fail "${ALL_CHECKS_ERROR:-could not read all checks for PR #${PR_NUMBER}}"
      ALL=$(describe_all) || fail "could not parse the checks of PR #${PR_NUMBER}"
      # A required check can have been re-run since the read above.
      FAILING=$(field '.required_failing')
      if [ -n "${FAILING}" ]; then
        rerun_or_fail "${FAILING}" "$(field '.required_failing_checks | tojson')"
        sleep "${POLL_INTERVAL}"
        continue
      fi
      LAST=$(field '.required_waiting')
      if [ -z "${LAST}" ]; then
        ACCEPT=false
        if [ "$(field '.results.unfinished | length')" -eq 0 ]; then
          FINISHED_NAMES=$(field '.names | tojson')
          if [ "${FINISHED_NAMES}" = "[]" ] || [ "${FINISHED_NAMES}" = "${PREV_NAMES}" ]; then ACCEPT=true; fi
        fi
        if ${ACCEPT} || ${TIMED_OUT} || base_runs_no_ci "checks that aren't required"; then
          [ -z "${SETTLED_WARNING}" ] || echo "${SETTLED_WARNING}" >&2
          emit "${SETTLED}$(field '.failed_note + .unfinished_note')" "$(field '.results')"
          exit 0
        fi
      fi
    else
      report_progress "${CHECKS}" "[]" "${REQUIRED_CHECKS}"
      [ "${CONFLICT_READS}" -lt 2 ] || base_conflict "${NOT_REG}"
    fi
    ${TIMED_OUT} && checks_failed "${LAST}" "required checks still running on ${SHORT} after ${ELAPSED}s: ${LAST}${LAST_NOTE}"
  fi
  sleep "${POLL_INTERVAL}"
done

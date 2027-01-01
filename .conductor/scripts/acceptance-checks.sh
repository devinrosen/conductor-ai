#!/usr/bin/env bash
# acceptance-checks.sh — verify-and-merge: run every check of verify.toml the PR needs before the
# acceptance criteria are verified, without the ones that already ran on this commit (#4364).
#
# The acceptance agent used to run the suites itself, beside its real work. Now this script runs
# them first; a failure ends as a failed verification without starting the agent, and the agent
# gets each result with its commit.
#
# `conductor pipeline acceptance-checks` (conductor 0.44.0) decides and runs: the checks, their
# names, readers and limits are verify's. This script reads what already ran on HEAD_SHA:
#   - verify's record in the PR body (verified-sha.sh);
#   - CI, whenever the checkout's .github/workflows declare a `ran: <check>` step or a check left
#     to run needs the passed-tests list: the `ran:` steps and the passed-tests list of the
#     commit's Actions runs (ci-check-result.sh --report). It waits only for the names the
#     workflows declare and a check left to run needs, until each has a result or the runs have
#     ended, at most ACCEPTANCE_CI_WAIT seconds (default 1800; at most ACCEPTANCE_CI_GRACE, default
#     300, when the commit has no run at all); with nothing left it takes the first answer.
#     Whatever CI has no result for by then runs here. A `ran:` step CI failed fails its check,
#     also when verify or an earlier step passed it here and for a name verify doesn't have
#     (#4780; conductor 0.53.3); a cancelled or unfinished one changes nothing.
# Neither counts for a PR from a fork, or when gh can't say: a fork can edit both.
#
# conductor itself also takes what an earlier step in this worktree ran and passed on this commit
# (#4706), after verify's record and before CI's results, whatever that step is called:
# <git dir>/conductor-verify/<sha>/checks.json. That counts for every PR. What none of them covers
# runs.
#
# PART says which checks:
#   checks  every stage but `device`. Also says whether a device check is left (marker
#           device_checks_left), so the workflow starts the step that takes the device pool only
#           then. This part waits for CI for the device checks too.
#   device  the device stage, with the evidence the first part gathered (EVIDENCE). It never
#           waits for CI, so it doesn't hold a pool's place meanwhile.
#
# SPLIT splits part checks into two steps (#4400), so the wait for CI can hold a place in the
# `external` pool and the checks one in `compute`:
#   (empty) both, in one step, as before: runs stored before the split, the unsplit
#           merged-checks and approval-checks of an older pipeline base, and hand runs.
#   wait    wait-for-acceptance-checks / wait-for-fixed-checks / wait-for-approval-results /
#           wait-for-merged-results (#4617): reads verify's record and waits
#           for CI as above, then asks the command again what is left with CI's results. When
#           nothing is left it does the whole step itself (its run runs nothing), with the same
#           outputs and markers, and emits no checks_left, so the workflow skips the checks step.
#           Else it emits the marker checks_left (and device_checks_left) and the evidence as
#           ci_evidence, with the other outputs empty. CI's lists of tests are kept for the checks
#           step under the git dir, in conductor-acceptance-ci/<HEAD>, which it clears first. It
#           hands over at once for a PR from a fork, without a PR number, with a conductor older
#           than 0.44.0, or when the PR lists a Rust test as proof: answering it can build.
#   run     acceptance-checks / fixed-checks / approval-checks / merged-checks: takes the wait step's evidence (CI_EVIDENCE) as it
#           is, never waits for CI again, and runs what is left. Evidence it can't use (none, for
#           another commit, or naming a file that is gone) is read again once: verify's record and
#           CI, retrying an unreadable answer but taking a pending one as it is.
#
# A check that fails on a full disk (#4449) makes the command exit 75 with no result: the step
# fails with a line that says so, without a report, so no fix agent starts. Free disk space, then
# resume the run, which runs the checks again.
#
# A command or probe that a signal stopped (exit 143, 130 or 129: SIGTERM, SIGINT or SIGHUP,
# #4767) makes the script exit 143 with no result, never a failure, so a resume runs it again.
#
# A conductor without the command (older than 0.44.0) that has `pipeline verify` (0.38.0) runs
# that instead, in part checks: every stage, the device stage too, and nothing is skipped. It
# doesn't widen the change by MERGED_FROM. This keeps merges going between the merge of a change
# to these scripts and the release that brings the command.
#
# It also passes the tests the PR body lists as the proof of its criteria (`## Proof of the
# criteria`, #4365) to conductor, which says for each whether it exists and passed on this
# commit; check-proof.sh compares the answer with the issue. Not for a PR from a fork, whose
# author can edit the list. With a conductor that has no --proof-tests, every test's state is
# `unknown`. The list never changes which checks run or their result.
#
# With checks_after_review = "quick" in verify.toml (#4367) ci-at-approval.wf runs part checks on the
# approved commit (wait-for-approval-results, then approval-checks), and merge-prepared.wf both
# parts on the head a base merge made (wait-for-merged-results, then merged-checks and
# merged-suites), after CI passed: only what CI has no result for runs. Both split the wait from
# the checks as above (#4617).
#
# Does nothing (empty outputs, no marker) in a dry run or when the repo has no verify.toml.
# Refuses a working tree with changes, and fails when HEAD is not HEAD_SHA. A config error, or a
# conductor with neither command, fails the step.
#
# Emits:
#   markers         suites_failed when a check failed; device_checks_left (part checks);
#                   checks_left (SPLIT=wait) when the checks step has something to run
#   suite_report    on a failure, a failed verification report for post-verification.sh
#                   (SUITE_REPORT), as merged-suites.sh's, with `source: "acceptance-checks"`;
#                   else empty
#   checks_report   (part checks) a Markdown table: each check, its result, the commit and why it
#                   ran or didn't. post-verification.sh shows it, the agent's brief reads it
#   device_report   the same for part device; empty in part checks
#   checks_evidence (part checks) the evidence as JSON, for part device's EVIDENCE; the list of
#                   proof tests is in it, so part device needs no gh call
#   proof_tests     (part checks) the listed tests as a JSON array of {file, name, state, why},
#                   for check-proof.sh; empty when the PR lists none
#   device_proof_tests  the same for part device; empty in part checks
#   verified_sha_script (part checks) verified-sha.sh's path when there is no checks_report, for a
#                   repo whose verify-recipe.md still runs it (#4022)
#   ci_evidence     (with SPLIT) the wait step's evidence as JSON, for the checks step's
#                   CI_EVIDENCE, when it hands over; else empty
# Progress lines on stderr (#4329) while it waits, and the command's own while it runs.
#
# Env: PART, SPLIT, HEAD_SHA, PR_NUMBER, BASE_BRANCH, MERGED_FROM (the head before a base merge, or
# empty: the files changed since count as changed too), EVIDENCE, CI_EVIDENCE, DRY_RUN; VERIFY_CONFIG
# overrides the config path, VERIFY_CONFIG_CONDUCTOR the command (tests), ACCEPTANCE_CI_WAIT,
# ACCEPTANCE_CI_GRACE and ACCEPTANCE_CI_POLL (default 30) the wait.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)" || exit 1
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-criteria-proof.sh
source "$(lib_path lib-criteria-proof.sh)" || exit 1
# shellcheck source=lib-disk-full.sh
source "$(lib_path lib-disk-full.sh)" || exit 1

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# A check failed on a full disk (#4449): an error, with no report, so no fix agent starts.
disk_full() {
  fail "the disk is full (No space left on device) while the checks ran; nothing was recorded and no fix was tried: free disk space, then resume the run, which runs the checks again"
}
sig_exit() { case "$1" in 129 | 130 | 143) exit 143 ;; esac; } # RC: a signal stopped it (#4767)

PART="${PART:-}"
case "${PART}" in checks | device) ;; *) fail "PART must be checks or device, got '${PART}'" ;; esac
SPLIT="${SPLIT:-}"
case "${SPLIT}" in "" | wait | run) ;; *) fail "SPLIT must be empty, wait or run, got '${SPLIT}'" ;; esac
[ -z "${SPLIT}" ] || [ "${PART}" = "checks" ] || fail "SPLIT is for PART checks only"
FROM="${MERGED_FROM:-}"
BASE="${BASE_BRANCH:-}"
CI_WAIT="${ACCEPTANCE_CI_WAIT:-1800}"
CI_GRACE="${ACCEPTANCE_CI_GRACE:-300}"
CI_POLL="${ACCEPTANCE_CI_POLL:-30}"
# The tests listed as proof, and their states (JSON); empty: none listed.
PROOF_LIST=""
PROOF_STATES=""

# emit MARKERS(JSON) CONTEXT SUITE_REPORT REPORT(Markdown) EVIDENCE [CI_EVIDENCE]
emit() {
  local out helper=""
  [ -n "$4" ] || helper=$(lib_path verified-sha) || helper=""
  out=$(jq -n --arg part "${PART}" --argjson markers "$1" --arg ctx "$2" --arg suite "$3" \
    --arg report "$4" --arg evidence "$5" --arg helper "${helper}" --arg proof "${PROOF_STATES}" \
    --arg split "${SPLIT}" --arg ci "${6:-}" '
    {markers: $markers, context: $ctx, suite_report: $suite}
    + if $part == "checks" then
        {checks_report: $report, device_report: "", checks_evidence: $evidence, verified_sha_script: $helper,
         proof_tests: $proof, device_proof_tests: ""}
      else {device_report: $report, device_proof_tests: $proof} end
    + if $split == "" then {} else {ci_evidence: $ci} end') \
    || fail "could not write the checks' result"
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${out}"
  exit 0
}

[ "${DRY_RUN:-}" != "true" ] || emit '[]' "dry run: would run the ${PART} of .conductor/verify.toml that haven't run on this commit" "" "" ""
[ -f "${VERIFY_CONFIG:-.conductor/verify.toml}" ] \
  || emit '[]' "No .conductor/verify.toml, so no check runs before the acceptance verification." "" "" ""

[ -n "${BASE}" ] || fail "no base branch"
[[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{7,40}$ ]] || fail "no valid head SHA"
[ -z "$(git status --porcelain)" ] \
  || refuse "the worktree has uncommitted changes, so the checks can't run on ${HEAD_SHA:0:7}: $(dirty_files)"
HEAD=$(git rev-parse HEAD) || fail "could not read the local HEAD"
[ "${HEAD}" = "${HEAD_SHA}" ] \
  || fail "the local HEAD ${HEAD:0:7} is not the PR head ${HEAD_SHA:0:7}, so the checks would test something else"

work=$(mktemp -d "${TMPDIR:-/tmp}/acceptance-checks.XXXXXX") || fail "could not create a temp dir"
trap 'rm -rf "${work}"' EXIT

# Where CI's report and lists go: kept for the checks step after a wait step, else this step's.
CI_ROOT="${work}"
if [ "${SPLIT}" = "wait" ]; then
  gitdir=$(git rev-parse --absolute-git-dir) || fail "could not find the git dir"
  rm -rf "${gitdir}/conductor-acceptance-ci" || fail "could not clear ${gitdir}/conductor-acceptance-ci"
  CI_ROOT="${gitdir}/conductor-acceptance-ci/${HEAD}"
fi
# 1: take a pending CI result as it is, without waiting (the checks step's fallback).
CI_NOWAIT=0

# --- The command -----------------------------------------------------------------------------

# smoke-workflows is found here, so a repo's override of it applies, as in verify.sh.
if smoke=$(lib_path smoke-workflows 2>&1); then
  export VERIFY_SMOKE_SCRIPT="${smoke}"
  unset VERIFY_SMOKE_LOOKUP_ERROR
else
  export VERIFY_SMOKE_LOOKUP_ERROR="${smoke}"
  unset VERIFY_SMOKE_SCRIPT
fi

cmd=()
[ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ] || read -ra cmd <<< "${VERIFY_CONFIG_CONDUCTOR}"
[ "${#cmd[@]}" -gt 0 ] || cmd=(conductor)
OLD=0
prc=0
probe=$("${cmd[@]}" pipeline acceptance-checks --help 2>&1) || prc=$?
sig_exit "${prc}"
if [ "${prc}" -ne 0 ]; then
  case "${probe}" in
    *"unrecognized subcommand"*)
      "${cmd[@]}" pipeline verify --help > /dev/null 2>&1 \
        || { sig_exit $?; fail "\`${cmd[*]}\` has no \`pipeline acceptance-checks\`: install conductor 0.44.0 or later (./install-cli.sh)"; }
      OLD=1
      echo "WARNING: \`${cmd[*]}\` has no \`pipeline acceptance-checks\` (conductor older than 0.44.0); running the whole \`pipeline verify\` instead, with nothing skipped" >&2 ;;
    *) fail "\`${cmd[*]}\` failed probing for \`pipeline acceptance-checks\`: ${probe:0:500}" ;;
  esac
fi

# run_checks OUT ARGS... — the command, its JSON in OUT; its progress and warnings pass through.
run_checks() {
  local out="$1" rc=0
  shift
  local a=(--part "${PART}" --base "${BASE}" --evidence "${work}/evidence.json")
  [ -z "${FROM}" ] || a+=(--since "${FROM}")
  "${cmd[@]}" pipeline acceptance-checks "${a[@]}" "$@" > "${out}" || rc=$?
  sig_exit "${rc}"
  [ "${rc}" -ne "${DISK_FULL_EXIT}" ] || disk_full
  [ "${rc}" -eq 0 ] || fail "the checks could not run (conductor pipeline acceptance-checks exited ${rc}; see the step's log)"
  jq -e '(.checks | type == "array") and (.passed | type == "boolean")' "${out}" > /dev/null 2>&1 \
    || fail "conductor pipeline acceptance-checks printed no readable result"
}

# run_verify OUT — the same result from an older conductor's `pipeline verify`, all stages.
run_verify() {
  local rc=0 script
  script=$(lib_path verify) || fail "the verify script was not found"
  # Only the whole run counts: no stage, summary or deferral from the caller's environment.
  (unset VERIFY_STAGE VERIFY_SUMMARY VERIFY_DEFER
    export FEATURE_BASE_BRANCH="${BASE}"
    lib_run "${script}") > "${work}/verify.out" || rc=$?
  sig_exit "${rc}"
  [ "${rc}" -ne "${DISK_FULL_EXIT}" ] || disk_full
  [ "${rc}" -eq 0 ] || fail "the checks could not run (conductor pipeline verify exited ${rc}; see the step's log)"
  sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' "${work}/verify.out" | sed '1d;$d' \
    | jq -e --arg head "${HEAD}" '
      if (.checks | type) != "array" or (.passed | type) != "boolean" then error("no result") else . end
      | . as $r
      | {passed, device_left: [], skip: "", ci_base: "",
         checks: [.checks[] | {name, status, commit: $head, url: "", source: "ran",
           summary: (.summary // ""), detail: "", tests: [],
           reason: "this conductor is older than 0.44.0"}]}
      # verify has one text and one list of failing tests for all checks: the first failed one gets them.
      | (first(.checks | to_entries[] | select(.value.status == "fail") | .key) // null) as $i
      | if $i == null then . else
          .checks[$i].detail = ($r.context // "") | .checks[$i].tests = ($r.failures // []) end
      # Never a pass without a check, or beside a failed one.
      | if .passed and any(.checks[]; .status == "fail") then error("passed with a failed check") else . end
      | if (.passed | not) and all(.checks[]; .status != "fail") then
          .checks += [{name: "verify", status: "fail", commit: $head, url: "", source: "ran", reason: "",
            summary: "verify failed", detail: ($r.context // ""), tests: []}] else . end
      | if .checks == [] then .skip = (($r.context // "") | sub("^PASS: "; "")) else . end' > "$1" \
    || fail "conductor pipeline verify printed no readable result"
}

# --- What already ran on this commit ----------------------------------------------------------

# evidence VERIFIED(JSON) NOTE CI(JSON) NOTE — write the evidence file.
evidence() {
  jq -cn --arg head "${HEAD}" --argjson verified "$1" --arg vn "$2" --argjson ci "$3" --arg cn "$4" \
    '{head: $head, verified: $verified, verified_note: $vn, ci: $ci, ci_note: $cn}' \
    > "${work}/evidence.json" || fail "could not write the evidence"
}

VERIFIED=null
VERIFIED_NOTE=""
CI=null
CI_NOTE=""
TRUSTED=0

read_verified() {
  local out rc=0 sha
  if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
    VERIFIED_NOTE="no PR number was given, so nothing says what already ran"
    CI_NOTE="${VERIFIED_NOTE}"
    return 0
  fi
  out=$(lib_run "$(lib_path verified-sha)" --pr "${PR_NUMBER}" --head "${HEAD}") || rc=$?
  if [ "${rc}" -gt 1 ] || ! jq -e 'type == "object"' <<< "${out}" > /dev/null 2>&1; then
    VERIFIED_NOTE="the PR could not be read, so nothing says what already ran"
    CI_NOTE="${VERIFIED_NOTE}"
    return 0
  fi
  case "$(jq -r '.trusted | tostring' <<< "${out}")" in
    true) TRUSTED=1 ;;
    false)
      VERIFIED_NOTE="the PR is from a fork, whose record and CI don't count"
      CI_NOTE="${VERIFIED_NOTE}"
      return 0
      ;;
    *)
      VERIFIED_NOTE="verified-sha doesn't say whether the PR is from a fork"
      CI_NOTE="${VERIFIED_NOTE}"
      return 0
      ;;
  esac
  sha=$(jq -r '.verified_sha // ""' <<< "${out}")
  if [ "$(jq -r '.match' <<< "${out}")" = "true" ]; then
    VERIFIED=$(jq -c 'if (.passed | type) == "array" then .passed else null end' <<< "${out}")
    [ "${VERIFIED}" != null ] || VERIFIED_NOTE="verified-sha doesn't list the checks verify passed"
  elif [ -n "${sha}" ]; then
    VERIFIED_NOTE="verify last passed on ${sha:0:7}, not on this commit"
  else
    VERIFIED_NOTE="the PR body has no verify record"
  fi
}

# wanted_ci LEFT(JSON array) — print the names worth waiting for, as a JSON array: the `ran:`
# steps of the checkout's workflows that are left to run, and "tests" for the passed-tests list
# when a crate's tests are. null when there is none and no workflow declares a `ran:` step: then
# CI can't fail a check either (#4780).
wanted_ci() {
  local f files=() tests=false
  for f in .github/workflows/*.yml .github/workflows/*.yaml; do
    [ ! -f "${f}" ] || files+=("${f}")
  done
  if [ "${#files[@]}" -eq 0 ]; then
    echo null
    return 0
  fi
  ! grep -qhE "^[[:space:]]*(-[[:space:]]+)?name:[[:space:]]*[\"']?passed-tests[\"']?[[:space:]]*(#.*)?\$" "${files[@]}" \
    || tests=true
  sed -nE "s/^[[:space:]]*(-[[:space:]]+)?name:[[:space:]]*[\"']ran: (.*)[\"'][[:space:]]*(#.*)?\$/\\2/p" "${files[@]}" \
    | jq -cRn --argjson left "$1" --argjson tests "${tests}" '
      [inputs] as $ran
      | (([$left[] | select(. as $n | $ran | any(.[]; . == $n))] | unique)
        + if $tests and ($left | any(.[]; startswith("cargo nextest -p "))) then ["tests"] else [] end)
      | if . == [] and ($ran | length) == 0 then null else . end'
}

# unsettled WANTED REPORT-FILE — print the wanted names CI has no result for yet (JSON array).
unsettled() {
  jq -c --argjson w "$1" '. as $r | [$w[]
    | select(if . == "tests" then $r.tests.result == "pending"
             else ($r.checks[.].result // "pending") == "pending" end)]' "$2"
}

wait_progress() { # WANTED UNSETTLED
  jq -rn --argjson w "$1" --argjson u "$2" '"<<<PROGRESS>>> " + ({
    doing: ("waiting for CI: " + ($u[0:3] | join(", "))
      + (if ($u | length) > 3 then " and \(($u | length) - 3) more" else "" end))[0:200],
    done: (($w | length) - ($u | length)), total: ($w | length)} | tojson)' >&2 2>/dev/null || true
}

read_ci() { # WANTED
  local wanted="$1" start now dir left errors=0 script last=""
  local limit="${CI_WAIT}" grace="${CI_GRACE}"
  [ "${CI_NOWAIT}" -eq 0 ] || { limit=0; grace=0; }
  script=$(lib_path ci-check-result) || { CI_NOTE="ci-check-result was not found"; return 0; }
  mkdir -p "${CI_ROOT}" || fail "could not create ${CI_ROOT}"
  start=$(date +%s)
  while :; do
    now=$(date +%s)
    dir=$(mktemp -d "${CI_ROOT}/ci.XXXXXX") || fail "could not create a temp dir"
    left="${wanted}"
    if lib_run "${script}" --report "${HEAD}" --dir "${dir}" \
      && jq -e '(.checks | type) == "object" and (.tests | type) == "object"' "${dir}/report.json" > /dev/null 2>&1; then
      errors=0
      # Only the newest answer is kept: CI's lists can be large.
      [ -z "${last}" ] || rm -rf "${last}"
      last="${dir}"
      CI=$(jq -c '{base: (.base // ""), checks, tests}' "${dir}/report.json")
      CI_NOTE=""
      [ "$(jq -r '.complete' "${dir}/report.json")" != "true" ] || return 0
      left=$(unsettled "${wanted}" "${dir}/report.json") || left="${wanted}"
      [ "${left}" != '[]' ] || return 0
      if [ "$(jq -r '.runs // 0' "${dir}/report.json")" = 0 ] && [ $((now - start)) -ge "${grace}" ]; then
        CI=null
        CI_NOTE="CI has no run on this commit"
        return 0
      fi
    else
      rm -rf "${dir}"
      errors=$((errors + 1))
      echo "WARNING: could not read CI's results for ${HEAD:0:7} (try ${errors})" >&2
      if [ "${errors}" -ge 3 ]; then
        CI=null
        CI_NOTE="CI's results could not be read"
        return 0
      fi
      # Without a wait an unreadable answer is still tried 3 times.
      if [ "${CI_NOWAIT}" -eq 1 ] && [ "${CI}" = null ]; then
        sleep "${CI_POLL}"
        continue
      fi
    fi
    if [ $((now - start)) -ge "${limit}" ]; then
      [ "${CI}" != null ] || CI_NOTE="CI's results could not be read"
      echo "CI has no result yet for $(jq -r 'join(", ")' <<< "${left}") after $((now - start)) s; what needs them runs here" >&2
      return 0
    fi
    wait_progress "${wanted}" "${left}"
    sleep "${CI_POLL}"
  done
}

# read_proof — set PROOF_LIST from the PR body. A PR gh can't read, or from a fork, has no list:
# the agent then checks every criterion itself.
read_proof() {
  local view
  [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || return 0
  if ! view=$(gh_retry gh pr view "${PR_NUMBER}" --json body,isCrossRepository); then
    echo "WARNING: could not read PR #${PR_NUMBER}, so the tests it lists as proof aren't looked at" >&2
    return 0
  fi
  [ "$(jq -r '.isCrossRepository == false' <<< "${view}" 2>/dev/null)" = "true" ] || return 0
  PROOF_LIST=$(proof_from_body "$(jq -r '.body // ""' <<< "${view}")" \
    | jq -c '[.[].tests[]] | unique | if length == 0 then empty else . end') || PROOF_LIST=""
}

# unknown_proof WHY — the states when this conductor can't tell them.
unknown_proof() {
  [ -n "${PROOF_LIST}" ] || return 0
  echo "WARNING: the tests the PR lists as proof can't be looked up: $1" >&2
  PROOF_STATES=$(jq -c --arg why "$1" 'map(. + {state: "unknown", why: $why})' <<< "${PROOF_LIST}") \
    || PROOF_STATES=""
}

# handover CONTEXT LIST-FILE — the wait step's end when checks are left: the evidence for the
# checks step, and device_checks_left from the list (the checks step computes the same).
handover() {
  local markers='["checks_left"]' ci
  if [ -n "${2:-}" ] && [ "$(jq -r '(.device_left // []) | length' "$2")" -gt 0 ]; then
    markers='["checks_left","device_checks_left"]'
  fi
  ci=$(jq -c . "${work}/evidence.json") || fail "could not pass on the evidence"
  emit "${markers}" "$1" "" "" "" "${ci}"
}

# usable_ci_evidence — CI_EVIDENCE is the wait step's evidence for this commit, and the files of
# CI's test lists it names are still there.
usable_ci_evidence() {
  [ -n "${CI_EVIDENCE:-}" ] || return 1
  jq -e --arg head "${HEAD}" 'type == "object" and .head == $head' <<< "${CI_EVIDENCE}" > /dev/null 2>&1 || return 1
  local f
  while IFS= read -r f; do
    [ -f "${f}" ] || return 1
  done < <(jq -r '.ci.tests // {} | .passed_file, .failed_file | select(type == "string")' <<< "${CI_EVIDENCE}")
  return 0
}

# rust_proof — the PR lists a Rust test as proof: answering it can list the tests, which builds.
rust_proof() {
  [ -n "${PROOF_LIST}" ] && jq -e 'any(.[]; (.file // "") | endswith(".rs"))' <<< "${PROOF_LIST}" > /dev/null 2>&1
}

# gather — verify's record, then CI's results, also when nothing is left: a `ran:` step CI failed
# fails its check even when verify passed it (#4780). It waits only for what is left; with nothing
# left it takes CI's first answer. Writes the evidence, and the list in list.json when the PR's
# record and CI count; READ_CI says whether CI was read.
READ_CI=0
LEFT='[]'
gather() {
  read_verified
  evidence "${VERIFIED}" "${VERIFIED_NOTE}" null "${CI_NOTE}"
  [ "${TRUSTED}" -eq 1 ] || return 0
  run_checks "${work}/list.json" --list
  LEFT=$(jq -c '(.left // []) + (.device_left // [])' "${work}/list.json")
  WANTED=$(wanted_ci "${LEFT}") || fail "could not read the repo's workflows"
  if [ "${WANTED}" = null ]; then
    [ "${LEFT}" = '[]' ] || CI_NOTE="no CI workflow reports it (no \`ran:\` step)"
  else
    read_ci "${WANTED}"
    READ_CI=1
  fi
  evidence "${VERIFIED}" "${VERIFIED_NOTE}" "${CI}" "${CI_NOTE}"
}

[ "${PART}" = "device" ] || read_proof

if [ "${OLD}" -eq 1 ]; then
  # Part checks ran the device stage too, and never emits device_checks_left.
  [ "${PART}" = "checks" ] || emit '[]' "The device checks ran with the others (conductor older than 0.44.0)." "" "" ""
  evidence null "this conductor is older than 0.44.0" null "this conductor is older than 0.44.0"
  [ "${SPLIT}" != "wait" ] \
    || handover "This conductor is older than 0.44.0: the checks step runs the whole verify on ${HEAD:0:7}."
elif [ "${SPLIT}" = "run" ]; then
  if usable_ci_evidence; then
    printf '%s\n' "${CI_EVIDENCE}" > "${work}/evidence.json" || fail "could not write the evidence"
  else
    echo "WARNING: no usable evidence from the wait step (CI_EVIDENCE), so verify's record and CI are read again, without waiting" >&2
    CI_NOWAIT=1
    gather
  fi
elif [ "${PART}" = "device" ]; then
  # The evidence of part checks; without it (an older workflow, a hand run) every check runs.
  if [ -z "${EVIDENCE:-}" ] || ! jq -e 'type == "object"' <<< "${EVIDENCE:-}" > /dev/null 2>&1; then
    evidence null "nothing says what already ran on this commit" null "nothing says what already ran on this commit"
  else
    printf '%s\n' "${EVIDENCE}" > "${work}/evidence.json" || fail "could not write the evidence"
    PROOF_LIST=$(jq -c '.proof // empty | select(type == "array" and length > 0)' "${work}/evidence.json") \
      || PROOF_LIST=""
  fi
else
  gather
  if [ "${SPLIT}" = "wait" ]; then
    [ "${TRUSTED}" -eq 1 ] \
      || handover "Neither verify's record nor CI counts on ${HEAD:0:7} (${VERIFIED_NOTE}): the checks step runs every check that no earlier step here passed on it."
    # With CI's results, the checks still left; the last list holds when CI wasn't read, or when
    # nothing was left (CI's results only take checks off it).
    [ "${READ_CI}" -eq 0 ] || [ "${LEFT}" = '[]' ] || run_checks "${work}/list.json" --list
    if [ "$(jq -r '(.left // []) | length' "${work}/list.json")" -gt 0 ]; then
      handover "Left for the checks step on ${HEAD:0:7}: $(jq -r '.left | join(", ")' "${work}/list.json")." "${work}/list.json"
    fi
    if rust_proof; then
      handover "Nothing is left to run on ${HEAD:0:7}, but the PR lists a Rust test as proof, which the checks step looks up." "${work}/list.json"
    fi
    # Nothing is left: the run below runs nothing, and this step ends the checks.
  fi
fi

# --- Run what is left ---------------------------------------------------------------------------

if [ "${OLD}" -eq 1 ]; then
  run_verify "${work}/result.json"
  unknown_proof "this conductor is older than 0.44.0"
elif [ -z "${PROOF_LIST}" ]; then
  run_checks "${work}/result.json"
else
  case "${probe}" in
    *--proof-tests*)
      printf '%s\n' "${PROOF_LIST}" > "${work}/proof.json" || fail "could not write the proof tests"
      run_checks "${work}/result.json" --proof-tests "${work}/proof.json"
      PROOF_STATES=$(jq -c '.proof_tests // [] | if length == 0 then empty else . end' "${work}/result.json") \
        || PROOF_STATES="" ;;
    *)
      run_checks "${work}/result.json"
      unknown_proof "this conductor's \`pipeline acceptance-checks\` has no --proof-tests" ;;
  esac
fi

REPORT=$(jq -r '
  def cell: gsub("[\r\n]+"; " ") | gsub("\\|"; "\\|") | if length > 300 then .[0:300] + "…" else . end;
  def code: "`" + (gsub("`"; "\u0027") | cell) + "`";
  def why:
    if .status == "not_run" then "not run: " + .reason
    elif .status == "skipped" then .summary
    elif .source == "ran" then .summary + (if .reason == "" then "" else "; ran here: " + .reason end)
    elif .url != "" then .summary + " ([job](" + .url + "))"
    else .summary end;
  if (.checks | length) == 0 then
    "No check of `.conductor/verify.toml` applies to this change" + (if (.skip // "") == "" then "." else ": " + .skip end)
  else
    "| Check | Result | Commit | Why |\n| --- | --- | --- | --- |\n"
    + ([.checks[]
        | "| \(.name | code) | \({pass: "passed", fail: "**failed**", skipped: "skipped", not_run: "not run"}[.status] // .status) | "
          + (if .commit == "" then "" else "`" + .commit[0:7] + "`" end) + " | \(why | cell) |"] | join("\n"))
    + (if (.ci_base // "") != "" and any(.checks[]; .source == "ci")
       then "\n\nCI ran on the merge of this commit with the base commit `" + .ci_base[0:7] + "`." else "" end)
  end' "${work}/result.json") || fail "could not build the checks' report"

counts=$(jq -r '
  [.checks[]] as $c
  | def n(s): [$c[] | select(.source == s)] | length;
  "\(n("ran")) ran here, \(n("verify")) passed in verify on this commit, "
  + (if n("earlier_step") > 0 then "\(n("earlier_step")) passed in an earlier step on this commit, " else "" end)
  + "\(n("ci")) taken from CI"' \
  "${work}/result.json")
CONTEXT="Checks (${PART}) on ${HEAD:0:7}: ${counts}."

EVIDENCE_OUT=""
MARKERS='[]'
if [ "${PART}" = "checks" ]; then
  # Without the test lists, which are files of this step; with the proof tests, for part device.
  EVIDENCE_OUT=$(jq -c --argjson proof "${PROOF_LIST:-null}" '
      (if .ci then .ci.tests = {} else . end) + (if $proof then {proof: $proof} else {} end)' "${work}/evidence.json") \
    || fail "could not pass on the evidence"
  if [ "$(jq -r '(.device_left // []) | length' "${work}/result.json")" -gt 0 ]; then
    MARKERS='["device_checks_left"]'
    CONTEXT="${CONTEXT} Left for the device step: $(jq -r '.device_left | join(", ")' "${work}/result.json")."
  fi
fi

if [ "$(jq -r '.passed' "${work}/result.json")" = "true" ]; then
  emit "${MARKERS}" "${CONTEXT}" "" "${REPORT}" "${EVIDENCE_OUT}"
fi

# The step's log keeps the whole detail; the report has it too, cut.
jq -r '.checks[] | select(.status == "fail") | "\(.name) failed on \(.commit[0:7]): \(.summary)\n\(.detail)\n"' \
  "${work}/result.json" >&2
FAILED=$(jq -r '
  def names: if (.tests | length) == 0 then "" else
    ", failing tests: " + (.tests[0:10] | join(", ")) + (if (.tests | length) > 10 then " and \((.tests | length) - 10) more" else "" end) end;
  [.checks[] | select(.status == "fail") | "\(.name) (\(.summary))\(names)"] | join("; ")' "${work}/result.json")
SUITE_REPORT=$(jq -c --arg sha "${HEAD:0:7}" --arg failed "${FAILED}" '
  {verified: false, suite_failure: true, source: "acceptance-checks", issues: [], criteria: [],
   checks: [.checks[] | select(.status == "pass" or .status == "fail")
     | if .status == "pass" then {command: .name, result: "pass", excerpt: .summary}
       else {command: .name, result: "fail",
             tests: ((.tests[0:50] | join(", ")) + (if (.tests | length) > 50 then " and \((.tests | length) - 50) more" else "" end)),
             excerpt: ((.summary + "\n" + .detail) | if length > 4000 then .[0:4000] + " [...]" else . end)} end],
   summary: "A check failed on \($sha), so the acceptance criteria weren\u0027t checked: \($failed).",
   defects: []}' "${work}/result.json") || fail "could not build the failure report"
MARKERS=$(jq -c '["suites_failed"] + .' <<< "${MARKERS}")
emit "${MARKERS}" "${CONTEXT} FAILED: ${FAILED}." "${SUITE_REPORT}" "${REPORT}" "${EVIDENCE_OUT}"

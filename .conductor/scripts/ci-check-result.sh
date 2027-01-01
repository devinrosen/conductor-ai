#!/usr/bin/env bash
# ci-check-result.sh — reads a CI check's result for one commit, so a verify recipe can take a
# check from CI instead of running it again (#3684).
#
# Usage: ci-check-result.sh <sha> <check name> [<step name>]
#        ci-check-result.sh --report <full sha> --dir <empty folder>
#
# The first form:
# Takes the newest check run named <check name> on <sha> (a re-run creates a new one, with a
# higher id), so a cancelled run with a newer one after it doesn't count (#4775). With a <step name>, the result comes from the conclusion of the job's step whose
# name equals or starts with it: a job whose steps are all gated on a path filter reports
# `success` even when it ran nothing, so only the step tells "ran and passed" from "skipped".
#
# Prints one line on stdout:
#   result=<pass|fail|skipped|pending|missing> check="<name>" step="<step>" sha=<sha7> url=<job url>
# (url is empty when there is no check run), and a short reason on stderr.
#
# Exit codes:
#   0  pass: the check (and step) ran and passed on <sha>
#   1  fail: it ran and failed (failure, cancelled, timed out, ...)
#   3  not usable: skipped, still pending, or missing (no such check run, or no such step);
#      CI gives no evidence for this commit, so verify locally
#   2  bad usage or an unreadable gh response
#
# The second form (#4364) reports everything CI says it ran on the commit, for
# acceptance-checks.sh. A repo's workflow says so with two conventions (pipeline/README.md, "What
# CI already ran"): a step named `ran: <verify's name of the check>` right after the step that
# runs the check, with the same `if:`; and an artifact `passed-tests` holding passed-tests.txt
# and failed-tests.txt, one `<nextest binary ID> <test name>` per line. An optional artifact
# `ci-base` holds a file `ci-base` with the base commit the head was merged with.
# It takes the newest Actions run of each workflow and writes to <folder>:
#   report.json  {"sha", "runs": N, "complete": bool, "base": "<sha>"|"",
#                 "checks": {"<name>": {"result": "pass"|"fail"|"pending"|"not_run", "job", "url"}},
#                 "tests": {"result": "pass"|"missing"|"pending"|"unreadable", "note", "job",
#                           "url", "passed_file", "failed_file"}}
#   passed-tests.txt, failed-tests.txt  the lists, when tests.result is pass (they may be empty)
# complete: at least one run exists and every run has finished. A `ran:` step that succeeded is a
# pass. One that didn't run counts as failed when the nearest step before it that isn't a `ran:`
# step failed or timed out, else as not_run. For a name in several jobs: fail, then pass, then
# pending, then not_run. A list that can't be read, or has a line that isn't a test, proves
# nothing (unreadable). A job that is still queued has no steps, so its names are absent.
# Exit codes: 0 with a report, 2 on bad usage or an unreadable gh response.
#
# The repository is GH_REPO when set, else `gh repo view`.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"

err() { printf 'ci-check-result: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 2; }

resolve_repo() {
  REPO="${GH_REPO:-}"
  if [ -z "${REPO}" ]; then
    REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || err "could not resolve the repository"
  fi
  [ -n "${REPO}" ] || err "could not resolve the repository"
}

# --- The second form: the report -------------------------------------------------------------

# usable RUN NAME ARTIFACTS — print the id of RUN's artifact NAME when it belongs to the run's
# current attempt: a re-run keeps the earlier attempt's artifacts until it uploads its own.
usable() {
  jq -r --arg n "$2" --argjson run "$1" \
    '[(.artifacts // [])[] | select(.name == $n and (.expired | not))
      | select($run.status == "completed" or (.created_at // "") >= ($run.run_started_at // ""))]
     | sort_by(.id) | last | .id // empty' <<< "$3"
}

# good_list FILE — every line is `<binary ID> <test name>`; an empty file is a valid list.
good_list() {
  [ -f "$1" ] && [ ! -L "$1" ] || return 1
  ! LC_ALL=C grep -qvE '^[^[:space:]]+ .*[^[:space:]].*$' "$1"
}

report_all() { # SHA DIR
  local sha="$1" dir="$2" runs run id jobs arts artifact got base="" tests="" n=0 pending=0
  [[ "${sha}" =~ ^[0-9a-f]{40}$ ]] || err "--report needs a full commit SHA: '${sha}'"
  [ -d "${dir}" ] || err "not a folder: '${dir}'"
  dir=$(cd "${dir}" && pwd) || err "can't read '${dir}'"
  resolve_repo
  : > "${dir}/jobs.jsonl" || err "can't write to '${dir}'"
  runs=$(gh_retry gh api "repos/${REPO}/actions/runs?head_sha=${sha}&per_page=100") \
    || err "could not list the workflow runs of ${sha:0:7}"
  runs=$(jq -c '[(.workflow_runs // error("no workflow_runs"))[]
      | {id, workflow_id, name, status, html_url, run_started_at}]
    | group_by(.workflow_id) | map(max_by(.id)) | sort_by(-.id)' <<< "${runs}" 2>/dev/null) \
    || err "unreadable workflow runs for ${sha:0:7}"
  while IFS= read -r run; do
    [ -n "${run}" ] || continue
    n=$((n + 1))
    id=$(jq -r '.id' <<< "${run}")
    [[ "${id}" =~ ^[0-9]+$ ]] || err "a workflow run of ${sha:0:7} has no id"
    [ "$(jq -r '.status // ""' <<< "${run}")" = "completed" ] || pending=1
    jobs=$(gh_retry gh api --paginate "repos/${REPO}/actions/runs/${id}/jobs?filter=latest&per_page=100") \
      || err "could not list the jobs of run ${id}"
    jq -c '(.jobs // error("no jobs"))[]
      | {name, html_url, status, steps: [(.steps // [])[] | {name, conclusion}]}' \
      <<< "${jobs}" >> "${dir}/jobs.jsonl" 2>/dev/null || err "unreadable jobs of run ${id}"
    arts=$(gh_retry gh api "repos/${REPO}/actions/runs/${id}/artifacts?per_page=100") \
      || err "could not list the artifacts of run ${id}"
    jq -e '.artifacts | type == "array"' <<< "${arts}" > /dev/null 2>&1 \
      || err "unreadable artifacts of run ${id}"
    if [ -z "${base}" ] && [ -n "$(usable "${run}" ci-base "${arts}")" ]; then
      got="${dir}/base-${id}"
      mkdir "${got}" || err "can't write to '${dir}'"
      if gh_retry gh run download "${id}" -R "${REPO}" -n ci-base -D "${got}" > /dev/null; then
        base=$(head -c 100 "${got}/ci-base" 2>/dev/null | tr -d '[:space:]') || base=""
        [[ "${base}" =~ ^[0-9a-f]{40}$ ]] || base=""
      fi
    fi
    artifact=$(usable "${run}" passed-tests "${arts}")
    if [ -z "${tests}" ] && [ -n "${artifact}" ]; then
      got="${dir}/tests-${id}"
      mkdir "${got}" || err "can't write to '${dir}'"
      if ! gh_retry gh run download "${id}" -R "${REPO}" -n passed-tests -D "${got}" > /dev/null; then
        tests=$(jq -c '{result: "unreadable", note: "the list of tests CI passed could not be downloaded", job: (.name // ""), url: (.html_url // "")}' <<< "${run}")
      elif good_list "${got}/passed-tests.txt" && good_list "${got}/failed-tests.txt"; then
        cp "${got}/passed-tests.txt" "${got}/failed-tests.txt" "${dir}/" || err "can't write to '${dir}'"
        tests=$(jq -c --arg d "${dir}" '{result: "pass", note: "", job: (.name // ""), url: (.html_url // ""),
          passed_file: ($d + "/passed-tests.txt"), failed_file: ($d + "/failed-tests.txt")}' <<< "${run}")
      else
        tests=$(jq -c '{result: "unreadable", note: "the list of tests CI passed misses a file or has a line that is not a test", job: (.name // ""), url: (.html_url // "")}' <<< "${run}")
      fi
    fi
  done < <(jq -c '.[]' <<< "${runs}")
  if [ -z "${tests}" ]; then
    if [ "${pending}" -eq 1 ]; then
      tests='{"result":"pending"}'
    else
      tests='{"result":"missing"}'
    fi
  fi
  jq -n --arg sha "${sha}" --arg base "${base}" --argjson n "${n}" --argjson pending "${pending}" \
    --argjson tests "${tests}" --slurpfile jobs "${dir}/jobs.jsonl" '
    def is_ran: (.name // "") | startswith("ran: ");
    def rank: {"fail": 0, "pass": 1, "pending": 2, "not_run": 3}[.result];
    [ $jobs[] as $j | $j.steps as $steps | range($steps | length) as $i | $steps[$i]
      | select(is_ran)
      | ([$steps[0:$i][] | select(is_ran | not)] | last) as $check
      | {key: ((.name // "")[5:]),
         value: {result:
             (if .conclusion == "success" then "pass"
              elif (.conclusion // "") == "" and $j.status != "completed" then "pending"
              elif ($check.conclusion // "") as $c | ($c == "failure" or $c == "timed_out") then "fail"
              else "not_run" end),
           job: ($j.name // ""), url: ($j.html_url // "")}} ]
    | group_by(.key) | map({key: .[0].key, value: (map(.value) | min_by(rank))}) | from_entries
    | {sha: $sha, runs: $n, complete: ($n > 0 and $pending == 0), base: $base, checks: .,
       tests: ({note: "", job: "", url: "", passed_file: null, failed_file: null} + $tests)}' \
    > "${dir}/report.json" || err "could not write the report"
}

if [ "${1:-}" = "--report" ]; then
  [ $# -eq 4 ] && [ "$3" = "--dir" ] || err "usage: ci-check-result.sh --report <full sha> --dir <empty folder>"
  report_all "$2" "$4"
  exit 0
fi

# --- The first form: one check ---------------------------------------------------------------

[ $# -ge 2 ] && [ $# -le 3 ] || err "usage: ci-check-result.sh <sha> <check name> [<step name>]"
SHA="$1"
CHECK="$2"
STEP="${3:-}"
[[ "${SHA}" =~ ^[0-9a-f]{7,40}$ ]] || err "not a commit SHA: '${SHA}'"
[ -n "${CHECK}" ] || err "the check name is empty"

resolve_repo

report() { # RESULT URL REASON EXIT
  printf 'result=%s check="%s" step="%s" sha=%s url=%s\n' "$1" "${CHECK}" "${STEP}" "${SHA:0:7}" "$2"
  printf 'ci-check-result: %s\n' "$3" >&2
  exit "$4"
}

ENCODED=$(jq -rn --arg s "${CHECK}" '$s | @uri')
RUNS=$(gh_retry gh api "repos/${REPO}/commits/${SHA}/check-runs?check_name=${ENCODED}&per_page=100") \
  || err "could not list the check runs of ${SHA:0:7}"
RUN=$(printf '%s' "${RUNS}" | jq -c --arg n "${CHECK}" \
  '[(.check_runs // [])[] | select(.name == $n)] | sort_by(.id) | last // empty' 2>/dev/null) \
  || err "unreadable check runs for ${SHA:0:7}"

[ -n "${RUN}" ] || report missing "" "no '${CHECK}' check run on ${SHA:0:7}" 3

ID=$(printf '%s' "${RUN}" | jq -r '.id')
STATUS=$(printf '%s' "${RUN}" | jq -r '.status // ""')
CONCLUSION=$(printf '%s' "${RUN}" | jq -r '.conclusion // ""')
URL=$(printf '%s' "${RUN}" | jq -r '.html_url // ""')

[ "${STATUS}" = "completed" ] || report pending "${URL}" "'${CHECK}' is ${STATUS:-not completed} on ${SHA:0:7}" 3
case "${CONCLUSION}" in
  success) ;;
  skipped|neutral) report skipped "${URL}" "'${CHECK}' concluded ${CONCLUSION} on ${SHA:0:7}" 3 ;;
  *) report fail "${URL}" "'${CHECK}' concluded ${CONCLUSION:-with no conclusion} on ${SHA:0:7}" 1 ;;
esac

[ -n "${STEP}" ] || report pass "${URL}" "'${CHECK}' passed on ${SHA:0:7}" 0

[[ "${ID}" =~ ^[0-9]+$ ]] || err "check run of '${CHECK}' has no id"
JOB=$(gh_retry gh api "repos/${REPO}/actions/jobs/${ID}") || err "could not read job ${ID}"
STEP_CONCLUSION=$(printf '%s' "${JOB}" | jq -r --arg s "${STEP}" \
  '[(.steps // [])[] | select((.name // "") as $n | $n == $s or ($n | startswith($s)))] | first
   | if . == null then "<missing>" else (.conclusion // "") end' 2>/dev/null) \
  || err "unreadable job ${ID}"

case "${STEP_CONCLUSION}" in
  "<missing>") report missing "${URL}" "job ${ID} has no step named '${STEP}' (the job's steps changed?)" 3 ;;
  success) report pass "${URL}" "'${CHECK}' step '${STEP}' passed on ${SHA:0:7}" 0 ;;
  skipped) report skipped "${URL}" "'${CHECK}' step '${STEP}' was skipped on ${SHA:0:7} (the job reported success without running it)" 3 ;;
  "") report pending "${URL}" "'${CHECK}' step '${STEP}' has no conclusion yet" 3 ;;
  *) report fail "${URL}" "'${CHECK}' step '${STEP}' concluded ${STEP_CONCLUSION} on ${SHA:0:7}" 1 ;;
esac

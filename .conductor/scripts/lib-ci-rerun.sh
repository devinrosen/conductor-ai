#!/usr/bin/env bash
# Rerun a required check once when it failed on an infrastructure error (#4304).
# Source this file after lib-gh-retry.sh:
#   source "$(lib_path lib-ci-rerun.sh)"
#
# ci_rerun_failing FAILING_JSON HEAD
#   FAILING_JSON is the failing required checks as [{name, bucket, link}], HEAD the full commit
#   they ran on. Call it directly, never in $(...): it sets globals and keeps caches for the
#   process. It always returns 0 and sets:
#     CI_RERUN_VERDICT  refuse (the failure stands) or wait (poll the checks again: the failed
#                       jobs were rerun, or will be once their run has finished)
#     CI_RERUN_SUFFIX   " (rerun once after an infrastructure error)" when the run was rerun after
#                       one, else empty. The caller adds it to its refusal.
#     CI_RERUN_CONTEXT  one line for the step's context once this process reran something: the run,
#                       the job and the matched line. Never put it in a refusal: it holds log text.
#
# ci_judge_failing FAILING_JSON HEAD, ci_rerun_judged
#   The two halves of ci_rerun_failing, for a caller that looks at the judgement in between (#4730).
#   ci_judge_failing reruns nothing. It sets CI_RERUN_VERDICT and CI_RERUN_SUFFIX as above, and
#   CI_JUDGED_CHECKS to FAILING_JSON with `infrastructure_error` in each check: true when its run
#   qualifies, false when the failure stands, null when that can't be told yet or wasn't looked at
#   (another check's failure stands). ci_rerun_judged then reruns the runs that have finished. When
#   GitHub refuses one, it sets CI_RERUN_VERDICT to refuse.
#
# A run's failed jobs are rerun (`gh run rerun RUN --failed`) only when all of this holds:
# - Every failing check is a GitHub Actions job of a run on HEAD.
# - The run is on attempt 1. The attempt number is the count, so a rerun happens at most once per
#   head commit, whoever started it.
# - Every failed job of the run, required or not, failed on an infrastructure error: a line of its
#   failed steps' log, or of its failure annotations, matches CI_INFRA_RE, and none matches
#   CI_REAL_FAILURE_RE. A job that matches neither, and failed only because a job it needs failed
#   (such as a job that collects the results of others), is judged by that job. The `needs` come
#   from the workflow file at HEAD.
# - The run has finished: GitHub refuses to rerun one in progress, so until then the answer is wait.
# After a rerun GitHub can show the old check for a moment. A check whose job isn't in the run's
# latest attempt is such a leftover, and the answer is wait.
# A log that can't be read, or a rerun GitHub refuses, gives refuse with a note on stderr.
#
# Log text is untrusted: ci_rerun_safe_line makes it one short line that can't hold an output
# marker or the queue's sign-off phrase. gh's stderr is quoted only inside a `Note:` line, so
# gh_retry's gave-up line never starts a line here and the queue doesn't retry the merge on it.
# Bash 3.2 compatible; needs jq and awk.

# The infrastructure errors, matched without regard to case, by group.
# A failed or broken download:
CI_INFRA_RE='could not find EOCD|InvalidArchive|failed to download|spurious network error|unexpected EOF|unexpected end of file|curl: \((5|6|7|18|28|35|52|56|92)\)'
# DNS:
CI_INFRA_RE="${CI_INFRA_RE}|(could not|couldn't) resolve host|no such host|temporary failure in name resolution|ENOTFOUND|EAI_AGAIN"
# Connection and TLS:
CI_INFRA_RE="${CI_INFRA_RE}|connection (reset|refused|timed out)|ECONNRESET|ETIMEDOUT|network is unreachable|i/o timeout|TLS handshake|SSL_ERROR_SYSCALL"
# HTTP 429 and 5xx, never as a bare number:
CI_INFRA_RE="${CI_INFRA_RE}|(HTTP(/[0-9.]+)?( error)?|status( code)?|returned error)[]:=(\" ]*(429|5[0-9][0-9])([^0-9]|\$)|(429|5[0-9][0-9]):? (too many requests|internal server error|bad gateway|service unavailable|gateway time-?out)"
# A lost runner. Its log is often missing, so an annotation with this alone is enough:
CI_INFRA_RUNNER_RE='lost communication with the server|received a shutdown signal'
CI_INFRA_RE="${CI_INFRA_RE}|${CI_INFRA_RUNNER_RE}"
# Lines that don't count: a test's own local server, and a parser's "unexpected end of file".
CI_INFRA_SKIP_RE='localhost|127\.0\.0\.1|\[::1\]|(^|[^:[:alnum:]])::1([^:[:alnum:]]|$)|syntax ?error|while (parsing|looking for)'

# A test failure or a compile error, case-sensitive. One such line and the job is never rerun.
# Not here on purpose, because a failed download prints them too: "failed to run custom build
# command", "panicked at" and nextest's "error: command ... --no-run".
# Rust: rustc, cargo test, nextest, rustfmt.
CI_REAL_FAILURE_RE='error\[E[0-9]+\]|could not compile|test result: FAILED|error: test run failed|(^|[[:space:]])(FAIL|TIMEOUT|SIG[A-Z]+) \[|\.\.\. FAILED|^Diff in '
# The pipeline fixture suite, TypeScript, C-style compilers, Go, Xcode.
CI_REAL_FAILURE_RE="${CI_REAL_FAILURE_RE}|^FAIL  |error TS[0-9]+|:[0-9]+:[0-9]+: (fatal )?error:|--- FAIL:|\\*\\* (TEST|BUILD) FAILED \\*\\*"
# The summaries of jest and pytest, not "0 failed".
CI_REAL_FAILURE_RE="${CI_REAL_FAILURE_RE}|^[[:space:]]*(Tests|Test Suites):.*[^0-9][1-9][0-9]* failed|^=+ (.*[^0-9])?[1-9][0-9]* failed|^[1-9][0-9]* failed(,| in )"

# shellcheck disable=SC2034 # read by the scripts that source this file
CI_RERUN_VERDICT="refuse"
CI_RERUN_SUFFIX=""
CI_RERUN_CONTEXT=""
# shellcheck disable=SC2034
CI_JUDGED_CHECKS="[]"
_CI_READY_RUNS=()
_CI_SUFFIX_TEXT=" (rerun once after an infrastructure error)"
# How many times a missing log is read while its run is still in progress.
_CI_LOG_READS=3

# Per process: whether gh takes --allow-escape-sequences, "JOB<TAB>VERDICT<TAB>LINE" for each
# judged job, one JOB per failed log read, the runs rerun here, the runs whose first attempt was
# judged ("RUN yes" or "RUN no") and the notes printed.
_CI_ESCAPE_FLAG=true
_CI_JUDGED=""
_CI_FAILED_READS=""
_CI_RERAN=" "
_CI_FIRST_ATTEMPT=""
_CI_NOTES=""

# ci_rerun_safe_line [MAX] — stdin as one line of at most MAX (200) characters, safe in a
# FLOW_OUTPUT context (see the header).
ci_rerun_safe_line() {
  jq -Rrs --argjson max "${1:-200}" '
    gsub("[\\p{Cc}\\p{Cf}\\s]+"; " ") | gsub("^ | $"; "")
    | if length > $max then .[0:$max] + "…" else . end
    # {{ arrives: CI log and GitHub text, which a later prompt must not read as a placeholder.
    | gsub("<<<"; "< < <") | gsub(">>>"; "> > >") | gsub("\\{\\{"; "{ {") | gsub("FLOW_"; "FLOW-")
    | gsub("person must approve"; "person has to approve"; "i")'
}

# _ci_note TEXT — one Note line on stderr, once per process.
_ci_note() {
  local text
  text=$(printf '%s' "$1" | ci_rerun_safe_line 500) || return 0
  case "${_CI_NOTES}" in *"|${text}|"*) return 0 ;; esac
  _CI_NOTES="${_CI_NOTES}|${text}|"
  echo "Note: ${text}" >&2
}

# _ci_api_json PATH [GH_ARGS...] — sets _CI_JSON to an array of the JSON values gh api printed
# (one per page). Returns 1 with the reason in _CI_ERR.
_ci_api_json() {
  local err_file out rc=0
  _CI_JSON="[]"
  _CI_ERR=""
  err_file=$(mktemp "${TMPDIR:-/tmp}/ci_rerun_err.XXXXXX") || { _CI_ERR="could not create a temporary file"; return 1; }
  out=$(gh_retry gh api "$@" 2>"${err_file}") || rc=$?
  if [ "${rc}" -ne 0 ]; then
    _CI_ERR="gh exit ${rc}: $(tail -c 300 "${err_file}")"
  elif ! _CI_JSON=$(jq -cs . 2>/dev/null <<< "${out}"); then
    _CI_JSON="[]"
    _CI_ERR="gh printed no JSON"
  fi
  rm -f "${err_file}"
  [ -z "${_CI_ERR}" ]
}

# _ci_read_run RUN — sets _CI_RUN to {attempt, status, head_sha, path}.
_ci_read_run() {
  _ci_api_json "repos/{owner}/{repo}/actions/runs/$1" || return 1
  _CI_RUN=$(jq -c 'map(objects | select(.run_attempt != null)) | last // empty
    | {attempt: .run_attempt, status: (.status // ""), head_sha: (.head_sha // ""), path: (.path // "")}' <<< "${_CI_JSON}") || _CI_RUN=""
  [ -n "${_CI_RUN}" ] || { _CI_ERR="gh returned no run"; return 1; }
}

# _ci_read_jobs PATH_AFTER_RUNS — sets _CI_JOBS to the jobs of `RUN/jobs` (the latest attempt) or
# `RUN/attempts/N/jobs`.
_ci_read_jobs() {
  _ci_api_json "repos/{owner}/{repo}/actions/runs/$1?per_page=100" --paginate || return 1
  _CI_JOBS=$(jq -c '[.[] | objects | .jobs[]?]' <<< "${_CI_JSON}") || { _CI_JOBS="[]"; _CI_ERR="gh returned no job list"; return 1; }
}

# _ci_read_log JOB FILE — the job's log into FILE. Newer gh versions refuse to print one that has
# terminal escapes without --allow-escape-sequences; older ones don't know the flag.
_ci_read_log() {
  local err_file rc=0 path="repos/{owner}/{repo}/actions/jobs/$1/logs"
  _CI_ERR=""
  err_file=$(mktemp "${TMPDIR:-/tmp}/ci_rerun_err.XXXXXX") || { _CI_ERR="could not create a temporary file"; return 1; }
  if ${_CI_ESCAPE_FLAG}; then
    gh_retry gh api --allow-escape-sequences "${path}" >"$2" 2>"${err_file}" || rc=$?
    if [ "${rc}" -ne 0 ] && grep -qi 'unknown flag' "${err_file}"; then
      _CI_ESCAPE_FLAG=false
    fi
  fi
  if ! ${_CI_ESCAPE_FLAG}; then
    rc=0
    gh_retry gh api "${path}" >"$2" 2>"${err_file}" || rc=$?
  fi
  [ "${rc}" -eq 0 ] || _CI_ERR="gh exit ${rc}: $(tail -c 300 "${err_file}")"
  rm -f "${err_file}"
  [ "${rc}" -eq 0 ]
}

# _ci_clean_log FILE WINDOWS — the output of the failed steps: no timestamps, ANSI codes, `Run ...`
# groups (the step's script and env, not output) or lines after the last ##[error]. WINDOWS is the
# steps' times as "START END;START END;", empty for the whole log. Lines before the first
# timestamp aren't log lines (the body of a failed try) and are dropped.
_ci_clean_log() {
  LC_ALL=C awk -v windows="$2" '
    BEGIN {
      n = split(windows, w, ";")
      for (i = 1; i <= n; i++) if (split(w[i], t, " ") == 2) { count++; from[count] = substr(t[1], 1, 19); to[count] = substr(t[2], 1, 19) }
    }
    NR == 1 { sub(/^\357\273\277/, "") }
    {
      sub(/\r$/, "")
      if (match($0, /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9][.0-9]*Z ?/)) {
        ts = substr($0, 1, 19)
        $0 = substr($0, RLENGTH + 1)
      }
      if (ts == "") next
      gsub(/\033\[[0-9;?]*[A-Za-z]/, "")
      if (hidden) { if ($0 ~ /^##\[endgroup\]/) hidden = 0; next }
      if ($0 ~ /^##\[group\]Run /) { hidden = 1; next }
      keep = (count == 0)
      for (i = 1; i <= count; i++) if ((ts "") >= (from[i] "") && (ts "") <= (to[i] "")) keep = 1
      if (!keep) next
      line[++m] = $0
      if ($0 ~ /^##\[error\]/) last = m
    }
    END { if (last) m = last; for (i = 1; i <= m; i++) print line[i] }' "$1"
}

# _ci_match RE FILE — the first line of FILE that matches, else nothing.
_ci_match() {
  { LC_ALL=C grep -aE -e "$1" "$2" || true; } | awk 'NR == 1'
}
# _ci_infra_match RE FILE — the same without regard to case, skipping CI_INFRA_SKIP_RE lines.
_ci_infra_match() {
  { LC_ALL=C grep -aiE -e "$1" "$2" || true; } | { LC_ALL=C grep -aivE -e "${CI_INFRA_SKIP_RE}" || true; } | awk 'NR == 1'
}

# _ci_judge_job JOB_JSON — sets _CI_VERDICT to infra, real, unknown or unreadable, and _CI_LINE to
# the matched line (the reason for unreadable). A verdict from a log that was read is kept.
_ci_judge_job() {
  local job id cached dir windows annotations line
  job="$1"
  id=$(jq -r '.id' <<< "${job}")
  cached=$(awk -F '\t' -v id="${id}" '$1 == id { print $2 "\t" $3; exit }' <<< "${_CI_JUDGED}")
  if [ -n "${cached}" ]; then
    _CI_VERDICT="${cached%%$'\t'*}"
    _CI_LINE="${cached#*$'\t'}"
    return 0
  fi
  _CI_VERDICT="unreadable"
  _CI_LINE="could not create a temporary directory"
  dir=$(mktemp -d "${TMPDIR:-/tmp}/ci_rerun.XXXXXX") || return 0

  # The annotations hold a lost runner's message. Without them the log decides.
  : > "${dir}/annotations"
  if _ci_api_json "repos/{owner}/{repo}/check-runs/${id}/annotations"; then
    annotations=$(jq -r '.[] | arrays | .[] | objects | select(.annotation_level == "failure")
      | (.title // ""), (.message // "")' <<< "${_CI_JSON}" 2>/dev/null) || annotations=""
    printf '%s\n' "${annotations}" > "${dir}/annotations"
  fi

  local read_log=true reason=""
  if ! _ci_read_log "${id}" "${dir}/raw"; then
    read_log=false
    reason="${_CI_ERR}"
    : > "${dir}/raw"
  fi
  windows=$(jq -r '[.steps[]? | select(.conclusion == "failure" or .conclusion == "cancelled" or .conclusion == "timed_out")
    | "\(.started_at // "0") \(.completed_at // "9");"] | join("")' <<< "${job}") || windows=""
  _ci_clean_log "${dir}/raw" "" > "${dir}/whole"
  if ${read_log} && [ ! -s "${dir}/whole" ]; then
    read_log=false
    reason="the log is empty"
  fi
  { _ci_clean_log "${dir}/raw" "${windows}"; cat "${dir}/annotations"; } > "${dir}/text"

  line=$(_ci_match "${CI_REAL_FAILURE_RE}" "${dir}/text")
  if [ -n "${line}" ]; then
    _CI_VERDICT="real"
  elif ${read_log}; then
    line=$(_ci_infra_match "${CI_INFRA_RE}" "${dir}/text")
    if [ -n "${line}" ]; then _CI_VERDICT="infra"; else _CI_VERDICT="unknown"; fi
  else
    line=$(_ci_infra_match "${CI_INFRA_RUNNER_RE}" "${dir}/annotations")
    if [ -n "${line}" ]; then _CI_VERDICT="infra"; else line="${reason}"; fi
  fi
  _CI_LINE=$(printf '%s' "${line}" | ci_rerun_safe_line) || _CI_LINE=""
  if ${read_log}; then
    _CI_JUDGED="${_CI_JUDGED}${id}"$'\t'"${_CI_VERDICT}"$'\t'"${_CI_LINE}"$'\n'
  elif [ "${_CI_VERDICT}" = unreadable ]; then
    _CI_FAILED_READS="${_CI_FAILED_READS}${id}"$'\n'
  fi
  rm -rf "${dir}"
}

# _ci_workflow_jobs — a workflow file on stdin as "J<TAB>ID<TAB>", "T<TAB>ID<TAB>NAME" and
# "N<TAB>ID<TAB>NEEDED_ID" rows. Reads block-style jobs, with `needs` as a scalar, an inline list or
# a block list. Anything else gives no row, so its job isn't resolved.
_ci_workflow_jobs() {
  awk '
    function clean(v,   q, i) {
      sub(/^[ \t]+/, "", v)
      q = substr(v, 1, 1)
      if (q == "\"" || q == "\047") {
        v = substr(v, 2)
        i = index(v, q)
        return i ? substr(v, 1, i - 1) : v
      }
      sub(/(^|[ \t]+)#.*$/, "", v)
      sub(/[ \t]+$/, "", v)
      return v
    }
    function need(v) { v = clean(v); if (v != "") print "N\t" id "\t" v }
    function list(v,   a, n, i) {
      sub(/\].*$/, "", v)
      sub(/^[ \t]*\[/, "", v)
      n = split(v, a, ",")
      for (i = 1; i <= n; i++) need(a[i])
    }
    { sub(/\r$/, "") }
    /^[ \t]*(#|$)/ { next }
    { match($0, /^ */); ind = RLENGTH; body = substr($0, ind + 1) }
    inline != "" { inline = inline " " body; if (body ~ /\]/) { list(inline); inline = "" } next }
    ind == 0 { in_jobs = (body ~ /^jobs:[ \t]*(#.*)?$/); job_ind = 0; id = ""; next }
    !in_jobs { next }
    job_ind == 0 { job_ind = ind }
    ind == job_ind {
      id = ""
      key_ind = 0
      block = 0
      if (body ~ /^[^ \t:]+:[ \t]*(#.*)?$/) { id = body; sub(/:.*$/, "", id); id = clean(id); print "J\t" id "\t" }
      next
    }
    id == "" { next }
    key_ind == 0 { key_ind = ind }
    block && body ~ /^-[ \t]/ { need(substr(body, 2)); next }
    { block = 0 }
    ind == key_ind && body ~ /^name:[ \t]/ { print "T\t" id "\t" clean(substr(body, 6)) }
    ind == key_ind && body ~ /^needs:/ {
      v = substr(body, 7)
      if (clean(v) == "") block = 1
      else if (v !~ /^[ \t]*\[/) need(v)
      else if (v ~ /\]/) list(v)
      else inline = v
    }'
}

# _ci_followers JUDGED_JSON WORKFLOW_ROWS — the ids of the unknown jobs that failed only because
# jobs they need failed: among a job's direct and indirect needs at least one failed, and each that
# failed is infra or such a follower itself. JUDGED_JSON is [{id, name, verdict}], every failed job.
# A job is matched to the file by its name: the literal one first, then one with a ${{ }}
# expression, then a matrix job's " (...)" suffix. No match, or two equal ones, leaves it unknown.
_ci_followers() {
  jq -rn --argjson jobs "$1" --arg rows "$2" '
    def esc: gsub("(?<c>[.^$*+?()\\[\\]{}|\\\\])"; "\\\(.c)");
    # {{ arrives: GitHub Actions expressions (${{ matrix.x }}) in the job names of a workflow file.
    def pattern: [splits("\\$\\{\\{.*?\\}\\}")] | map(esc) | join(".*");
    def rank($name):
      . as $t | (pattern) as $p
      | if $t == $name then 3
        # {{ arrives: a job name with a GitHub Actions expression (${{ matrix.x }}).
        elif ($t | contains("${{")) and ($p | test("[A-Za-z0-9]")) and ($name | test("^" + $p + "$")) then 2
        elif $name | test("^" + $p + "( \\(.*\\))?$") then 1
        else 0 end;
    (reduce ($rows | split("\n")[] | split("\t") | select(length == 3)) as $r ({};
       if $r[0] == "J" then .[$r[1]] = {name: $r[1], needs: []}
       elif $r[0] == "T" then .[$r[1]].name = $r[2]
       else .[$r[1]].needs += [$r[2]] end)) as $defs
    | def resolve($name):
        [$defs | to_entries[] | {id: .key, rank: (.value.name | rank($name))} | select(.rank > 0)] as $c
        | ($c | map(.rank) | max) as $best
        | [$c[] | select(.rank == $best) | .id]
        | if length == 1 then .[0] else null end;
      def needed($id):
        reduce range(0; $defs | length) as $_ ([$defs[$id].needs[]]; (. + [.[] | $defs[.].needs[]?]) | unique);
      [$jobs[] | . + {def: resolve(.name)}] as $failed
    | reduce range(0; $failed | length) as $_ ([$failed[] | select(.verdict == "infra") | .id];
        . as $ok
        | . + [$failed[]
               | select(.verdict == "unknown" and .def != null)
               | select(.id as $id | all($ok[]; . != $id))
               | needed(.def) as $needs
               | [$failed[] | select(.def as $d | any($needs[]; . == $d)) | .id] as $because
               | select(($because | length) > 0 and all($because[]; . as $b | any($ok[]; . == $b)))
               | .id])
    | . as $ok
    | $failed[] | select(.verdict == "unknown" and (.id as $id | any($ok[]; . == $id))) | .id'
}

# _ci_judge_jobs JOBS_JSON IN_PROGRESS PATH HEAD — judges every failed job. Sets _CI_ANSWER to
# infra (all of them qualify), wait (a log may still appear) or refuse, _CI_WHY to the reason for a
# refusal, _CI_NAMES to the infra jobs and _CI_WHAT to the jobs with their matched lines.
_ci_judge_jobs() {
  local in_progress="$2" path="${3%%@*}" head="$4"
  local failed job name judged="[]" reads rows followers stray waiting=false
  _CI_ANSWER="refuse"
  _CI_WHY=""
  _CI_WHAT=""
  _CI_NAMES=""
  failed=$(jq -c '.[] | select(.status == "completed")
    | select(.conclusion as $c | all("success", "skipped", "neutral"; . != $c)) | {id, name, steps}' <<< "$1") || failed=""
  if [ -z "${failed}" ]; then
    # The check can fail a moment before the job list says so.
    if ${in_progress}; then _CI_ANSWER="wait"; else _CI_WHY="its job list shows no failed job"; fi
    return 0
  fi
  while IFS= read -r job <&3; do
    name=$(jq -r '.name' <<< "${job}")
    _ci_judge_job "${job}"
    case "${_CI_VERDICT}" in
      real)
        _CI_WHY="${name} failed on a test or a compile error"
        return 0 ;;
      unreadable)
        reads=$(awk -v id="$(jq -r '.id' <<< "${job}")" '$0 == id { n++ } END { print n + 0 }' <<< "${_CI_FAILED_READS}")
        if ${in_progress} && [ "${reads}" -lt "${_CI_LOG_READS}" ]; then
          waiting=true
        else
          _CI_WHY="could not read the log of ${name} (${_CI_LINE})"
          return 0
        fi ;;
    esac
    judged=$(jq -c --argjson job "${job}" --arg v "${_CI_VERDICT}" --arg line "${_CI_LINE}" \
      '. + [{id: $job.id, name: $job.name, verdict: $v, line: $line}]' <<< "${judged}")
  done 3<<< "${failed}"
  if ${waiting}; then _CI_ANSWER="wait"; return 0; fi

  followers=""
  if jq -e 'any(.[]; .verdict == "unknown")' >/dev/null <<< "${judged}"; then
    rows=$(git show "${head}:${path}" 2>/dev/null | _ci_workflow_jobs) || rows=""
    followers=$(_ci_followers "${judged}" "${rows}" 2>/dev/null) || followers=""
  fi
  judged=$(jq -c --arg ids "${followers}" '($ids | split("\n")) as $f
    | map(if .verdict == "unknown" and (.id | tostring | . as $i | any($f[]; . == $i)) then .verdict = "follower" else . end)' <<< "${judged}")
  stray=$(jq -r 'map(select(.verdict == "unknown") | .name) | join(", ")' <<< "${judged}")
  if [ -n "${stray}" ]; then
    _CI_WHY="no known infrastructure error in the log of ${stray}"
    return 0
  fi
  _CI_ANSWER="infra"
  _CI_NAMES=$(jq -r 'map(select(.verdict == "infra") | .name) | join(", ")' <<< "${judged}")
  _CI_WHAT=$(jq -r '
    map(select(.verdict == "infra")) as $i | map(select(.verdict == "follower") | .name) as $f
    | ($i[:3] | map("\(.name) failed with `\(.line)`") | join("; "))
      + (if ($i | length) > 3 then "; +\(($i | length) - 3) more" else "" end)
      + (if ($f | length) > 0 then "; \($f | join(", ")) failed only because of a job it needs" else "" end)' <<< "${judged}" | ci_rerun_safe_line 1200)
}

# _ci_first_attempt_was_infra RUN PATH HEAD — true when attempt 1's failed jobs were all
# infrastructure errors, so the run was rerun for that reason. Its jobs and logs stay readable.
_ci_first_attempt_was_infra() {
  local known
  known=$(awk -v run="$1" '$1 == run { print $2; exit }' <<< "${_CI_FIRST_ATTEMPT}")
  if [ -z "${known}" ]; then
    _ci_read_jobs "$1/attempts/1/jobs" || return 1
    _ci_judge_jobs "${_CI_JOBS}" false "$2" "$3"
    known=no
    [ "${_CI_ANSWER}" != infra ] || known=yes
    _CI_FIRST_ATTEMPT="${_CI_FIRST_ATTEMPT}$1 ${known}"$'\n'
  fi
  [ "${known}" = yes ]
}

# _ci_look_at_run RUN CHECK_JOB_IDS HEAD — sets _CI_STATE to refuse, stale (GitHub still shows the
# check of an earlier attempt), later (qualifies, but still in progress) or ready (qualifies).
_ci_look_at_run() {
  local run="$1" ids="$2" head="$3" attempt path in_progress=true listed total reran=false
  _CI_STATE="refuse"
  if ! _ci_read_run "${run}"; then
    _ci_note "not rerunning CI run ${run}: could not read it (${_CI_ERR})"
    return 0
  fi
  if [ "$(jq -r '.head_sha' <<< "${_CI_RUN}")" != "${head}" ]; then
    _ci_note "not rerunning CI run ${run}: it isn't a run of ${head:0:7}"
    return 0
  fi
  attempt=$(jq -r '.attempt' <<< "${_CI_RUN}")
  path=$(jq -r '.path' <<< "${_CI_RUN}")
  [ "$(jq -r '.status' <<< "${_CI_RUN}")" != completed ] || in_progress=false
  case "${_CI_RERAN}" in *" ${run} "*) reran=true ;; esac
  if ${reran} && [ "${attempt}" -le 1 ]; then
    # GitHub accepted the rerun and still shows the first attempt.
    CI_RERUN_SUFFIX="${_CI_SUFFIX_TEXT}"
    _CI_STATE="stale"
    return 0
  fi
  if ! _ci_read_jobs "${run}/jobs"; then
    _ci_note "not rerunning CI run ${run}: could not list its jobs (${_CI_ERR})"
    return 0
  fi
  total=$(jq -Rn '[inputs | select(. != "")] | length' <<< "${ids}")
  listed=$(jq --arg ids "${ids}" '[.[] | .id | tostring] as $have
    | [$ids | split("\n")[] | select(. != "") | select(. as $i | any($have[]; . == $i))] | length' <<< "${_CI_JOBS}")

  if [ "${attempt}" -gt 1 ]; then
    if [ "${attempt}" -eq 2 ] && _ci_first_attempt_was_infra "${run}" "${path}" "${head}"; then
      CI_RERUN_SUFFIX="${_CI_SUFFIX_TEXT}"
    fi
    if [ "${listed}" -eq 0 ]; then
      _CI_STATE="stale"
    else
      _ci_note "not rerunning CI run ${run}: it is already on attempt ${attempt}"
    fi
    return 0
  fi

  if [ "${listed}" -ne "${total}" ]; then
    _ci_note "not rerunning CI run ${run}: the failing check isn't one of its jobs"
    return 0
  fi
  _ci_judge_jobs "${_CI_JOBS}" "${in_progress}" "${path}" "${head}"
  case "${_CI_ANSWER}" in
    wait) _CI_STATE="later" ;;
    infra)
      _CI_STATE="ready"
      if ${in_progress}; then
        _CI_STATE="later"
        _ci_note "${_CI_NAMES} failed on an infrastructure error; rerunning it once CI run ${run} has finished"
      fi ;;
    *) _ci_note "not rerunning CI run ${run}: ${_CI_WHY}" ;;
  esac
}

# _ci_rerun RUN WHAT NAMES — reruns the run's failed jobs, once per process whatever GitHub shows
# after it, and waits up to 30 s for the new attempt, so the next reader doesn't see the old one.
# Returns 1 with a note when GitHub refuses.
_ci_rerun() {
  local run="$1" err rc=0 tries=0
  _CI_RERAN="${_CI_RERAN}${run} "
  # Not through gh_retry: a lost answer is settled by the attempt number.
  err=$(gh run rerun "${run}" --failed 2>&1 >/dev/null) || rc=$?
  if [ "${rc}" -ne 0 ]; then
    if ! _ci_read_run "${run}" || [ "$(jq -r '.attempt' <<< "${_CI_RUN}")" -le 1 ]; then
      _ci_note "$3 failed on an infrastructure error, but the rerun of CI run ${run} was refused (gh exit ${rc}: ${err})"
      return 1
    fi
  fi
  CI_RERUN_CONTEXT="${CI_RERUN_CONTEXT:+${CI_RERUN_CONTEXT}; }reran the failed jobs of CI run ${run} once after an infrastructure error: $2"
  _ci_note "reran the failed jobs of CI run ${run} once: $3 failed on an infrastructure error"
  while [ "${tries}" -lt 6 ]; do
    if _ci_read_run "${run}" && [ "$(jq -r '.attempt' <<< "${_CI_RUN}")" -gt 1 ]; then break; fi
    tries=$((tries + 1))
    sleep 5
  done
  return 0
}

# _ci_judge_run RUN VALUE — records VALUE for RUN's checks in CI_JUDGED_CHECKS.
_ci_judge_run() {
  CI_JUDGED_CHECKS=$(jq -c --arg part "/actions/runs/$1/job/" --argjson value "$2" \
    'map(if (.link // "") | contains($part) then .infrastructure_error = $value else . end)' <<< "${CI_JUDGED_CHECKS}")
}

ci_judge_failing() {
  local head="$2" links others run runs ids later=""
  CI_RERUN_VERDICT="refuse"
  CI_RERUN_SUFFIX=""
  CI_JUDGED_CHECKS="[]"
  _CI_READY_RUNS=()
  _CI_READY_WHAT=()
  _CI_READY_NAMES=()
  CI_JUDGED_CHECKS=$(jq -c 'map(.infrastructure_error = (if (.link // "") | test("/actions/runs/[0-9]+/job/[0-9]+") then null else false end))' <<< "$1") || return 0
  # "RUN JOB" for each check whose link is an Actions job; the names of the others.
  links=$(jq -r '.[] | (.link // "") | capture("/actions/runs/(?<run>[0-9]+)/job/(?<job>[0-9]+)") | "\(.run) \(.job)"' <<< "$1") || return 0
  others=$(jq -r 'map(select(.infrastructure_error == false) | .name) | join(", ")' <<< "${CI_JUDGED_CHECKS}") || return 0
  if [ -n "${others}" ] || [ -z "${links}" ]; then
    _ci_note "not rerunning ${others:-the failing checks}: not a GitHub Actions job"
    return 0
  fi

  runs=$(awk '!seen[$1]++ { print $1 }' <<< "${links}")
  for run in ${runs}; do
    ids=$(awk -v run="${run}" '$1 == run { print $2 }' <<< "${links}")
    _CI_ANSWER=""
    _ci_look_at_run "${run}" "${ids}" "${head}"
    case "${_CI_STATE}" in
      refuse) _ci_judge_run "${run}" false; return 0 ;;
      later) later=1 ;;
      ready)
        _CI_READY_RUNS+=("${run}")
        _CI_READY_WHAT+=("${_CI_WHAT}")
        _CI_READY_NAMES+=("${_CI_NAMES}") ;;
    esac
    # A stale check, or a log that may still appear, says nothing yet.
    if [ "${_CI_STATE}" != stale ] && [ "${_CI_ANSWER}" = infra ]; then _ci_judge_run "${run}" true; fi
  done
  # Rerun only once every run qualifies for good: one still in progress can yet fail for real.
  [ -z "${later}" ] || _CI_READY_RUNS=()
  CI_RERUN_VERDICT="wait"
}

ci_rerun_judged() {
  local i
  [ "${CI_RERUN_VERDICT}" = wait ] && [ "${#_CI_READY_RUNS[@]}" -gt 0 ] || return 0
  for ((i = 0; i < ${#_CI_READY_RUNS[@]}; i++)); do
    _ci_rerun "${_CI_READY_RUNS[$i]}" "${_CI_READY_WHAT[$i]}" "${_CI_READY_NAMES[$i]}" \
      || { CI_RERUN_VERDICT="refuse"; return 0; }
  done
  CI_RERUN_SUFFIX="${_CI_SUFFIX_TEXT}"
}

ci_rerun_failing() {
  ci_judge_failing "$1" "$2"
  ci_rerun_judged
  return 0
}

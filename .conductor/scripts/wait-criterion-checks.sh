#!/usr/bin/env bash
# wait-criterion-checks.sh — waits for the GitHub checks the acceptance criteria depend on, and
# settles those criteria from GitHub's result (#4521).
#
# verify-acceptance gives a criterion `needs_check`, with the check's name in `check`, when the
# criterion is only that one GitHub check passes and the check is still running on the head it
# verified. This script runs after the agent as a step of its own (wait-for-criterion-checks in
# prepare-merge, wait-for-fixed-criterion-checks in reverify-acceptance-fix), in the `external`
# pool, so the wait holds no agent slot. The agent never decides the result: this script reads
# it from GitHub, with ci-check-result.sh, on HEAD_SHA only, so another head's result never
# counts.
#
# For each needs_check criterion:
#   - the check passed on HEAD_SHA: `pass`, proven_by own_check, with the job's link first in
#     its evidence, and a `checks` entry with the link;
#   - it failed: `fail`, with the job's link, a `checks` entry, and `verified` false;
#   - it is still running when the wait runs out, it was skipped, no check of that name is on
#     HEAD_SHA (after a short grace, for a check that hasn't registered yet), the PR's head moved
#     away from HEAD_SHA during the wait, or the wait is off: `needs_person`, proven_by none, with
#     the evidence starting with what the person should open and check, and the reason.
# Every other criterion, and `verified` when no criterion failed, stay as the agent wrote them.
# `summary` and `context` get one sentence on the waited checks; each criterion keeps `check`.
#
# The limit covers all the checks together: `[acceptance] max_check_wait` in
# .conductor/pipeline.toml on origin/BASE_BRANCH (read from the base, so a PR can't lengthen its
# own wait), a whole number and s, m or h, at most 45m. Unset, unreadable or invalid: 30m, with a
# note on stderr. "0s" doesn't wait: each needs_check criterion asks a person.
#
# Env:
#   PRIOR_OUTPUT  verify-acceptance's report (its structured output); may arrive as
#                 PRIOR_OUTPUT_FILE when too large for the environment (lib-env-value.sh)
#   HEAD_SHA      the head the agent verified
#   PR_NUMBER, BASE_BRANCH
#   DRY_RUN       true: no wait and no GitHub call; the report is passed on unchanged
#   CRITERION_CHECK_WAIT   overrides the setting (same form); for the fixtures
#   CRITERION_CHECK_POLL   seconds between two reads, default 30
#   CRITERION_CHECK_GRACE  seconds a missing check is waited for before it counts as not on the
#                 head, default 120
#
# Emits the report in verify-acceptance's shape (verified, issues, criteria, checks, defects,
# refused, run_ids, summary, context) with the marker verified or verification_failed, so
# post-verification, merge-gate and record-prepared read it as the report (lib-criteria.sh's
# crit_report_entry). With no needs_check criterion, the report is passed on unchanged and
# GitHub isn't asked. In a dry run without a readable report, only a context.
#
# Fails the step (exit 1, no FLOW_STOP) on an unreadable report, a needs_check criterion without
# a check name, or a bad HEAD_SHA or PR_NUMBER: it never passes a criterion on doubt.
# Progress lines go to stderr. Bash 3.2 compatible.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-criteria.sh
source "$(lib_path lib-criteria.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

fail() { printf 'wait-criterion-checks: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
note() { printf 'wait-criterion-checks: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; }

emit() { # JSON
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$1"
}

# unfilled NAME — empty the variable when it is an unfilled `{{...}}` placeholder.
unfilled() {
  case "${!1:-}" in *"{{"*) printf -v "$1" '%s' "" ;; *) printf -v "$1" '%s' "${!1:-}" ;; esac
}

PRIOR_OUTPUT=$(env_value PRIOR_OUTPUT) || fail "PRIOR_OUTPUT_FILE names ${PRIOR_OUTPUT_FILE:-}, which can't be read"
# Not PRIOR_OUTPUT: a real report may well quote double braces, and an unfilled placeholder isn't
# JSON, so it is unreadable below anyway.
for v in HEAD_SHA PR_NUMBER BASE_BRANCH DRY_RUN CRITERION_CHECK_WAIT; do unfilled "$v"; done

# The report, with its marker set from `verified`.
REPORT=$(jq -ce '
  objects
  | select((.verified | type) == "boolean" and (.criteria | type) == "array" and all(.criteria[]; type == "object"))
' <<< "${PRIOR_OUTPUT}" 2>/dev/null) || REPORT=""

if [ -z "${REPORT}" ]; then
  if [ "${DRY_RUN}" = "true" ]; then
    emit '{"markers":[],"context":"[dry run] no verification report to wait for checks on."}'
    exit 0
  fi
  fail "could not read verify-acceptance's report (verified and criteria) from PRIOR_OUTPUT, so its checks can't be waited for"
fi

passthrough() { # CONTEXT_NOTE
  emit "$(jq -c --arg note "$1" '
    . + {markers: [if .verified then "verified" else "verification_failed" end]}
    | if $note == "" then . else .context = (((.context // "") | tostring) + " " + $note | ltrimstr(" ")) end
  ' <<< "${REPORT}")"
}

# The indexes of the needs_check criteria, and each one's check name.
WAITING=$(jq -c '
  [ .criteria | to_entries[]
    | select((.value.status // "") | tostring | ascii_downcase | gsub("^\\s+|\\s+$"; "") == "needs_check")
    | {i: .key, check: ((.value.check // "") | tostring | gsub("^\\s+|\\s+$"; "")), criterion: ((.value.criterion // "") | tostring)} ]
' <<< "${REPORT}")
COUNT=$(jq 'length' <<< "${WAITING}")
if [ "${COUNT}" -eq 0 ]; then
  passthrough ""
  exit 0
fi
NAMELESS=$(jq -r '[ .[] | select(.check == "") | .criterion[0:120] ] | join("; ")' <<< "${WAITING}")
[ -z "${NAMELESS}" ] \
  || fail "verify-acceptance gave a criterion needs_check without the name of its check, so it can't be waited for: ${NAMELESS}"

if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would wait for ${COUNT} check(s) a criterion depends on: $(jq -r '[.[].check] | join(", ")' <<< "${WAITING}")" >&2
  passthrough "[dry run] ${COUNT} criterion check(s) not waited for."
  exit 0
fi

[[ "${HEAD_SHA}" =~ ^[0-9a-f]{7,40}$ ]] || fail "no valid head SHA to read the checks of"
[[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
SHA7="${HEAD_SHA:0:7}"

# --- The limit ---------------------------------------------------------------------------------

DEFAULT_WAIT=1800
MAX_WAIT=2700

# seconds_of VALUE — print a duration such as "30m" in seconds; exit 1 when it isn't one.
seconds_of() {
  local v="$1" n
  [[ "${v}" =~ ^([0-9]+)([smh])$ ]] || return 1
  n=$((10#${BASH_REMATCH[1]}))
  case "${BASH_REMATCH[2]}" in
    s) echo "${n}" ;;
    m) echo $((n * 60)) ;;
    h) echo $((n * 3600)) ;;
  esac
}

# read_setting — print `[acceptance] max_check_wait` from origin/BASE_BRANCH's pipeline.toml,
# without quotes; nothing when it isn't set or the file can't be read (a note says why).
read_setting() {
  local err text
  [ -n "${BASE_BRANCH}" ] || { note "no base branch, so [acceptance] max_check_wait isn't read; waiting at most 30m"; return 0; }
  if ! err=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1); then
    note "could not fetch origin/${BASE_BRANCH} to read [acceptance] max_check_wait, so waiting at most 30m: $(printf '%s' "${err}" | head -c 300)"
    return 0
  fi
  if ! text=$(git show "origin/${BASE_BRANCH}:.conductor/pipeline.toml" 2>&1); then
    # A pipeline.toml that isn't on the base branch sets nothing: that is not a failure.
    case "${text}" in
      *"does not exist in"* | *"exists on disk, but not in"*) ;;
      *) note "could not read .conductor/pipeline.toml on origin/${BASE_BRANCH}, so [acceptance] max_check_wait isn't read; waiting at most 30m: $(printf '%s' "${text}" | tr '\r\n\t' '   ' | head -c 300)" ;;
    esac
    return 0
  fi
  awk '
    { line = $0; sub(/\r$/, "", line); sub(/^[ \t]+/, "", line) }
    line ~ /^\[/ { in_t = (line ~ /^\[[ \t]*acceptance[ \t]*\][ \t]*(#.*)?$/); next }
    in_t && line ~ /^max_check_wait[ \t]*=/ {
      sub(/^max_check_wait[ \t]*=[ \t]*/, "", line); sub(/[ \t]*(#.*)?$/, "", line)
      if (line ~ /^".*"$/ || line ~ /^\047.*\047$/) line = substr(line, 2, length(line) - 2)
      print "=" line; exit
    }' <<< "${text}"
}

if [ -n "${CRITERION_CHECK_WAIT:-}" ]; then
  SETTING="=${CRITERION_CHECK_WAIT}"
else
  SETTING=$(read_setting)
fi
LIMIT="${DEFAULT_WAIT}"
LIMIT_TEXT="30m"
if [ -n "${SETTING}" ]; then
  if secs=$(seconds_of "${SETTING#=}"); then
    LIMIT="${secs}"
    LIMIT_TEXT="${SETTING#=}"
    if [ "${LIMIT}" -gt "${MAX_WAIT}" ]; then
      note "[acceptance] max_check_wait = \"${SETTING#=}\" is longer than the maximum, 45m; waiting at most 45m"
      LIMIT="${MAX_WAIT}"
      LIMIT_TEXT="45m"
    fi
  else
    note "[acceptance] max_check_wait in .conductor/pipeline.toml on origin/${BASE_BRANCH} must be a duration such as \"30m\", got ${SETTING#=}; waiting at most 30m"
  fi
fi

POLL="${CRITERION_CHECK_POLL:-30}"
GRACE="${CRITERION_CHECK_GRACE:-120}"
[[ "${POLL}" =~ ^[0-9]+$ ]] || POLL=30
[[ "${GRACE}" =~ ^[0-9]+$ ]] || GRACE=120

# --- The wait ----------------------------------------------------------------------------------

CHECK_SCRIPT=$(lib_path ci-check-result) || fail "ci-check-result was not found, so the checks can't be read"

# One line per waiting criterion, by its place in WAITING: "<outcome>\t<url>". The outcomes:
# waiting, pass, fail, skipped, missing (no such check run so far), unreadable (the last read
# failed; a third field holds why), ran_out, unreadable_final, missing_final, moved, off.
STATE_FILE=$(mktemp "${TMPDIR:-/tmp}/criterion_checks.XXXXXX")
ERR_FILE="${STATE_FILE}.err"
trap 'rm -f "${STATE_FILE}" "${STATE_FILE}.new" "${ERR_FILE}"' EXIT
for ((k = 0; k < COUNT; k++)); do printf 'waiting\t\n' >> "${STATE_FILE}"; done

state_of() { sed -n "$(($1 + 1))p" "${STATE_FILE}" | cut -f1; }
url_of() { sed -n "$(($1 + 1))p" "${STATE_FILE}" | cut -f2; }
err_of() { sed -n "$(($1 + 1))p" "${STATE_FILE}" | cut -f3; }
set_state() { # K OUTCOME URL [ERROR]
  local tmp="${STATE_FILE}.new"
  awk -v k="$(($1 + 1))" -v line="$(printf '%s\t%s\t%s' "$2" "$3" "${4:-}")" 'NR == k { print line; next } { print }' "${STATE_FILE}" > "${tmp}"
  mv "${tmp}" "${STATE_FILE}"
}
open_left() { # print the places still waiting (or missing, inside the grace)
  local k s
  for ((k = 0; k < COUNT; k++)); do
    s=$(state_of "${k}")
    case "${s}" in waiting | missing | unreadable) echo "${k}" ;; esac
  done
}

START=$(date +%s)
DEADLINE=$((START + LIMIT))
NEW_HEAD=""
note "waiting up to ${LIMIT_TEXT} for ${COUNT} check(s) on ${SHA7}: $(jq -r '[.[].check] | join(", ")' <<< "${WAITING}")"

if [ "${LIMIT}" -eq 0 ]; then
  for ((k = 0; k < COUNT; k++)); do set_state "${k}" off ""; done
else
  while :; do
    SETTLED_NOW=""
    for k in $(open_left); do
      check=$(jq -r --argjson k "${k}" '.[$k].check' <<< "${WAITING}")
      rc=0
      line=$(lib_run "${CHECK_SCRIPT}" "${HEAD_SHA}" "${check}" 2> "${ERR_FILE}") || rc=$?
      result=$(sed -n -E 's/^result=([a-z]+) .*/\1/p' <<< "${line}" | head -1)
      url=$(sed -n -E 's/.* url=([^ ]*)$/\1/p' <<< "${line}" | head -1)
      case "${rc}:${result}" in
        0:pass) set_state "${k}" pass "${url}"; SETTLED_NOW="${SETTLED_NOW} ${k}" ;;
        1:fail) set_state "${k}" fail "${url}"; SETTLED_NOW="${SETTLED_NOW} ${k}" ;;
        3:skipped) set_state "${k}" skipped "${url}"; SETTLED_NOW="${SETTLED_NOW} ${k}" ;;
        3:missing) set_state "${k}" missing "" ;;
        3:pending) set_state "${k}" waiting "${url}" ;;
        *)
          why=$(tr '\r\n\t' '   ' < "${ERR_FILE}" | head -c 200)
          [ -n "${why}" ] || why="exit ${rc}, no message"
          set_state "${k}" unreadable "$(url_of "${k}")" "${why}"
          note "could not read '${check}' on ${SHA7} (exit ${rc}): ${why}; reading it again" ;;
      esac
      note "'${check}' on ${SHA7}: $(state_of "${k}")"
    done

    # The head the checks belong to. A head that moved makes every result of this read, and
    # every check still waiting, count for nothing.
    if PR_HEAD=$(gh_retry gh pr view "${PR_NUMBER}" --json headRefOid -q .headRefOid 2>/dev/null); then
      if [ -n "${PR_HEAD}" ] && [ "${PR_HEAD}" != "${HEAD_SHA}" ] && [[ "${PR_HEAD}" != "${HEAD_SHA}"* ]]; then
        NEW_HEAD="${PR_HEAD}"
        note "PR #${PR_NUMBER}'s head moved to ${PR_HEAD:0:7} during the wait; the checks on ${SHA7} don't count"
        for k in ${SETTLED_NOW} $(open_left); do set_state "${k}" moved ""; done
        break
      fi
    else
      note "could not read PR #${PR_NUMBER}'s head; reading it again"
    fi

    left=$(open_left)
    [ -n "${left}" ] || break
    NOW=$(date +%s)
    if [ "${NOW}" -ge "${DEADLINE}" ]; then
      for k in ${left}; do
        if [ "$(state_of "${k}")" = "missing" ]; then
          set_state "${k}" missing_final ""
        elif [ "$(state_of "${k}")" = "unreadable" ]; then
          set_state "${k}" unreadable_final "$(url_of "${k}")" "$(err_of "${k}")"
        else
          set_state "${k}" ran_out "$(url_of "${k}")"
        fi
      done
      break
    fi
    # A check still missing after the grace isn't on the head.
    if [ $((NOW - START)) -ge "${GRACE}" ]; then
      for k in ${left}; do
        [ "$(state_of "${k}")" != "missing" ] || set_state "${k}" missing_final ""
      done
      [ -n "$(open_left)" ] || break
    fi
    sleep_for=$((DEADLINE - NOW))
    [ "${sleep_for}" -le "${POLL}" ] || sleep_for="${POLL}"
    sleep "${sleep_for}"
  done
fi
WAITED=$(( $(date +%s) - START ))

# --- The report --------------------------------------------------------------------------------

RESULTS=$(jq -cR --argjson waiting "${WAITING}" '
  [ ., inputs ] | to_entries
  | map((.value | split("\t")) as $f | $waiting[.key] + {outcome: $f[0], url: ($f[1] // ""), error: ($f[2] // "")})
' < "${STATE_FILE}")

OUTPUT=$(jq -c --argjson results "${RESULTS}" --arg sha7 "${SHA7}" --arg pr "${PR_NUMBER}" \
  --arg limit "${LIMIT_TEXT}" --argjson waited "${WAITED}" --arg moved "${NEW_HEAD:0:7}" '
  def mins: if . < 60 then "\(.)s" else "\((. / 60) | floor)m\(if . % 60 == 0 then "" else "\(. % 60)s" end)" end;
  def where($r): if $r.url != "" then $r.url else "the checks of PR #\($pr) (gh pr checks \($pr))" end;
  def reason($r):
    if $r.outcome == "ran_out" then "the wait ran out after \($limit) with the check still running"
    elif $r.outcome == "unreadable_final" then "the check could not be read from GitHub (last error: \($r.error))"
    elif $r.outcome == "missing_final" then "no check named `\($r.check)` is on `\($sha7)`"
    elif $r.outcome == "skipped" then "the check was skipped on `\($sha7)`, so it shows nothing"
    elif $r.outcome == "moved" then "the PR head moved to `\($moved)` during the wait, so no result on `\($sha7)` was counted"
    elif $r.outcome == "off" then "the wait for checks is off ([acceptance] max_check_wait = \"0s\")"
    else "the check could not be read" end;
  def prior($c): (($c.evidence // "") | tostring) as $e | if $e == "" then "" else " The verifier\u0027s evidence: " + $e end;
  . as $report
  | reduce $results[] as $r ($report;
      .criteria[$r.i] |= (
        . as $c
        | if $r.outcome == "pass" then
            . + {status: "pass", proven_by: "own_check",
                 evidence: ("`\($r.check)` passed on `\($sha7)`, read from GitHub after a wait of \($waited | mins): \($r.url)." + prior($c))}
          elif $r.outcome == "fail" then
            . + {status: "fail", proven_by: "own_check",
                 evidence: ("`\($r.check)` failed on `\($sha7)`, read from GitHub after a wait of \($waited | mins): \($r.url)." + prior($c))}
          else
            . + {status: "needs_person", proven_by: "none",
                 evidence: ("Open \(where($r)) and confirm that `\($r.check)` passed on `\($sha7)`: \(reason($r))." + prior($c))}
          end)
      | if $r.outcome == "pass" or $r.outcome == "fail" then
          .checks = ((.checks // []) + [{command: "ci-check-result.sh \($sha7) \($r.check)", result: $r.outcome,
            excerpt: "result=\($r.outcome) check=\"\($r.check)\" sha=\($sha7)", link: $r.url}])
        else . end)
  | ([ $results[] | select(.outcome == "pass") ] | length) as $passed
  | ([ $results[] | select(.outcome == "fail") ] | length) as $failed
  | (($results | length) - $passed - $failed) as $person
  | ([ $results[] | select(.outcome == "fail") | "`\(.check)`" ] | join(", ")) as $failed_names
  | "Waited \($waited | mins) for \($results | length) check(s) a criterion depends on, on `\($sha7)`: \($passed) passed, \($failed) failed, \($person) need a person." as $line
  | (.verified and $failed == 0) as $ok
  | (if $report.verified and ($ok | not) then "Verification failed: \($failed_names) failed on `\($sha7)`. " else "" end) as $lead
  | .verified = $ok
  | .summary = ($lead + (((.summary // "") | tostring) + " " + $line | ltrimstr(" ")))
  | .context = ($lead + (((.context // "") | tostring) + " " + $line | ltrimstr(" ")))
  | .markers = [if $ok then "verified" else "verification_failed" end]
' <<< "${REPORT}") || fail "could not write the settled criteria into the report"

note "$(jq -r '.context' <<< "${OUTPUT}")"
emit "${OUTPUT}"

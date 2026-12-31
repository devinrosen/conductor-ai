#!/usr/bin/env bash
# fetch-previous-round.sh — the previous conductor review's blocking findings, for the reviewers (#3465)
# Runs in review-pr before the reviewer swarm. Env vars: PR_NUMBER, TRUSTED_REVIEW_BOTS
# (comma-separated bot logins whose reviews are trusted), GATE_FEEDBACK (what a person answered
# when they rejected the last review gate; empty for none).
#
# Emits a FLOW_OUTPUT block with a `previous_round` string field, which becomes
# {{previous_round}} in the shared review-diff-scope prompt: the blocking and answered
# findings from the latest non-dismissed conductor review by a trusted author, read from
# its data (`conductor pipeline posted-reviews`, #4125). Without it, each incremental round reviews
# only the new commits and can flag the fix for its own previous finding (#3461), or turn
# a request it made conditional into a blocking one (#3464).
#
# It also emits that round's blocking findings as structured data (#3587), for
# review-reply-check and aggregate-reviews.sh, so a finding no reviewer repeats can't be
# dropped silently: `previous_blocking` (findings with a file; file-less synthetic ones
# aren't carried; `sign_off: true` kept, #3986), each with `file_changed` (false when the file is unchanged between the
# review that first raised the finding (its `carried_from`, else the latest review) and HEAD,
# null when that commit isn't available locally), `since_commit` (that base commit), when
# changed a capped `diff`, and `head_excerpt` (the cited lines at HEAD, numbered, so "fixed"
# is judged against the code and not the message, #3624); `previous_head` (that review's commit); `previous_needs_check` ("true"
# when any file changed since a finding's base commit, not only a cited one, or the cited file
# can't be compared, so the reply-check agent must judge "fixed");
# `previous_available` ("true" when the data was readable). Unreadable data carries nothing
# over, as before.
#
# When the file changed, each finding also gets the evidence a fix outside the excerpt needs
# (#3749): `diff_truncated` (the cited file's diff, now capped at MAX_DIFF_CHARS, was cut),
# `last_change` (the short SHA of the last commit since `since_commit` that touched the file),
# `other_files` (a `git diff --stat` of the PR's other files changed since then, so code moved
# into another file shows up) and `related_diff` (those files' diffs, test files first for a
# Test Coverage finding, added files first otherwise). Every diff, stat and related diff counts
# against one total budget (MAX_TOTAL_EVIDENCE_CHARS, in bytes) so the FLOW_OUTPUT, which later
# steps receive in the PRIOR_CONTEXTS env var, stays well under exec's per-string limit; past
# it a finding's diff is cut or left out and marked `diff_truncated`. Findings with the same
# base commit and file share one copy: a repeat's diff points at the first. Each cap can be
# overridden with a PREV_ROUND_<NAME> env var (for the fixture tests).
#
# Each finding with that evidence also says what was left out (#3866): `related_diff_truncated`
# (its related_diff was cut), `files_not_shown` (the other changed files whose diff is cut off
# or left out, at most MAX_NOT_SHOWN names and a "+N more" entry; absent when none) and
# `evidence_complete` (false when the cited diff, the related diff or any file was cut off or
# left out, when the finding is past MAX_FINDINGS or there is no scratch dir; present whenever
# the cited or another file changed). review-pr's aggregator treats reply-check's `open` as
# `unverified` when the evidence was incomplete and no quoted line is found at HEAD. A related
# file's diff is shown once per base commit: a later finding with the same base gets the line
# "(diff of <path> shown with the finding at <file:line> above)" instead, so one round's test
# files fit under the caps. A "(same as …)" reference carries the earlier finding's flags.
#
# When the cited file didn't change, the fix may still be in another file, such as a new test
# file (#3783). `other_files_changed` then says whether git shows any other change since
# `since_commit` (false when it can't tell; the field is absent when `file_changed` isn't false).
# When it is true the finding gets `other_files` and `related_diff` as above, with no `diff`,
# within the same budget. That evidence is the same for every unchanged cited file with the same
# base commit and order, so a repeat's `related_diff` points at the first.
#
# The findings a person accepted that held in that round (`accepted_findings` in its data, #4520)
# come after the blocking ones in `previous_blocking`, with the same evidence and without
# gate_feedback, so a change to their file raises them again; in `previous_round` they are under
# "Accepted by a person in an earlier round:".
#
# GATE_FEEDBACK is shown with the findings (#4689): a line under each in `previous_round`, for the
# reviewers, and `gate_feedback` in `previous_blocking`, for reply-check. It is free text about the
# whole gate, so every finding gets it: the first the text, up to MAX_GATE_FEEDBACK_CHARS, the
# others a "(same as the finding at <file>:<line> above)". `also_raised_by`, the other reviewers of
# a merged finding, is kept in both, since each of them rules on it.
#
# Always emits every field, since exported variables persist across loop iterations
# (iterate-pr calls review-pr in a loop). Never fails the review: on any error the field
# says the previous round is unavailable.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"

MAX_FINDINGS=30
MAX_MESSAGE_CHARS=600
MAX_GATE_FEEDBACK_CHARS=4000
# Byte caps (head -c), overridable for the fixture tests.
MAX_DIFF_CHARS="${PREV_ROUND_MAX_DIFF_CHARS:-16000}"
MAX_OTHER_FILES_CHARS="${PREV_ROUND_MAX_OTHER_FILES_CHARS:-3000}"
MAX_RELATED_DIFF_CHARS="${PREV_ROUND_MAX_RELATED_DIFF_CHARS:-6000}"
MAX_TOTAL_EVIDENCE_CHARS="${PREV_ROUND_MAX_TOTAL_EVIDENCE_CHARS:-60000}"
MAX_EXCERPT_CHARS=3000
MAX_NOT_SHOWN=20
EXCERPT_RADIUS=30
for v in MAX_DIFF_CHARS MAX_OTHER_FILES_CHARS MAX_RELATED_DIFF_CHARS MAX_TOTAL_EVIDENCE_CHARS; do
  [[ "${!v}" =~ ^[0-9]+$ ]] || { echo "WARN: ${v} is not a number; using 0" >&2; printf -v "${v}" '%s' 0; }
done

emit() {
  # $1 = context, $2 = previous_round text, $3 = previous_head, $4 = needs_check,
  # $5 = available, $6 = previous_blocking JSON array
  jq -cn --arg context "$1" --arg prev "$2" --arg head "${3:-}" --arg needs "${4:-false}" \
    --arg avail "${5:-false}" --argjson blocking "${6:-[]}" \
    '{markers: [], context: $context, previous_round: $prev, previous_head: $head,
      previous_needs_check: $needs, previous_available: $avail, previous_blocking: $blocking}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}
# jq: the gate feedback for finding number $i of the list $all, "" when there is none.
GATE_JQ='def gate_for($i; $all): ($gate | gsub("^\\s+|\\s+$"; "")) as $g
  | if $g == "" then ""
    elif $i > 0 then ($all[0] | if type == "object" and (.file // "") != ""
      then "(same as the finding at \(.file):\(.line // "?") above)" else "(same as the first finding above)" end)
    elif ($g | length) > $maxgate then $g[0:$maxgate] + " [truncated]"
    else $g end;
  def also: [(.also_raised_by // [])[]? | strings | select(. != "")];'
GATE_ARGS=(--arg gate "${GATE_FEEDBACK:-}" --argjson maxgate "${MAX_GATE_FEEDBACK_CHARS}")
NONE="None: this is the first conductor review of this PR."

# pr_number is injected only when the branch has a PR; not a declared input.
if [ -z "${PR_NUMBER:-}" ]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit "No PR number; no previous round." "${NONE}"
  exit 0
fi

OWNER_REPO=$(gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
if [ -z "${OWNER_REPO}" ]; then
  emit "Could not resolve the repository." "Unavailable: could not resolve the repository."
  exit 0
fi
# Formal reviews or review comments, whichever the repo's review delivery uses (#3626).
if ! posted_reviews "${OWNER_REPO}" "${PR_NUMBER}"; then
  emit "Could not fetch reviews for PR #${PR_NUMBER}." "Unavailable: could not fetch the PR's reviews."
  exit 0
fi

# Latest conductor review that isn't dismissed and comes from a trusted author: anyone
# can post a review body with the marker on a public PR, and this text goes into every
# reviewer's prompt.
LAST=$(jq -c '.standing_id as $id | .reviews[] | select(.id == $id)' <<< "${POSTED}")
if [ -z "${LAST}" ]; then
  emit "No earlier trusted conductor review on PR #${PR_NUMBER}." "${NONE}"
  exit 0
fi

PAYLOAD=$(jq -c '.data | select(.kind == "readable")' <<< "${LAST}")
if [ -z "${PAYLOAD}" ]; then
  emit "The latest conductor review has no readable review data." "Unavailable: the latest conductor review has no readable review data."
  exit 0
fi

if ! TEXT=$(jq -rn --argjson review "${LAST}" --argjson p "${PAYLOAD}" \
  --argjson max "${MAX_FINDINGS}" --argjson maxchars "${MAX_MESSAGE_CHARS}" "${GATE_ARGS[@]}" "${GATE_JQ}"'
  def trim: if length > $maxchars then .[0:$maxchars] + " [truncated]" else . end;
  def str($d): if . == null then $d else tostring end;
  def line: if type == "object"
    then "- [\(.severity | str("warning"))] \(.reviewer | str("reviewer")) — \(.file | str("?")):\(.line | str("?")) — \(.message | str("") | gsub("\\s+"; " ") | trim)"
      + (also | if length > 0 then " (Also raised by: \(join(", ")))" else "" end)
    else "- \(tostring | trim)" end;
  $p.blocking_findings as $b
  | $p.answered_findings as $a
  | ($p.accepted_findings // []) as $h
  | "Conductor review on \(($review.commit // "")[0:8]) (scope \($p.scope.kind)): "
    + (if ($b | length) == 0 then "All Clear, no blocking findings." else "\($b | length) blocking finding(s)." end)
    + (if ($b | length) > 0 then "\n" + ([$b[:$max] | to_entries[] | (.value | line)
        + (gate_for(.key; $b) | if . == "" then "" else "\n  - A person\u0027s answer at the review gate: " + gsub("\\s+"; " ") end)]
        | join("\n")) else "" end)
    + (if ($b | length) > $max then "\n- … \(($b | length) - $max) more not shown" else "" end)
    + (if ($a | length) > 0 then "\nAnswered by a reply in that round:\n" + ([$a[:$max][] | line] | join("\n")) else "" end)
    + (if ($h | length) > 0 then "\nAccepted by a person in an earlier round:\n" + ([$h[:$max][] | line] | join("\n")) else "" end)' 2>&1); then
  emit "Could not format the previous review's findings: ${TEXT}" "Unavailable: the latest conductor review's data could not be formatted."
  exit 0
fi

COUNT=$(echo "${PAYLOAD}" | jq '.blocking_findings | length' 2>/dev/null || echo "?")

# Structured findings for the reply-check agent and the aggregator (#3587).
PREV_HEAD=$(echo "${LAST}" | jq -r '.commit // ""')
CUR_HEAD=$(git rev-parse HEAD 2>/dev/null || true)
HAVE_PREV=false
if [ -n "${PREV_HEAD}" ] && git cat-file -e "${PREV_HEAD}^{commit}" 2>/dev/null; then HAVE_PREV=true; fi

ITEMS=$(echo "${PAYLOAD}" | jq -c "${GATE_ARGS[@]}" "${GATE_JQ}"'
  def item: objects | select(((.file // "") | tostring) != "")
   | {reviewer: ((.reviewer // "") | tostring), file: (.file | tostring), line: ((.line // 0) | tonumber? // 0),
      severity: (if (.severity // "") == "critical" then "critical" else "warning" end),
      message: ((.message // "") | tostring)}
     + (if (.carried_from // "") != "" then {carried_from: (.carried_from | tostring)} else {} end)
     + (if .sign_off == true then {sign_off: true} else {} end)
     + (also | if length > 0 then {also_raised_by: .} else {} end);
  [.blocking_findings[]? | item] as $all
  | ($all | to_entries
     | map(gate_for(.key; $all) as $g | .value + (if $g != "" then {gate_feedback: $g} else {} end)))
    + [.accepted_findings[]? | item]' 2>/dev/null || echo "[]")
# Scratch files for capping git output by bytes without holding a whole diff in a variable.
EVID_DIR=$(mktemp -d "${TMPDIR:-/tmp}/prev-round.XXXXXX" 2>/dev/null || true)
if [ -n "${EVID_DIR}" ]; then
  trap 'rm -rf "${EVID_DIR}"' EXIT
else
  echo "WARN: could not create a scratch dir; sending only the cited file's capped diff, with no other_files or related_diff evidence" >&2
fi

# cap_file FILE CAP — read FILE's first CAP bytes into CAP_TEXT, with a "[truncated]" trailer
# when it is longer; CAP_BYTES is the number of bytes shown, CAP_CUT whether it was cut.
cap_file() {
  local size
  size=$(wc -c < "$1" 2>/dev/null | tr -d ' ' || echo 0)
  [[ "${size}" =~ ^[0-9]+$ ]] || size=0
  CAP_CUT=false
  CAP_BYTES="${size}"
  if [ "${size}" -gt "$2" ]; then CAP_CUT=true; CAP_BYTES="$2"; fi
  CAP_TEXT=""
  if [ "${CAP_BYTES}" -gt 0 ]; then CAP_TEXT=$(head -c "${CAP_BYTES}" "$1" || true); fi
  if [ "${CAP_CUT}" = true ] && [ -n "${CAP_TEXT}" ]; then CAP_TEXT="${CAP_TEXT}"$'\n'"[truncated]"; fi
}
min() { if [ "$1" -lt "$2" ]; then echo "$1"; else echo "$2"; fi; }

# A test file: under a tests/ or spec/ directory, or with test or spec in its name.
TEST_FILE_RE='(^|/)(tests?|specs?|__tests__)/|(test|spec)[^/]*$'

# related_files BASE FILE TESTS_FIRST — the PR's other changed files since BASE, one per line:
# test files first when TESTS_FIRST is true, added files first otherwise, then the rest.
related_files() {
  local all added added_list p first="" rest=""
  all="${EVID_DIR}/all"
  added="${EVID_DIR}/added"
  git diff --name-only -z "$1" "${CUR_HEAD}" -- . ":(exclude,literal)$2" > "${all}" 2>/dev/null || : > "${all}"
  git diff --name-only -z --diff-filter=A "$1" "${CUR_HEAD}" -- . ":(exclude,literal)$2" > "${added}" 2>/dev/null || : > "${added}"
  added_list=$'\n'$(tr '\0' '\n' < "${added}")$'\n'
  while IFS= read -r -d '' p; do
    if [ "$3" = true ]; then
      if [[ "${p}" =~ ${TEST_FILE_RE} ]]; then first="${first}${p}"$'\n'; else rest="${rest}${p}"$'\n'; fi
    else
      case "${added_list}" in
        *$'\n'"${p}"$'\n'*) first="${first}${p}"$'\n' ;;
        *) rest="${rest}${p}"$'\n' ;;
      esac
    fi
  done < "${all}"
  printf '%s%s' "${first}" "${rest}"
}

# collect_other_files BASE FILE TESTS_FIRST WHERE — set other_files (a stat of the other files
# changed since BASE) and related_diff (their diffs, in related_files order), each up to its cap
# or what is left of BUDGET, which it reduces. A file whose diff an earlier finding with the same
# base showed in full gets a one-line reference to it instead (SHOWN_FILES); the files this one
# shows in full are added there under WHERE (its file:line). Also sets related_truncated and
# not_shown (the files whose diff is cut off or left out, one per line) (#3866).
collect_other_files() {
  local rcap rel prior size full=false shown_here=""
  git diff --stat=200,180 "$1" "${CUR_HEAD}" -- . ":(exclude,literal)$2" > "${EVID_DIR}/stat" 2>/dev/null || : > "${EVID_DIR}/stat"
  cap_file "${EVID_DIR}/stat" "$(min "${MAX_OTHER_FILES_CHARS}" "${BUDGET}")"
  other_files="${CAP_TEXT}"
  BUDGET=$((BUDGET - CAP_BYTES))
  rcap=$(min "${MAX_RELATED_DIFF_CHARS}" "${BUDGET}")
  : > "${EVID_DIR}/related"
  not_shown=""
  while IFS= read -r rel; do
    [ -z "${rel}" ] && continue
    if [ "${full}" = true ] || [ "${rcap}" -le 0 ]; then
      not_shown="${not_shown}${rel}"$'\n'
      continue
    fi
    prior=$(awk -F '\t' -v b="$1" -v p="${rel}" '$1 == b && $2 == p { print $3; exit }' <<< "${SHOWN_FILES}")
    if [ -n "${prior}" ]; then
      printf '(diff of %s shown with the finding at %s above)\n' "${rel}" "${prior}" >> "${EVID_DIR}/related"
    else
      git diff "$1" "${CUR_HEAD}" -- ":(literal)${rel}" >> "${EVID_DIR}/related" 2>/dev/null || true
    fi
    size=$(wc -c < "${EVID_DIR}/related" | tr -d ' ')
    if [ "${size}" -gt "${rcap}" ]; then
      # Cut off here: this file and the rest aren't shown in full.
      full=true
      not_shown="${not_shown}${rel}"$'\n'
    elif [ -z "${prior}" ]; then
      shown_here="${shown_here}$1"$'\t'"${rel}"$'\t'"$4"$'\n'
    fi
  done < <(related_files "$1" "$2" "$3")
  cap_file "${EVID_DIR}/related" "${rcap}"
  related_diff="${CAP_TEXT}"
  related_truncated="${CAP_CUT}"
  BUDGET=$((BUDGET - CAP_BYTES))
  SHOWN_FILES="${SHOWN_FILES}${shown_here}"
}

# not_shown_json — the not_shown list as a JSON array, capped at MAX_NOT_SHOWN names and a
# "+N more" entry.
not_shown_json() {
  printf '%s' "${not_shown}" | jq -Rsc --argjson max "${MAX_NOT_SHOWN}" '
    split("\n") | map(select(. != ""))
    | if length > $max then .[:$max] + ["+\(length - $max) more"] else . end' 2>/dev/null || echo '[]'
}

OUT="[]"
NEEDS=false
N=0
BUDGET="${MAX_TOTAL_EVIDENCE_CHARS}"
# Lines of base<TAB>file<TAB>line<TAB>diff_truncated<TAB>related_truncated<TAB>complete<TAB>
# files_not_shown JSON, for findings that share evidence.
SEEN=""
# Lines of base<TAB>tests_first<TAB>file:line<TAB>related_truncated<TAB>complete<TAB>
# files_not_shown JSON, for unchanged cited files.
SEEN_OTHER=""
# Lines of base<TAB>path<TAB>file:line: a related file whose diff the finding at file:line
# showed in full, so later findings with the same base refer to it instead (#3866).
SHOWN_FILES=""
while IFS= read -r item; do
  [ -z "${item}" ] && continue
  file=$(echo "${item}" | jq -r '.file')
  line=$(echo "${item}" | jq -r '.line')
  changed=null
  other_changed=""
  diff=""
  excerpt=""
  truncated=""
  last_change=""
  other_files=""
  related_diff=""
  related_truncated=""
  not_shown=""
  # Whether the evidence shows everything that changed (#3866); empty when there is none.
  complete=""
  not_shown_list="[]"
  # Test files come first in related_diff for a Test Coverage finding, added files otherwise.
  tests_first=false
  case "$(echo "${item}" | jq -r '.reviewer')" in "Test Coverage" | review-test-coverage) tests_first=true ;; esac
  # The base of the comparison is the review that first raised the finding (carried_from,
  # when it resolves locally), not the latest review: a fix that landed before an earlier
  # round must still be seen as a change (#3624). Falls back to the latest review's commit.
  base="${PREV_HEAD}"
  have_base="${HAVE_PREV}"
  cf=$(echo "${item}" | jq -r '.carried_from // ""')
  if [ -n "${cf}" ] && [[ "${cf}" =~ ^[0-9a-fA-F]{4,40}$ ]]; then
    if resolved=$(git rev-parse --verify --quiet "${cf}^{commit}" 2>/dev/null) && [ -n "${resolved}" ]; then
      base="${resolved}"
      have_base=true
    fi
  fi
  if [ -n "${base}" ] && [ "${base}" = "${CUR_HEAD}" ]; then
    changed=false
    other_changed=false
  elif [ "${have_base}" = true ] && [ -n "${CUR_HEAD}" ]; then
    if git diff --quiet "${base}" "${CUR_HEAD}" -- "${file}" 2>/dev/null; then
      changed=false
      # The cited file is unchanged, so any difference is in another file (#3783).
      other_changed=false
      if git diff --quiet "${base}" "${CUR_HEAD}" 2>/dev/null; then
        :
      elif [ "$?" -eq 1 ]; then
        other_changed=true
      fi
      if [ "${other_changed}" = true ] && [ "${N}" -lt "${MAX_FINDINGS}" ] && [ -n "${EVID_DIR}" ]; then
        prior=$(awk -F '\t' -v b="${base}" -v t="${tests_first}" '$1 == b && $2 == t { print; exit }' <<< "${SEEN_OTHER}")
        if [ -n "${prior}" ]; then
          related_diff="(same as the finding at $(cut -f3 <<< "${prior}") above, with its other_files)"
          related_truncated=$(cut -f4 <<< "${prior}")
          complete=$(cut -f5 <<< "${prior}")
          not_shown_list=$(cut -f6 <<< "${prior}")
        else
          collect_other_files "${base}" "${file}" "${tests_first}" "${file}:${line}"
          not_shown_list=$(not_shown_json)
          complete=true
          if [ "${related_truncated}" = true ] || [ -n "${not_shown}" ]; then complete=false; fi
          if [ -n "${related_diff}" ]; then
            SEEN_OTHER="${SEEN_OTHER}${base}"$'\t'"${tests_first}"$'\t'"${file}:${line}"$'\t'"${related_truncated}"$'\t'"${complete}"$'\t'"${not_shown_list}"$'\n'
          fi
        fi
      elif [ "${other_changed}" = true ]; then
        # Past MAX_FINDINGS, or no scratch dir: no evidence of the other files.
        complete=false
      fi
    elif [ "$?" -eq 1 ]; then
      changed=true
      # Past the cap a finding is still carried over, just without a diff.
      if [ "${N}" -lt "${MAX_FINDINGS}" ] && [ -n "${EVID_DIR}" ]; then
        last_change=$(git log -1 --format=%h "${base}..${CUR_HEAD}" -- ":(literal)${file}" 2>/dev/null || true)
        key="${base}"$'\t'"${file}"$'\t'
        prior=$(awk -F '\t' -v b="${base}" -v f="${file}" '$1 == b && $2 == f { print; exit }' <<< "${SEEN}")
        if [ -n "${prior}" ]; then
          # Same base and file as an earlier finding: point at its evidence, outside the budget.
          diff="(same as the finding at ${file}:$(cut -f3 <<< "${prior}") above, with its other_files and related_diff)"
          truncated=$(cut -f4 <<< "${prior}")
          related_truncated=$(cut -f5 <<< "${prior}")
          complete=$(cut -f6 <<< "${prior}")
          not_shown_list=$(cut -f7 <<< "${prior}")
        else
          # The cited file's own diff first, up to its cap or what is left of the budget.
          git diff "${base}" "${CUR_HEAD}" -- ":(literal)${file}" > "${EVID_DIR}/diff" 2>/dev/null || : > "${EVID_DIR}/diff"
          cap_file "${EVID_DIR}/diff" "$(min "${MAX_DIFF_CHARS}" "${BUDGET}")"
          diff="${CAP_TEXT}"
          truncated="${CAP_CUT}"
          BUDGET=$((BUDGET - CAP_BYTES))
          # The PR's other changed files, so a fix that moved code elsewhere is visible.
          collect_other_files "${base}" "${file}" "${tests_first}" "${file}:${line}"
          not_shown_list=$(not_shown_json)
          complete=true
          if [ "${truncated}" = true ] || [ "${related_truncated}" = true ] || [ -n "${not_shown}" ]; then complete=false; fi
          SEEN="${SEEN}${key}${line}"$'\t'"${truncated}"$'\t'"${related_truncated}"$'\t'"${complete}"$'\t'"${not_shown_list}"$'\n'
        fi
      else
        # Past MAX_FINDINGS, or no scratch dir: other files' changes aren't shown.
        complete=false
      fi
      if [ "${N}" -lt "${MAX_FINDINGS}" ] && [ -z "${EVID_DIR}" ]; then
        # No scratch dir: keep the cited file's diff, capped without a temp file.
        full=$(git diff "${base}" "${CUR_HEAD}" -- ":(literal)${file}" 2>/dev/null || true)
        diff="${full:0:${MAX_DIFF_CHARS}}"
        truncated=false
        if [ "${#full}" -gt "${MAX_DIFF_CHARS}" ]; then truncated=true; diff="${diff}"$'\n'"[truncated]"; fi
      fi
    fi
  fi
  # The cited lines at HEAD, so "fixed" is judged against the code, not the message's claim.
  if [ "${N}" -lt "${MAX_FINDINGS}" ] && [ -n "${CUR_HEAD}" ]; then
    if content=$(git show "HEAD:${file}" 2>/dev/null); then
      start=$((line - EXCERPT_RADIUS)); [ "${start}" -lt 1 ] && start=1
      end=$((line + EXCERPT_RADIUS))
      excerpt=$(printf '%s\n' "${content}" | awk -v s="${start}" -v e="${end}" 'NR>=s && NR<=e {printf "%d: %s\n", NR, $0}' | head -c "${MAX_EXCERPT_CHARS}" || true)
      if [ "${#excerpt}" -ge "${MAX_EXCERPT_CHARS}" ]; then excerpt="${excerpt}"$'\n'"[truncated]"; fi
      [ -z "${excerpt}" ] && excerpt="(line ${line} is past the end of the file at HEAD)"
    else
      excerpt="(file not present at HEAD)"
    fi
  fi
  if [ "${changed}" != false ] || [ "${other_changed}" = true ]; then NEEDS=true; fi
  [[ "${not_shown_list}" == "["* ]] || not_shown_list="[]"
  OUT=$(jq -cn --argjson out "${OUT}" --argjson item "${item}" --argjson changed "${changed}" --arg diff "${diff}" \
    --arg since "${base}" --arg excerpt "${excerpt}" --arg trunc "${truncated}" --arg last "${last_change}" \
    --arg others "${other_files}" --arg related "${related_diff}" --arg otherchanged "${other_changed}" \
    --arg reltrunc "${related_truncated}" --arg complete "${complete}" --argjson notshown "${not_shown_list}" \
    '$out + [$item + {file_changed: $changed}
             + (if $otherchanged != "" then {other_files_changed: ($otherchanged == "true")} else {} end)
             + (if $since != "" then {since_commit: $since} else {} end)
             + (if $diff != "" then {diff: $diff} else {} end)
             + (if $trunc != "" then {diff_truncated: ($trunc == "true")} else {} end)
             + (if $last != "" then {last_change: $last} else {} end)
             + (if $others != "" then {other_files: $others} else {} end)
             + (if $related != "" then {related_diff: $related} else {} end)
             + (if $reltrunc != "" then {related_diff_truncated: ($reltrunc == "true")} else {} end)
             + (if ($notshown | length) > 0 then {files_not_shown: $notshown} else {} end)
             + (if $complete != "" then {evidence_complete: ($complete == "true")} else {} end)
             + (if $excerpt != "" then {head_excerpt: $excerpt} else {} end)]')
  N=$((N + 1))
done < <(echo "${ITEMS}" | jq -c '.[]')

emit "Previous conductor review on PR #${PR_NUMBER}: ${COUNT} blocking finding(s)." "${TEXT}" \
  "${PREV_HEAD}" "${NEEDS}" true "${OUT}"

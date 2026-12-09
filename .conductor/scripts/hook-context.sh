#!/usr/bin/env bash
# hook-context.sh — the caller values passed to a non-review hook (#3620).
#
# A hook runs as a child workflow: it starts with no prior contexts and sees only the
# inputs its call passes. This step runs right before each non-review hook call in
# ticket-to-pr, iterate-pr and quick-fix-pr, and exports a fixed set of hook_* strings
# that the call passes on as plain inputs (see pipeline/README.md, Hooks).
#
# Every field is always emitted, as a string, with "" when the value isn't known, so the
# call's {{hook_*}} placeholders are never left as literal text. Never fails because of gh.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array
#   PR_NUMBER       the PR number, when known
#   PR_URL          the PR URL, when known
# An empty value, or a placeholder the engine left literal ({{pr_url}}), counts as unset.
#
# Emits: hook_pr_number, hook_pr_url, hook_head_sha, hook_verify_result (passed/failed),
# hook_verify_failures, hook_verify_runs, hook_review_verdict (approved/changes_requested),
# hook_review_rounds, hook_review_blocking, hook_review_summary, hook_pr_created (#3629:
# "true" when the last push-and-pr step created the PR (its pr_created marker), "false"
# when it found the PR already open or had no changes, "" when no push-and-pr ran).
#
# Reviews in a called iterate-pr (#3681): the engine passes a child workflow's own steps up
# to its parent, one level only, followed by the call's summary entry (step = the workflow
# name, no structured output). review-pr's review-aggregator is two levels below
# ticket-to-pr, so ticket-to-pr never sees it. iterate-pr's final hook-context, one level
# down, already holds that call's review values, so for each `iterate-pr` summary entry the
# script takes the last hook-context with structured output since the previous `iterate-pr`
# entry, when its hook_review_verdict is non-empty. The verdict, blocking count and summary
# come from whichever is later in prior_contexts, the last direct review-aggregator or the
# last such nested result; the rounds are the direct aggregators plus every nested
# hook_review_rounds, so the two iterate-pr calls of auto_merge add up. Without an
# `iterate-pr` entry (inside iterate-pr or quick-fix-pr themselves) hook-context entries are
# ignored, so in-loop values are never counted twice. Known edge: a repo's
# hook-after-iterate containing its own step named hook-context would be picked instead of
# iterate-pr's final one.
set -uo pipefail

unset_if_placeholder() {
  case "$1" in
    '{{'*'}}') echo "" ;;
    *) echo "$1" ;;
  esac
}

PRIOR_CONTEXTS="${PRIOR_CONTEXTS:-}"
if ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  PRIOR_CONTEXTS="[]"
fi

pr_number=$(unset_if_placeholder "${PR_NUMBER:-}")
pr_url=$(unset_if_placeholder "${PR_URL:-}")
case "$pr_number" in
  *[!0-9]*) pr_number="" ;;
esac

if [ -z "$pr_number" ] && [ -n "$pr_url" ]; then
  pr_number=$(printf '%s' "$pr_url" | sed -n 's#.*/pull/\([0-9][0-9]*\).*#\1#p')
elif [ -n "$pr_number" ] && [ -z "$pr_url" ]; then
  pr_url=$(gh pr view "$pr_number" --json url -q .url 2>/dev/null) || pr_url=""
elif [ -z "$pr_number" ] && [ -z "$pr_url" ]; then
  if pr_json=$(gh pr view --json number,url 2>/dev/null); then
    pr_number=$(jq -r '.number // "" | tostring' <<< "$pr_json" 2>/dev/null) || pr_number=""
    pr_url=$(jq -r '.url // ""' <<< "$pr_json" 2>/dev/null) || pr_url=""
  fi
fi
case "$pr_number" in
  *[!0-9]*) pr_number="" ;;
esac

head_sha=$(git rev-parse HEAD 2>/dev/null) || head_sha=""

if ! out=$(jq -c --arg pr_number "$pr_number" --arg pr_url "$pr_url" --arg head_sha "$head_sha" '
  def json_obj: if type == "string" then (try fromjson catch null) else . end | objects;
  # Only entries with structured output count: the summary entry `call workflow verify`
  # appends shares the name verify and has none.
  def with_output($name):
    [ .[] | objects | select(.step == $name) | (.structured_output // empty) | json_obj ];
  def so: (.structured_output // empty) | json_obj;
  def str: if . == null then "" else tostring end;
  with_output("verify") as $verifies
  | [ to_entries[] | select(.value | type == "object") ] as $entries
  # Direct reviews: review-aggregator entries with structured output, by index.
  | [ $entries[] | select(.value.step == "review-aggregator") | {idx: .key, o: (.value | so)} ]
    as $direct
  # Nested reviews (#3681): the last hook-context with output before each iterate-pr entry.
  | (reduce $entries[] as $x ({last: null, out: []};
       if $x.value.step == "hook-context" then
         ([ $x.value | so ] | first) as $o
         | if $o == null then . else .last = {idx: $x.key, o: $o} end
       elif $x.value.step == "iterate-pr" then
         (if .last != null and ((.last.o.hook_review_verdict | str) != "")
          then .out += [.last] else . end)
         | .last = null
       else . end)
     | .out) as $nested
  | ([ $direct[]
       | {idx,
          verdict: (if .o.overall_approved == true then "approved"
                    elif .o.overall_approved == false then "changes_requested"
                    else "" end),
          blocking: ((.o.blocking_findings // []) | length | tostring),
          summary: (.o.summary // "" | tostring)} ]
     + [ $nested[]
       | {idx,
          verdict: (.o.hook_review_verdict | str),
          blocking: (.o.hook_review_blocking | str),
          summary: (.o.hook_review_summary | str)} ]
     | sort_by(.idx) | last) as $r
  | (($direct | length)
     + ([ $nested[] | (.o.hook_review_rounds | tonumber? // 0) ] | add // 0)) as $rounds
  | ($verifies | last) as $v
  | ([ .[] | objects | select(.step == "push-and-pr") ] | last) as $push
  | {
      hook_pr_number: $pr_number,
      hook_pr_url: $pr_url,
      hook_head_sha: $head_sha,
      hook_verify_result:
        (if $v == null then ""
         elif $v.passed == true then "passed"
         elif $v.passed == false then "failed"
         else "" end),
      hook_verify_failures:
        (if $v == null then ""
         elif ($v.failure_count | type) == "number" then ($v.failure_count | tostring)
         else ([ ($v.checks // [])[] | select(.status == "fail") ] | length | tostring) end),
      hook_verify_runs: (if ($verifies | length) == 0 then "" else ($verifies | length | tostring) end),
      hook_review_verdict: (if $r == null then "" else $r.verdict end),
      hook_review_rounds: (if $r == null and $rounds == 0 then "" else ($rounds | tostring) end),
      hook_review_blocking: (if $r == null then "" else $r.blocking end),
      hook_review_summary: (if $r == null then "" else $r.summary end),
      hook_pr_created:
        (if $push == null then ""
         elif ($push.markers | if type == "array" then any(.[]; . == "pr_created") else false end)
         then "true"
         else "false" end)
    }
  | . as $f
  | {markers: [],
     context: ("Hook caller values: PR " + (if $f.hook_pr_number == "" then "none" else "#" + $f.hook_pr_number end)
       + (if $f.hook_pr_created == "true" then " (created)" else "" end)
       + ", verify " + (if $f.hook_verify_result == "" then "none" else $f.hook_verify_result end)
       + ", review " + (if $f.hook_review_verdict == "" then "none" else $f.hook_review_verdict end) + ".")}
    + $f
' <<< "${PRIOR_CONTEXTS}") || [ -z "$out" ]; then
  # jq failed (unexpected input shape, jq missing or too old): keep the all-keys contract
  # with empty strings so the hook still runs on its defaults, and say why on stderr.
  echo "hook-context.sh: jq failed, passing empty hook values (jq error above)" >&2
  out='{"markers":[],"context":"Hook caller values: unavailable (jq failed).","hook_pr_number":"","hook_pr_url":"","hook_head_sha":"","hook_verify_result":"","hook_verify_failures":"","hook_verify_runs":"","hook_review_verdict":"","hook_review_rounds":"","hook_review_blocking":"","hook_review_summary":"","hook_pr_created":""}'
fi
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$out"

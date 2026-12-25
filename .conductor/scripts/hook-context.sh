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
# A wrapper since #3707: this script resolves the PR number and URL (gh) and the head SHA
# (git), and `conductor pipeline hook-context` (conductor-core's pipeline::hook_context,
# conductor 0.29.0 or later) computes the values below from PRIOR_CONTEXTS, which it reads
# from the environment, or from the file PRIOR_CONTEXTS_FILE names when that is set (#4413). When the command can't run (an older conductor without the
# subcommand), every value is "" and stderr says why, so the hook still runs on its defaults.
# A repo may still override this script.
#
# Env:
#   PRIOR_CONTEXTS  the engine's prior_contexts JSON array (or PRIOR_CONTEXTS_FILE, a file
#                   holding it, when it is too large for the environment)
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

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

unset_if_placeholder() {
  case "$1" in
    '{{'*'}}') echo "" ;;
    *) echo "$1" ;;
  esac
}

# Anything but a JSON array counts as [] (the command decides). A value too large for the
# environment arrives as PRIOR_CONTEXTS_FILE (#4413): the command reads that file itself, so the
# value is exported only when it didn't come from one. A file that can't be read fails the
# command too, and then every value is "".
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=""
[ -n "${PRIOR_CONTEXTS_FILE-}" ] || export PRIOR_CONTEXTS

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

out=""
if pipeline_conductor pipeline hook-context --pr-number "$pr_number" --pr-url "$pr_url" \
     --head-sha "$head_sha" --format json \
   && jq -e 'type == "object" and has("hook_pr_created")' >/dev/null 2>&1 <<< "${PC_OUT}"; then
  out="${PC_OUT}"
  [ -z "${PC_ERR}" ] || printf '%s\n' "${PC_ERR}" >&2
fi
if [ -z "$out" ]; then
  # The command couldn't run (a conductor older than 0.29.0, none at all) or printed no
  # values: keep the all-keys contract with empty strings so the hook still runs on its
  # defaults, and say why on stderr.
  if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
    why="could not create a temp file"
  elif pipeline_conductor_unavailable; then
    why="\`${PC_CMD_TEXT}\` has no \`pipeline hook-context\` (conductor older than 0.29.0); run ./install-cli.sh"
  else
    why="\`${PC_CMD_TEXT} pipeline hook-context\` failed (exit ${PC_RC}): $(printf '%s' "${PC_ERR}" | tail -n 3)"
  fi
  echo "hook-context.sh: ${why}; passing empty hook values" >&2
  out='{"markers":[],"context":"Hook caller values: unavailable (conductor pipeline hook-context failed).","hook_pr_number":"","hook_pr_url":"","hook_head_sha":"","hook_verify_result":"","hook_verify_failures":"","hook_verify_runs":"","hook_review_verdict":"","hook_review_rounds":"","hook_review_blocking":"","hook_review_summary":"","hook_pr_created":""}'
fi
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$out"

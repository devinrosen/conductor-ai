#!/usr/bin/env bash
# smoke-workflows.sh — run the dry-run smokes a pipeline change needs (#3453).
#
# CLAUDE.md requires every PR that changes a .conductor/workflows/*.wf file or a
# conductor-core/templates/*.wft template to carry a passing
# `conductor workflow validate --dry-run <name>`, and a changed child workflow also
# needs a smoke of the workflows that call it. verify.sh passes its plan (SMOKE_PLAN, the
# JSON of `conductor pipeline verify-plan`, #3706) to this script, so the smokes run inside
# every verify and a failing one goes back to implement like any failed check. Without
# SMOKE_PLAN it reads changed paths (newline-separated) on stdin and asks
# `conductor pipeline verify-plan --paths <file> --smokes-only` for the targets
# (lib-verify-config.sh's vc_smoke_targets). Either way the targets are decided in
# conductor-verify's pipeline::verify_plan; this script only runs them.
#
# Targets:
#   - each changed top-level .conductor/workflows/*.wf that still exists, under the
#     name on its `workflow <name>` line (the file stem when it has none);
#   - each changed <templates>/<name>.wft (the templates directory from
#     .conductor/verify.toml, #3569; none configured means .wft files aren't targets)
#     maps to the repo workflow of the same name; with none it is skipped by name
#     (validate --templates covers it);
#   - every workflow whose file has a `call workflow <name>` line for a changed one
#     (whole-word match), directly or through other workflows: callers of callers
#     up to the top, each listed once. `reason` gives the shortest chain, for example
#     "calls iterate-pr, which calls review-pr".
# Each target runs `$SMOKE_CONDUCTOR workflow validate <name> --dry-run --json --path .`
# (default: the conductor command from .conductor/verify.toml, else `conductor`), from
# the current directory (the worktree), plus the `--input k=v` args that file's
# [smoke_inputs] table lists for the workflow, then one `--input k=v` for each line of
# SMOKE_INPUTS whose key that table doesn't set for the workflow (the config wins). A
# workflow ignores an input it doesn't declare. The result comes from the
# JSON object the CLI prints ({workflow, status, run_id, stopped_at, warnings, error,
# missing_inputs}) and nothing else: no `SMOKE` text is read. Output with no such
# object (a build failure, a crash) is a failure.
#
# Output: one JSON object on stdout, {"smokes": [{workflow, reason, status, run_id,
# detail}]}, status pass | fail | skip. A smoke whose required input has no value is
# skipped and named (a skip is not a failure). Exit 1 when any smoke failed, else 0.
# No target gives {"smokes": []} and no conductor call.
#
# The smokes need the real database (repo, worktree, linked ticket) and record their
# runs in it, so they run through lib-branch-home.sh (#3469): when this branch adds a
# migration the real database doesn't have, they run against a copy, and each result
# carries `db_note` saying so (its run ID exists only in the copy). When the database
# is newer than the branch, or its version can't be read, every smoke is skipped with
# the reason instead of letting the branch build open it.
#
# A config error exits 1 with the message on stderr.
#
# Env: SMOKE_PLAN (a file holding the plan JSON), SMOKE_CONDUCTOR, SMOKE_INPUTS
# (newline-separated k=v inputs for every smoke; blank lines ignored), SMOKE_DETECT_ONLY=1
# (print the targets and stop, for tests).
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1

# ticket_id needs no [smoke_inputs] row: the CLI fills it from the worktree's linked
# ticket, and a worktree with none is skipped and named unless the caller passes one in
# SMOKE_INPUTS (a release worktree has no linked ticket). A repo adds a row when a
# workflow gains a required input that has no default.
if ! vc_load; then
  echo "smoke-workflows.sh: ${VC_ERROR}" >&2
  exit 1
fi

nl='
'
# The targets: `.smokes` ({workflow, reason}) and `.smoke_skips` ({workflow, detail}).
if [ -n "${SMOKE_PLAN:-}" ]; then
  if ! plan_json=$(cat "${SMOKE_PLAN}"); then
    echo "smoke-workflows.sh: could not read SMOKE_PLAN ${SMOKE_PLAN}" >&2
    exit 1
  fi
else
  if ! vc_smoke_targets; then
    echo "smoke-workflows.sh: ${VC_ERROR}" >&2
    exit 1
  fi
  plan_json="${VC_PLAN}"
fi
if ! targets=$(jq -r '(.smokes // [])[] | "\(.workflow)\t\(.reason)"' <<< "${plan_json}" 2>&1) \
   || ! skipped=$(jq -r '(.smoke_skips // [])[] | "\(.workflow)\t\(.detail)"' <<< "${plan_json}" 2>&1); then
  echo "smoke-workflows.sh: the plan is not readable: ${targets}${skipped:-}" >&2
  exit 1
fi
# Lines: "<name>\t<reason>" and "<name>\t<detail>", each newline-terminated.
[ -z "${targets}" ] || targets="${targets}${nl}"
[ -z "${skipped}" ] || skipped="${skipped}${nl}"

if [ "${SMOKE_DETECT_ONLY:-}" = "1" ]; then
  printf '%s' "$targets" | tr '\t' ' '
  printf '%s' "$skipped" | sed 's/^\([^	]*\)	/skip \1: /'
  exit 0
fi

results='[]'
db_note=""
add_result() { # WORKFLOW REASON STATUS RUN_ID DETAIL
  results=$(jq -c --arg w "$1" --arg r "$2" --arg s "$3" --arg id "$4" --arg d "$5" --arg db "$db_note" \
    '. + [{workflow: $w, reason: $r, status: $s, run_id: $id, detail: $d} + (if $db != "" then {db_note: $db} else {} end)]' <<< "$results")
}

any_failed=0
while IFS="	" read -r n detail; do
  [ -n "$n" ] && add_result "$n" "changed" skip "" "$detail"
done <<< "$skipped"

if [ -n "$targets" ]; then
  trap branch_home_cleanup EXIT
  if ! branch_home_setup; then
    while IFS="	" read -r name reason; do
      [ -n "$name" ] && add_result "$name" "$reason" skip "" "not run: ${BRANCH_HOME_NOTE}"
    done <<< "$targets"
    targets=""
  elif [ "$BRANCH_HOME_MODE" = copy ]; then
    db_note="$BRANCH_HOME_NOTE"
  fi
fi

smoke_cmd="${SMOKE_CONDUCTOR:-${VC_CONDUCTOR[*]}}"
while IFS="	" read -r name reason; do
  [ -n "$name" ] || continue
  args=()
  keys="${nl}"
  while IFS= read -r kv; do
    [ -n "$kv" ] || continue
    args+=(--input "$kv")
    keys="${keys}${kv%%=*}${nl}"
  done < <(vc_smoke_inputs "$name")
  while IFS= read -r kv; do
    [ -n "$kv" ] || continue
    case "$keys" in
      *"${nl}${kv%%=*}${nl}"*) ;;
      *) args+=(--input "$kv") ;;
    esac
  done <<< "${SMOKE_INPUTS:-}"
  errf=$(mktemp)
  out=$(${smoke_cmd} workflow validate "$name" --dry-run --json --path . ${args[@]+"${args[@]}"} 2>"$errf" < /dev/null)
  rc=$?
  err=$(cat "$errf"); rm -f "$errf"
  obj=$(printf '%s\n' "$out" | grep -E '^\{' | tail -n 1)
  if [ -z "$obj" ] || ! jq -e 'type == "object" and has("status")' <<< "$obj" > /dev/null 2>&1; then
    any_failed=1
    tail_lines=$(printf '%s\n%s\n' "$err" "$out" | sed '/^$/d' | tail -n 10)
    add_result "$name" "$reason" fail "" "${tail_lines:-exit ${rc} with no output}"
    continue
  fi
  status=$(jq -r '.status' <<< "$obj")
  run_id=$(jq -r '.run_id // ""' <<< "$obj")
  missing=$(jq -r '(.missing_inputs // []) | join(", ")' <<< "$obj")
  warns=$(jq -r '(.warnings // [])[]' <<< "$obj")
  if [ -n "$missing" ]; then
    add_result "$name" "$reason" skip "" "no value for required input ${missing}"
  elif [ "$status" = pass ]; then
    stop=$(jq -r 'if .stopped_at == null then "ran to completion, no agent step"
      else "stopped at \(.stopped_at.kind) step \u0027\(.stopped_at.step)\u0027" + (if .stopped_at.workflow != .workflow then " in \u0027\(.stopped_at.workflow)\u0027" else "" end) end' <<< "$obj")
    add_result "$name" "$reason" pass "$run_id" "$(printf '%s\n%s' "$stop" "$warns" | sed '/^$/d')"
  elif [ "$status" = skip ]; then
    add_result "$name" "$reason" skip "" "$(jq -r '.error // ""' <<< "$obj")"
  else
    any_failed=1
    at=$(jq -r 'if .stopped_at.kind == "failed" then "at step \u0027\(.stopped_at.step)\u0027: " else "" end' <<< "$obj")
    errtext=$(jq -r '.error // ""' <<< "$obj")
    add_result "$name" "$reason" fail "$run_id" "$(printf '%s%s\n%s' "$at" "$errtext" "$warns" | sed '/^$/d')"
  fi
done <<< "$targets"

jq -c -n --argjson smokes "$results" '{smokes: $smokes}'
[ "$any_failed" -eq 0 ]

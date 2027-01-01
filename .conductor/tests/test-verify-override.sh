#!/usr/bin/env bash
# A repo's override of the verify script (#4114): one in another language whose per-stage
# results `conductor pipeline verify --summary` merges from PRIOR_CONTEXTS, one in bash that
# wraps `conductor pipeline verify` and keeps its changed result with `pipeline verify-result
# record`, and the messages for a result that doesn't fit pipeline/verify-result.schema.json
# or doesn't name its stage, which name the script, its layer and the field.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] || die "VERIFY_CONFIG_CONDUCTOR is not set (run.sh sets it)"
read -ra CONDUCTOR <<< "$VERIFY_CONFIG_CONDUCTOR"

# conductor_in [ENV=VAL...] -- ARGS... — run the conductor under test in the current
# directory, stdin from $STDIN_TEXT when set; set STDOUT, STDERR and EXIT.
conductor_in() {
  local envs=() errf
  while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
    envs+=("$1")
    shift
  done
  shift
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(printf '%s' "${STDIN_TEXT:-}" | env ${envs[@]+"${envs[@]}"} "${CONDUCTOR[@]}" "$@" 2> "$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# A result of the python override below for stage $1, with optional jq edit $2.
PY_VERIFY='#!/usr/bin/env python3
import json, os, subprocess
stage = os.environ.get("VERIFY_STAGE", "all")
sha = subprocess.run(["git", "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
name = stage + " check (python)"
r = {"markers": [], "context": "PASS: " + name + " (1 s).", "passed": True,
     "checks": [{"name": name, "status": "pass", "summary": "ok", "seconds": 1}],
     "failures": [], "failure_count": 0, "tested_sha": sha, "stage": stage,
     "stages": [{"stage": stage, "status": "pass", "seconds": 1}]}
print("<<<FLOW_OUTPUT>>>")
print(json.dumps(r))
print("<<<END_FLOW_OUTPUT>>>")'

# py_repo — a scratch repo whose own .conductor/scripts/verify.py is the override; cd into it.
py_repo() {
  repo=$(scratch_repo)
  commit_file "$repo" .conductor/scripts/verify.py "$PY_VERIFY" override
  chmod +x "$repo/.conductor/scripts/verify.py"
  git -C "$repo" add -A
  git -C "$repo" commit -q -m mode --allow-empty
  cd "$repo" || die "cd failed"
}

# prior_contexts EDIT — PRIOR_CONTEXTS with the python override's result for each stage, the
# build stage's edited by jq EDIT.
prior_contexts() {
  local st out entries="[]"
  for st in build lint test device; do
    out=$(VERIFY_STAGE=$st python3 .conductor/scripts/verify.py | awk '/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }')
    [ "$st" = build ] && out=$(printf '%s' "$out" | jq -c "$1")
    entries=$(jq -c --arg step "verify-$st" --arg out "$out" '. + [{step: $step, structured_output: $out}]' <<< "$entries")
  done
  printf '%s' "$entries"
}

if command -v python3 > /dev/null 2>&1; then
  case_begin "override: a python verify's stage results merge into one summary"
  py_repo
  conductor_in "PRIOR_CONTEXTS=$(prior_contexts .)" -- pipeline verify --summary
  assert_exit 0
  assert_jq '.stage == "all" and .passed'
  assert_jq '[.checks[].name] == ["build check (python)", "lint check (python)", "test check (python)", "device check (python)"]'
  assert_jq "[.stages[].status] == [\"pass\", \"pass\", \"pass\", \"pass\"] and .tested_sha == \"$(git rev-parse HEAD)\""
  cd / || exit 1

  case_begin "override: a misfit result names the script, its layer and the field"
  py_repo
  conductor_in "PRIOR_CONTEXTS=$(prior_contexts '.checks[0].status = "ok"')" -- pipeline verify --summary
  assert_exit 1
  assert_stderr_contains 'verify result from .conductor/scripts/verify.py (repo layer) does not fit pipeline/verify-result.schema.json: checks[0].status must be one of pass, fail, skipped'
  cd / || exit 1

  case_begin "override: a result without its stage says how to fix the script"
  py_repo
  conductor_in "PRIOR_CONTEXTS=$(prior_contexts 'del(.stage)')" -- pipeline verify --summary
  assert_exit 1
  assert_stderr_contains 'verify result from .conductor/scripts/verify.py (repo layer) has no stage but verify-build asked for "build"'
  assert_stderr_contains 'Pass VERIFY_STAGE / --stage through to conductor pipeline verify, or set "stage" in its result.'
  cd / || exit 1

  case_begin "override: a result that ran every stage is refused for one stage"
  py_repo
  conductor_in "PRIOR_CONTEXTS=$(prior_contexts '.stage = "all"')" -- pipeline verify --summary
  assert_exit 1
  assert_stderr_contains 'has stage "all" but verify-build asked for "build": the script ran every check.'
  cd / || exit 1
else
  echo "SKIP  override: python3 is not installed"
fi

# --- a bash override that wraps the command -------------------------------------------------

WRAP_VERIFY='#!/usr/bin/env bash
# Run the stage, add a field, and keep the changed result for --summary.
set -uo pipefail
read -ra c <<< "$CONDUCTOR_BIN"
"${c[@]}" pipeline verify --stage "$VERIFY_STAGE" \
  | awk '"'"'/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }'"'"' \
  | jq -c ". + {wrapped: true}" \
  | "${c[@]}" pipeline verify-result record --stage "$VERIFY_STAGE"'

case_begin "override: a bash verify wrapping the command keeps its results for --summary"
repo=$(scratch_repo)
commit_file "$repo" src/app.swift "let x = 1" init
commit_file "$repo" .conductor/verify.toml '[commands]
test = ["true"]
lint = ["true"]' config
commit_file "$repo" .conductor/scripts/verify.sh "$WRAP_VERIFY" override
git -C "$repo" checkout -q -b feature
commit_file "$repo" src/app.swift "let x = 2" change
cd "$repo" || die "cd failed"
for st in build lint test device; do
  STDOUT=$(CONDUCTOR_BIN="$VERIFY_CONFIG_CONDUCTOR" FEATURE_BASE_BRANCH=main VERIFY_STAGE=$st bash .conductor/scripts/verify.sh 2> "$TEST_TMP/wrap-err")
  EXIT=$?
  STDERR=$(cat "$TEST_TMP/wrap-err")
  assert_exit 0
  # record prints what it kept.
  assert_eq "true" "$(printf '%s' "$STDOUT" | jq -r '.wrapped')" "wrapped ($st)"
  assert_eq "$st" "$(printf '%s' "$STDOUT" | jq -r '.stage')" "stage ($st)"
done
rm -f "$TEST_TMP/wrap-err"
conductor_in FEATURE_BASE_BRANCH=main -- pipeline verify --summary
assert_exit 0
assert_jq '.passed and .stage == "all"'
assert_jq '[.checks[].name] == ["lint: true", "test: true"]'
cd / || exit 1

# --- verify-result check and record -------------------------------------------------------

case_begin "verify-result: check accepts a fitting result and refuses another stage's"
repo=$(scratch_repo)
commit_file "$repo" a.txt a init
cd "$repo" || die "cd failed"
STDIN_TEXT='<<<FLOW_OUTPUT>>>
{"markers":[],"context":"PASS: x (1 s).","passed":true,"checks":[{"name":"x","status":"pass","summary":"ok","seconds":1}],"failures":[],"failure_count":0,"stage":"lint"}
<<<END_FLOW_OUTPUT>>>'
conductor_in -- pipeline verify-result check --stage lint
assert_exit 0
conductor_in -- pipeline verify-result check --stage build
assert_exit 1
assert_stderr_contains 'has stage "lint" but verify-build asked for "build": the script ran another stage'"'"'s checks.'
conductor_in -- pipeline verify-result record
assert_exit 2
STDIN_TEXT='not json'
conductor_in -- pipeline verify-result check
assert_exit 1
assert_stderr_contains 'is not JSON'
unset STDIN_TEXT
cd / || exit 1

finish

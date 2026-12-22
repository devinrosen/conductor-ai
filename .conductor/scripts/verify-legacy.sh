#!/usr/bin/env bash
# verify-legacy.sh — a TEMPORARY fallback (#4114): the shell verify of conductor 0.37, which
# verify.sh runs, with a warning, only when the installed conductor has no `pipeline verify`
# (older than 0.38.0). conductor-ai's own pipeline runs its worktree's verify.sh with the
# installed conductor, never the checkout's build, so until 0.38.0 is installed this keeps its
# PRs verified. pipeline/base.toml leaves it out of the pipeline base: other repos get
# min_conductor 0.38.0 instead. Delete it once 0.38.0 is installed (the follow-up issue). It is
# not maintained: a change to verify belongs in conductor-core's pipeline::verify_run.
#
# What follows is verify.sh as it was before #4114, unchanged.
#
# verify.sh — the cargo checks that gate a PR, decided by exit codes (#3065).
#
# Replaces the verify agent. `conductor pipeline verify-plan` (#3706, conductor-core's
# pipeline::verify_plan) maps the changed files to the checks below; this script runs them:
#   cargo build
#   cargo nextest run -p <crate> --no-fail-fast --no-tests=pass [--features <configured>]
#   cargo clippy -p <crate> --all-targets [<clippy_args>] -- -D warnings
#   cargo fmt --all --check
# A root Cargo.toml or Cargo.lock change checks every crate. Only .rs files,
# Cargo.toml, Cargo.lock and build.rs count as Rust changes, and so does a change under a
# [path_crates] path of verify.toml, which selects the crates it lists (#3607: tests that
# read .conductor/ or pipeline/). A change under
# .conductor/ (any file, including verify.toml and pipeline.toml, #3578) or the
# configured templates directory also runs
#   <conductor> workflow validate --all [--templates]
# (--templates validates the templates embedded in the conductor binary; it takes no path)
# with the conductor the repo configures (conductor-ai builds it from this worktree,
# #3290), so a pipeline bug such as an unknown gate type (#3281) goes back to implement.
# Which crates exist, which features their tests need, the conductor command and the
# templates directory come from .conductor/verify.toml (lib-verify-config.sh, #3569);
# without it the crates are the cargo workspace members, the command is `conductor`
# and there are no templates. A config error fails a `verify config` check and runs
# nothing else. A change under
# .conductor/scripts/ or .conductor/tests/ also runs
#   bash .conductor/tests/run.sh
# (the pipeline script fixture tests, #3347). It needs no cargo build, so it
# runs even when the build fails. A change to a .conductor/workflows/*.wf file or a
# <templates>/*.wft template also runs the dry-run smokes CLAUDE.md
# requires, through smoke-workflows.sh (#3453): `conductor workflow validate --dry-run`
# of each changed workflow and of each workflow that calls one, directly or through others. Anything else (.md,
# other non-Rust files) that no [path_crates] key maps skips the checks.
#
# Command mode (#3625): when verify.toml has a [commands] table, no cargo runs and the
# repo needs no Cargo.toml. A changed file outside .conductor/ that isn't Markdown runs
# the configured commands, each with bash -c from the repo root, as checks:
#   build                (`build`; when it fails the test checks are skipped)
#   test: <command>      (each `test` command)
#   lint: <command>      (each `lint` command, run even after a failed build)
# (names cut to 60 characters). A failing one reports `Command:` and its error-like lines
# or log tail, and its signature entry is the check name. There is no flaky-test rerun
# and no cargo fmt check; validate, the smokes, the script tests and the tripwire run as
# in cargo mode, except that validate and the smokes don't wait on a build. VERIFY_CRATES
# is ignored.
#
# Conditional suites (#3785): each [[test_when]] entry of verify.toml whose `paths` globs
# match a changed file (the plan matches them, so an unknown diff runs them all) runs in
# either mode after the mode's own checks, as check `test_when: <run>` (cut to 60
# characters), with bash -c from the repo root and FEATURE_BASE_BRANCH exported. It runs
# up to `repeat` times and stops at the first failure, which fails the check with that
# run's `Command:` and error lines; the signature entry is the check name. It is skipped
# after a failed build. In command mode a PR that changes only .conductor/ or Markdown
# runs no build, so a matched suite that needs one builds it itself. An entry that
# matches nothing is recorded as skipped (`skipped: no change under <paths>`), also when
# the plan skips every other check, and pr-body.sh lists those skips. Off under
# VERIFY_CRATES.
#
# The branch build must not migrate the real conductor database (#3469): the static
# validate opens the database read-only and never migrates it (#3470), so it needs
# no isolation, the smokes go through lib-branch-home.sh (a copy when this branch raises
# conductor's schema or a runkon store's), and a tripwire reads every schema version in
# the real database, conductor's and the runkon stores' (#4110), read-only, before and
# after the checks. When one changed, verify fails and names it: every installed binary
# older than this branch now refuses to open the database.
#
# Emits has_failures when any check failed or couldn't run, with a context
# that names the failing checks, test names and the first compiler or clippy
# errors (or the failing script test cases), which implement reads as its prior
# context. The FLOW_OUTPUT also
# carries `passed` and `checks` ({name, status, summary, seconds}) as structured output.
# Check times (#4166): `seconds` is how long the check took, in whole seconds (0 for a
# skipped check), and the PASS: line and the FAIL: [name] headers show it after each
# name, `cargo build (82 s)`. The names themselves, and so the signature below, don't
# change. `load_at_start` is the 1-minute load average when verify started, so a slow run
# can be told apart from a busy machine; it is "" when it can't be read.
# It also carries a failure signature (#3486): `failures`, a sorted, unique list
# of `<check>: <item>` entries (one per compiler or clippy error and location,
# failing test, validate FAIL line, failed smoke or failing script test case; the
# check name alone for fmt, the schema tripwire and any failure whose log yields
# no item), capped at 200 entries, and `failure_count`, the full entry count.
# Every test nextest counts as failed is named, in the context and the signature (#4131): one
# that ran out of time (.config/nextest.toml's slow-timeout) with ` (timed out)`, one that a
# signal ended with the signal, e.g. ` (SIGKILL)` (nextest_failing in lib-test-when.sh).
# Leaky tests (#3535): the names of tests nextest reports as LEAK (they left a child
# process or handle behind) are added to that nextest check's summary, e.g.
# `3 passed (1 leaky: conductor-cli tests::foo)` (at most 5, then `+K more`), and all
# of them are listed in a top-level `leaky` array of `<check>: <test>`. A leak stays a
# pass; it is a warning, not a failure.
# Tested commit (#4022): every output also carries `tested_sha`, the HEAD verify ran on,
# so the PR body's `## Verification` can name it and a merge step can skip a suite that
# already passed on the head being merged (verified-sha.sh). It is that SHA only when the
# tracked files were clean at the start (untracked files are ignored, as fmt-fix.sh does)
# and HEAD hasn't moved by the time the output is written; otherwise it is "", so the
# record never claims a commit verify didn't test.
# Skipped checks add nothing, and a pass emits [] and 0. verify-progress.sh reads
# the last two verifies' signatures to decide whether ticket-to-pr gets one more
# fix attempt.
# Fixer checks (#3990): every output also carries `fix_checks`, the Markdown list
# vc_fix_checks builds from verify.toml of the build, lint and single-test commands the
# fix-verify agent may run once after its edits. fix-verify reads it as {{fix_checks}}.
# It is empty when [fix] run_checks = false or the config failed to load.
#
# Flaky-test rerun (#3485): after the per-crate nextest pass, the test fns the diff
# adds or changes (#[test]/#[tokio::test] fns whose lines overlap a changed hunk) are
# rerun VERIFY_RERUNS more times with --retries 0, for the crates whose main nextest
# run passed. A failure on any rerun fails the `flaky tests` check, which names the
# test and the rerun, with one signature entry per failing test. The check is skipped
# above VERIFY_RERUN_MAX_TESTS changed tests and starts no new rerun after
# VERIFY_RERUN_BUDGET seconds. It records nothing when no test changed, and needs the
# diff (it is off under VERIFY_CRATES).
#
# The plan is made with the parser conductor of lib-verify-config.sh (VERIFY_CONFIG_CONDUCTOR,
# else `conductor`, never the config's `conductor` key). A conductor without the subcommand
# (older than 0.29.0) gets a warning and every check, as for an unknown diff.
#
# Env: FEATURE_BASE_BRANCH (default main; passed on to [[test_when]] commands). VERIFY_CRATES overrides the crate
# list (space-separated), for testing. VERIFY_CONFIG overrides the config path. VERIFY_RERUNS (default 5),
# VERIFY_RERUN_MAX_TESTS (default 50) and VERIFY_RERUN_BUDGET (default 120, seconds)
# bound the flaky-test rerun. VERIFY_LOADAVG_FILE replaces /proc/loadavg as the first source
# of load_at_start, for testing.
#
# Call sites: ticket-to-pr.wf, iterate-pr.wf and quick-fix-pr.wf call this as
# `script verify` with FEATURE_BASE_BRANCH = {{feature_base_branch}} (twice in
# the first two, four times in quick-fix-pr), as does the quick-fix-pr.wft
# template. A change to the path or env must be made in every one. A shared
# sub-workflow would hide verify's markers behind the call's name, which the
# callers' `if verify.has_failures` and fail-verify's resume guidance rely on.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1
# shellcheck source=lib-test-when.sh
source "$(lib_path lib-test-when.sh)" || exit 1

base="${FEATURE_BASE_BRANCH:-main}"

# Resolved here: the unset loop below removes the pipeline layer variables lib_path searches.
# A lookup error (two files for it) is kept for the smokes check to report.
layer_repo="${CONDUCTOR_PIPELINE_REPO:-}"
layer_base="${CONDUCTOR_PIPELINE_BASE:-}"
smoke_lookup_error=""
smoke_script=$(lib_path smoke-workflows 2>&1) || { smoke_lookup_error="${smoke_script}"; smoke_script=""; }

# The engine exports the workflow's inputs and context to script steps as
# CONDUCTOR_* and FLOW_* variables (CONDUCTOR_TICKET_ID and the like). Every
# cargo command below would pass them on to the tests, so a test that reads
# the environment behaves differently inside a run than locally or in CI
# (#3311). Unset them so the checks see the developer's environment. Keep
# CONDUCTOR_HOME and CONDUCTOR_DB_PATH: they're set by whoever runs verify, not
# by the engine, and `conductor workflow validate` below must not fall back to
# the real ~/.conductor when verify runs against a scratch home.
while IFS= read -r var; do
  unset "${var}"
done < <(compgen -e | grep -E '^(CONDUCTOR|FLOW)_' | grep -vxE 'CONDUCTOR_(HOME|DB_PATH)')

# The commit under test (#4022): HEAD, when the tracked files are clean. emit() checks
# that HEAD hasn't moved before it records it as `tested_sha`.
start_sha=$(git rev-parse HEAD 2>/dev/null || true)
start_clean=""
if [ -n "${start_sha}" ] && st=$(git status --porcelain --untracked-files=no 2>/dev/null) \
  && [ -z "${st}" ]; then
  start_clean=1
fi

# load_avg_1m — the 1-minute load average (#4166), from ${VERIFY_LOADAVG_FILE:-/proc/loadavg}
# (Linux), else `sysctl -n vm.loadavg` (macOS: `{ 1.23 1.45 1.67 }`), else uptime (the first
# number after `load average[s]:`, a decimal comma read as a dot). Prints "" when none of
# them gives a number; never fails.
load_avg_1m() {
  local v="" f="${VERIFY_LOADAVG_FILE:-/proc/loadavg}" num_re='^[0-9]+([.][0-9]+)?$'
  if [ -r "${f}" ]; then
    v=$(awk '{ print $1; exit }' "${f}" 2>/dev/null)
  fi
  if ! [[ ${v} =~ ${num_re} ]]; then
    v=$({ sysctl -n vm.loadavg | tr -d '{}' | awk '{ print $1; exit }'; } 2>/dev/null)
  fi
  if ! [[ ${v} =~ ${num_re} ]]; then
    v=$({ uptime | sed -n -E 's/.*load averages?:[[:space:]]*([0-9]+([.,][0-9]+)?).*/\1/p' | head -n 1 | tr ',' '.'; } 2>/dev/null)
  fi
  [[ ${v} =~ ${num_re} ]] || v=""
  printf '%s' "${v}"
  return 0
}
# Read before the config, so that every output, a config error's too, carries it.
load_at_start=$(load_avg_1m)

max_context=6000

checks_json='[]'
smokes_json='[]'
failed=0
sig_entries=""
fail_details=""
pass_names=""
leaky_entries=""
fix_checks=""

emit() {
  # $1 = markers JSON, $2 = context, $3 = passed (true/false)
  local tested_sha=""
  if [ -n "${start_clean}" ] && [ "$(git rev-parse HEAD 2>/dev/null)" = "${start_sha}" ]; then
    tested_sha="${start_sha}"
  fi
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --argjson markers "$1" --arg ctx "$2" --argjson passed "$3" --argjson checks "${checks_json}" --argjson smokes "${smokes_json}" --arg sig "${sig_entries}" --arg leaky "${leaky_entries}" --arg fix_checks "${fix_checks}" --arg tested_sha "${tested_sha}" --arg load "${load_at_start}" \
    '($sig | split("\n") | map(select(. != "")) | unique) as $f
     | {markers: $markers, context: $ctx, passed: $passed, checks: $checks, smokes: $smokes, failures: $f[0:200], failure_count: ($f | length), leaky: ($leaky | split("\n") | map(select(. != "")) | unique), fix_checks: $fix_checks, tested_sha: $tested_sha, load_at_start: $load}'
  echo "<<<END_FLOW_OUTPUT>>>"
}

# error_sig LOG — one `header file:line:col` line per distinct compiler or clippy
# error, excluding the "could not compile" and "aborting" summary lines.
error_sig() {
  awk '
    /^error(\[E[0-9]+\])?:/ {
      if (hdr != "") print hdr
      if ($0 ~ /^error: (could not compile|aborting due to)/) { hdr = ""; next }
      hdr = $0; next
    }
    hdr != "" && /^[[:space:]]*-->/ { sub(/^[[:space:]]*--> */, ""); print hdr " @ " $0; hdr = "" }
    END { if (hdr != "") print hdr }
  ' "$1" | sort -u
}

# leaky_tests LOG — the sorted, unique names of tests nextest reports as LEAK or
# LEAK-FAIL (#3535).
leaky_tests() {
  grep -E '^\s*LEAK(-FAIL)? \[' "$1" | sed -E 's/^[[:space:]]*[A-Z-]+ \[[^]]*\][[:space:]]*(\([0-9]+\/[0-9]+\)[[:space:]]*)?//' | sort -u || true
}

# name_leaky SUMMARY NAMES — SUMMARY with the leaky test names (newline-separated)
# added: `(N leaky)` becomes `(N leaky: a, b, +K more)`, at most 5 names. Without
# `(N leaky)` in SUMMARY the names are appended. No names, SUMMARY unchanged.
name_leaky() {
  local summary="$1" names="$2" list total
  if [ -z "${names}" ]; then
    printf '%s' "${summary}"
    return
  fi
  total=$(printf '%s\n' "${names}" | grep -c .)
  list=$(printf '%s\n' "${names}" | head -n 5 | paste -sd '|' - | sed 's/|/, /g')
  [ "${total}" -gt 5 ] && list="${list}, +$((total - 5)) more"
  local leaky_re='\([0-9]+ leaky\)'
  if [[ ${summary} =~ ${leaky_re} ]]; then
    printf '%s' "${summary}" | sed -E "s/\(([0-9]+) leaky\)/(\1 leaky: $(printf '%s' "${list}" | sed -e 's/[\/&]/\\&/g'))/"
  else
    printf '%s (leaky: %s)' "${summary:-nextest}" "${list}"
  fi
}

# Check timer (#4166): start_check sets check_t0 just before a check's command, and the
# next record consumes it as the check's `seconds` (whole seconds from SECONDS). A record
# with no timer set (a skip, or a second record after a timed one) gets 0.
check_t0=""
start_check() { check_t0=${SECONDS}; }

# record NAME STATUS SUMMARY [DETAIL [ITEMS]]
# ITEMS (newline-separated) are the failure signature entries of a failing check;
# without any, the check name alone is the entry. The PASS: names and the FAIL: [name]
# headers carry the time, ` (N s)`; the signature entries keep the bare name.
record() {
  local secs=0
  if [ -n "${check_t0}" ]; then
    secs=$((SECONDS - check_t0))
  fi
  check_t0=""
  checks_json=$(jq -c --arg n "$1" --arg s "$2" --arg m "$3" --argjson secs "${secs}" '. + [{name: $n, status: $s, summary: $m, seconds: $secs}]' <<< "${checks_json}")
  case "$2" in
    fail)
      failed=1
      if [ -n "${5:-}" ]; then
        sig_entries="${sig_entries}
$(printf '%s\n' "$5" | grep . | sed "s|^|$1: |")"
      else
        sig_entries="${sig_entries}
$1"
      fi
      fail_details="${fail_details}
[$1 (${secs} s)] $3${4:+
$4}"
      ;;
    pass) pass_names="${pass_names:+${pass_names}, }$1 (${secs} s)" ;;
  esac
}

# --- Config ----------------------------------------------------------------
# A config error fails verify loudly: guessing the crates or the conductor command
# could skip checks.
if ! vc_load; then
  record "verify config" fail "${VC_ERROR}" "${VC_ERROR}"
  emit '["has_failures"]' "FAIL:${fail_details}" false
  exit 0
fi
fix_checks=$(vc_fix_checks)
cmd_mode=0
vc_command_mode && cmd_mode=1
conductor_cmd=("${VC_CONDUCTOR[@]}")

# --- Which checks run (#3706) ----------------------------------------------
# `conductor pipeline verify-plan` decides from the changed files (the diff against the
# merge base plus the untracked files) and the config: the crates, validate, the smokes
# and their targets, the script tests, the [commands], or the message when nothing needs
# checking. Only a successful diff can skip the checks: when the merge base or the diff
# fails, the plan has unknown_diff and checks every crate, since skipping would hide
# breakage. VERIFY_CRATES (cargo mode) replaces the crate list and needs no diff: the
# plan reads an empty change list, which still checks the config and the crates. A
# conductor without the subcommand (older than 0.29.0) checks everything too.
crates=()
validate_pipeline=0
script_tests=0
smoke_workflows=0
smoke_unknown=0
run_cmds=0
all_changed=""
merge_base=""
plan_skip=""
# The plan's [[test_when]] entries (#3785), as parallel arrays (bash 3.2 has no
# associative arrays): check name, 1 when matched, repeat, command, paths joined by ", ".
# (The command array isn't named tw_run: that is lib-test-when.sh's runner.)
tw_count=0
tw_names=()
tw_matched=()
tw_repeat=()
tw_cmds=()
tw_paths=()
verify_crates_override=0
plan_args=(--base "${base}")
if [ "${cmd_mode}" -eq 0 ] && [ -n "${VERIFY_CRATES:-}" ]; then
  verify_crates_override=1
  plan_args=(--paths /dev/null)
fi
if vc_plan "${plan_args[@]}"; then
  if ! plan_vars=$(jq -r '@sh "plan_skip=\(.skip // "")",
      @sh "merge_base=\(.merge_base // "")",
      @sh "all_changed=\(.changed | join("\n"))",
      "validate_pipeline=\(if .validate then 1 else 0 end)",
      "script_tests=\(if .script_tests then 1 else 0 end)",
      "smoke_workflows=\(if .smoke then 1 else 0 end)",
      "smoke_unknown=\(if .unknown_diff then 1 else 0 end)",
      "run_cmds=\(if .commands then 1 else 0 end)",
      @sh "crates=(\(.crates))",
      "tw_count=\(.test_when // [] | length)",
      @sh "tw_names=(\(.test_when // [] | map(.name)))",
      @sh "tw_matched=(\(.test_when // [] | map(if .matched then 1 else 0 end)))",
      @sh "tw_repeat=(\(.test_when // [] | map(.repeat)))",
      @sh "tw_cmds=(\(.test_when // [] | map(.run)))",
      @sh "tw_paths=(\(.test_when // [] | map(.paths | join(", "))))"' <<< "${VC_PLAN}" 2>&1); then
    record "verify config" fail "verify-plan printed an unreadable plan" "${plan_vars}"
    emit '["has_failures"]' "FAIL:${fail_details}" false
    exit 0
  fi
  eval "${plan_vars}"
elif [ "${VC_PLAN_UNAVAILABLE:-0}" -eq 1 ]; then
  echo "WARNING: ${VC_ERROR}; checking everything" >&2
  if ! vc_resolve_crates; then
    record "verify config" fail "${VC_ERROR}" "${VC_ERROR}"
    emit '["has_failures"]' "FAIL:${fail_details}" false
    exit 0
  fi
  while IFS= read -r name; do
    [ -n "${name}" ] && crates+=("${name}")
  done < <(vc_crate_names)
  validate_pipeline=1
  script_tests=1
  smoke_unknown=1
  run_cmds=1
else
  record "verify config" fail "${VC_ERROR}" "${VC_ERROR}"
  emit '["has_failures"]' "FAIL:${fail_details}" false
  exit 0
fi
if [ "${verify_crates_override}" -eq 1 ]; then
  read -ra crates <<< "${VERIFY_CRATES}"
  validate_pipeline=0
  script_tests=0
  smoke_workflows=0
  smoke_unknown=0
  all_changed=""
  merge_base=""
  plan_skip=""
  # No diff was read, so no [[test_when]] entry can match: none is run or recorded.
  tw_count=0
fi

# record_test_when_skip I — record [[test_when]] entry I, which no changed file matched,
# as skipped with its paths (#3785).
record_test_when_skip() {
  record "${tw_names[$1]}" skipped "skipped: no change under ${tw_paths[$1]}"
}

if [ -n "${plan_skip}" ]; then
  # Nothing matched (a match clears the plan's skip), but the skips are still reported.
  tw_i=0
  while [ "${tw_i}" -lt "${tw_count}" ]; do
    record_test_when_skip "${tw_i}"
    tw_i=$((tw_i + 1))
  done
  emit '[]' "PASS: ${plan_skip}" true
  exit 0
fi

logs=$(mktemp -d)
trap 'rm -rf "${logs}"' EXIT

# Tripwire: every schema version in the real database before the checks (read-only). The
# tables are found in the database, not through this branch's build, which doesn't exist
# yet and may fail to compile.
schema_before=""
if ! schema_before=$(real_schema_versions); then
  echo "WARNING: could not read the schema versions of $(real_db_path) (${schema_before}); the schema tripwire is off" >&2
  schema_before=""
fi

# first_errors LOG — the first compiler or clippy errors, else the log's tail.
first_errors() {
  local out
  out=$(grep -E -A10 '^error(\[E[0-9]+\])?:' "$1" | head -n 60)
  [ -n "${out}" ] || out=$(tail -n 30 "$1")
  printf '%s' "${out}"
}

# changed_tests CRATE — the sorted, unique names of the test fns under CRATE/ whose
# lines overlap a changed line range of the diff against the merge base (an untracked
# file counts as wholly changed). A test starts at its #[test]-style attribute and ends
# at the closing brace at the fn's indentation, or at the next test attribute or EOF.
changed_tests() {
  local crate="$1" f ranges diff_out
  while IFS= read -r f; do
    case "${f}" in "${crate}/"*.rs) ;; *) continue ;; esac
    [ -f "${f}" ] || continue
    if git ls-files --error-unmatch -- "${f}" > /dev/null 2>&1; then
      if ! diff_out=$(git diff -U0 "${merge_base}" -- "${f}" 2>&1); then
        # Not "no tests changed": say so, so the caller records a skipped check.
        echo "WARNING: git diff failed for ${f}; its changed tests can't be selected" >&2
        printf '%s\n' "${f}" >> "${logs}/changed-tests-diff-failed"
        continue
      fi
      ranges=$(printf '%s\n' "${diff_out}" | sed -n -E 's/^@@ -[0-9,]+ \+([0-9]+)(,([0-9]+))? @@.*/\1 \3/p' |
        awk '{ d = ($2 == "" ? 1 : $2); if (d == 0) d = 1; printf "%s %s;", $1, $1 + d - 1 }')
    else
      ranges="1 999999999;"
    fi
    [ -n "${ranges}" ] || continue
    awk -v r="${ranges}" '
      BEGIN { n = split(r, rs, ";"); for (i = 1; i <= n; i++) { split(rs[i], p, " "); lo[i] = p[1]; hi[i] = p[2] } }
      function flush(endl,   i) {
        if (name != "") for (i = 1; i <= n; i++) if (lo[i] != "" && lo[i] + 0 <= endl && hi[i] + 0 >= start) { print name; break }
        name = ""; inbody = 0
      }
      /^[[:space:]]*#\[([A-Za-z_]+::)*test(\(.*\))?\]/ { if (inbody) flush(NR - 1); pending = 1; start = NR; next }
      pending && /(^|[[:space:]])fn[[:space:]]+[A-Za-z_]/ {
        l = " " $0; sub(/^.*[[:space:]]fn[[:space:]]+/, "", l); match(l, /^[A-Za-z0-9_]+/); name = substr(l, 1, RLENGTH)
        match($0, /^[[:space:]]*/); ind = substr($0, 1, RLENGTH); inbody = 1; pending = 0; next
      }
      inbody && $0 == ind "}" { flush(NR); next }
      END { if (inbody) flush(NR) }
    ' "${f}"
  done <<< "${all_changed}" | sort -u
}

# run_cmd_check NAME COMMAND — run a configured command (#3625) with bash -c and record
# it as check NAME; a failure's signature entry is NAME alone. Returns its exit status.
cmd_log_n=0
run_cmd_check() {
  local name="$1" cmd="$2" log status=0
  cmd_log_n=$((cmd_log_n + 1))
  log="${logs}/cmd-${cmd_log_n}.log"
  start_check
  bash -c "${cmd}" > "${log}" 2>&1 < /dev/null || status=$?
  if [ "${status}" -eq 0 ]; then
    record "${name}" pass "ok"
  else
    record "${name}" fail "exited ${status}" "Command: ${cmd}
$(cmd_errors "${log}")"
  fi
  return "${status}"
}

# run_test_when NAME COMMAND REPEAT N — run a [[test_when]] command (#3785) with
# lib-test-when.sh's tw_run (FEATURE_BASE_BRANCH set, up to REPEAT times, stopping at the
# first failure) and record it as check NAME. Each run has its own log (N numbers the
# entry), so a failure's detail is the failing run's, with the failing tests it names. A
# failure's signature entry is NAME alone.
run_test_when() {
  start_check
  FEATURE_BASE_BRANCH="${base}" tw_run "$1" "$2" "$3" "${logs}" "$4"
  if [ "${TW_STATUS}" = "pass" ]; then
    record "$1" pass "${TW_SUMMARY}"
  else
    record "$1" fail "${TW_SUMMARY}" "${TW_DETAIL}"
  fi
}

# --- configured commands (command mode, #3625) ---------------------------------
# build first; a failed build skips the tests, which would only repeat it. lint doesn't
# depend on the build, so it always runs.
build_ok=0
if [ "${cmd_mode}" -eq 1 ]; then
  build_ok=1
  if [ "${run_cmds}" -eq 1 ]; then
    if [ -n "${VC_CMD_BUILD}" ] && ! run_cmd_check "build" "${VC_CMD_BUILD}"; then
      build_ok=0
    fi
    while IFS="${_VC_TAB}" read -r name cmd; do
      [ -n "${name}" ] || continue
      if [ "${build_ok}" -eq 1 ]; then
        run_cmd_check "${name}" "${cmd}" || true
      else
        record "${name}" skipped "not run: build failed"
      fi
    done < <(vc_cmd_checks test)
    while IFS="${_VC_TAB}" read -r name cmd; do
      [ -n "${name}" ] || continue
      run_cmd_check "${name}" "${cmd}" || true
    done < <(vc_cmd_checks lint)
  fi
fi

# --- cargo build -------------------------------------------------------------
# The other checks would only repeat a build failure, so they're skipped then.
if [ "${cmd_mode}" -eq 0 ]; then
  start_check
  if cargo build > "${logs}/build.log" 2>&1; then
    build_ok=1
    record "cargo build" pass "ok"
  else
    record "cargo build" fail "build failed" "$(first_errors "${logs}/build.log")" "$(error_sig "${logs}/build.log")"
    for crate in ${crates[@]+"${crates[@]}"}; do
      record "cargo nextest -p ${crate}" skipped "not run: cargo build failed"
      record "cargo clippy -p ${crate}" skipped "not run: cargo build failed"
    done
  fi
fi

if [ "${cmd_mode}" -eq 0 ] && [ "${failed}" -eq 0 ]; then
  # --- cargo nextest, per crate ----------------------------------------------
  nextest_passed=""
  for crate in ${crates[@]+"${crates[@]}"}; do
    features=()
    read -ra features <<< "$(vc_features "${crate}")"
    log="${logs}/nextest-${crate}.log"
    nextest_status=0
    start_check
    cargo nextest run -p "${crate}" --no-fail-fast --no-tests=pass "${features[@]+"${features[@]}"}" > "${log}" 2>&1 || nextest_status=$?
    summary=$(grep -E '^\s*Summary \[' "${log}" | tail -n 1 | sed -E 's/^[[:space:]]*Summary \[[^]]*\][[:space:]]*//')
    leaks=$(leaky_tests "${log}")
    if [ -n "${leaks}" ]; then
      summary=$(name_leaky "${summary}" "${leaks}")
      leaky_entries="${leaky_entries}
$(printf '%s\n' "${leaks}" | sed "s/^/cargo nextest -p ${crate}: /")"
    fi
    if [ "${nextest_status}" -eq 0 ]; then
      record "cargo nextest -p ${crate}" pass "${summary:-passed}"
      nextest_passed="${nextest_passed} ${crate}"
    else
      all_failing=$(nextest_failing "${log}")
      # The detail shows 20 names, those with a reason (timed out, a signal) first, so that a
      # hung test is never among the ones cut off (#4131).
      failing=$({
        printf '%s\n' "${all_failing}" | grep -E ' \([^()]+\)$'
        printf '%s\n' "${all_failing}" | grep -vE ' \([^()]+\)$'
      } | grep . | head -n 20 || true)
      if [ -n "${failing}" ]; then
        panics=$(grep -E "panicked at|assertion .* failed|left: |right: " "${log}" | head -n 20)
        record "cargo nextest -p ${crate}" fail "${summary:-tests failed}" "Failing tests:
${failing}${panics:+
${panics}}" "${all_failing}"
      else
        # No test failed, so it didn't compile or nextest couldn't run.
        record "cargo nextest -p ${crate}" fail "nextest exited ${nextest_status} without a test result" "$(first_errors "${log}")" "$(error_sig "${log}")"
      fi
    fi
  done

  # --- flaky-test rerun (#3485) ----------------------------------------------
  # The tests this diff adds or changes ran once above. Rerun just those, so a
  # timing-dependent new test fails here and not in CI. Only crates whose main run
  # passed take part: a failing crate goes back to implement first.
  rerun_n="${VERIFY_RERUNS:-5}"
  rerun_max="${VERIFY_RERUN_MAX_TESTS:-50}"
  rerun_budget="${VERIFY_RERUN_BUDGET:-120}"
  rerun_crates=()
  rerun_exprs=()
  rerun_total=0
  rm -f "${logs}/changed-tests-diff-failed"
  if [ -z "${merge_base:-}" ]; then
    # Diffing against HEAD would list only uncommitted changes and select no tests.
    if [ -n "${nextest_passed}" ]; then
      echo "WARNING: no merge base with ${base}; changed tests can't be selected for the flaky rerun" >&2
      record "flaky tests" skipped "not run: no merge base with the base branch; changed tests can't be selected"
    fi
    nextest_passed=""
  fi
  for crate in ${nextest_passed}; do
    names=$(changed_tests "${crate}")
    [ -n "${names}" ] || continue
    rerun_total=$((rerun_total + $(printf '%s\n' "${names}" | grep -c .)))
    rerun_crates+=("${crate}")
    rerun_exprs+=("test(/(^|::)($(printf '%s\n' "${names}" | paste -sd'|' -))\$/)")
  done
  if [ -s "${logs}/changed-tests-diff-failed" ]; then
    record "flaky tests" skipped "not run: git diff failed for $(paste -sd' ' "${logs}/changed-tests-diff-failed"); changed tests can't be selected"
  elif [ "${rerun_total}" -gt "${rerun_max}" ]; then
    record "flaky tests" skipped "not run: ${rerun_total} tests changed (limit ${rerun_max})"
  elif [ "${rerun_total}" -gt 0 ]; then
    rerun_start=${SECONDS}
    rerun_done=0
    rerun_capped=0
    rerun_fail_at=0
    rerun_fail_names=""
    rerun_fail_detail=""
    i=1
    while [ "${i}" -le "${rerun_n}" ]; do
      if [ "${i}" -gt 1 ] && [ $((SECONDS - rerun_start)) -ge "${rerun_budget}" ]; then
        rerun_capped=1
        break
      fi
      for idx in "${!rerun_crates[@]}"; do
        crate="${rerun_crates[${idx}]}"
        features=()
        read -ra features <<< "$(vc_features "${crate}")"
        log="${logs}/rerun-${crate}-${i}.log"
        rerun_status=0
        cargo nextest run -p "${crate}" --no-fail-fast --retries 0 "${features[@]+"${features[@]}"}" -E "${rerun_exprs[${idx}]}" > "${log}" 2>&1 || rerun_status=$?
        [ "${rerun_status}" -eq 0 ] && continue
        rerun_fail_at=${i}
        failing=$(nextest_failing "${log}")
        if [ -n "${failing}" ]; then
          rerun_fail_names="${rerun_fail_names:+${rerun_fail_names}
}${failing}"
          rerun_fail_detail="${rerun_fail_detail}$(grep -E "panicked at|assertion .* failed|left: |right: " "${log}" | head -n 10)
"
        elif grep -q 'no tests to run' "${log}"; then
          # Without --no-tests=pass nextest fails an empty selection: the filter
          # named tests that were not built or not found, so nothing was rerun.
          rerun_fail_names="${rerun_fail_names:+${rerun_fail_names}
}${crate} (the rerun filter matched no tests)"
          rerun_fail_detail="${rerun_fail_detail}$(tail -n 5 "${log}")
"
        else
          rerun_fail_names="${rerun_fail_names:+${rerun_fail_names}
}${crate} (nextest exited ${rerun_status} without a test result)"
          rerun_fail_detail="${rerun_fail_detail}$(first_errors "${log}")
"
        fi
      done
      [ "${rerun_fail_at}" -eq 0 ] || break
      rerun_done=${i}
      i=$((i + 1))
    done
    # The flaky check's time is the whole rerun loop.
    check_t0=${rerun_start}
    if [ "${rerun_fail_at}" -eq 0 ]; then
      cap_note=""
      [ "${rerun_capped}" -eq 1 ] && cap_note=" (stopped at the ${rerun_budget}s time cap)"
      record "flaky tests" pass "${rerun_total} changed tests passed ${rerun_done} reruns${cap_note}"
    else
      record "flaky tests" fail "$(printf '%s\n' "${rerun_fail_names}" | grep -c .) of ${rerun_total} changed tests failed rerun ${rerun_fail_at} of ${rerun_n}" "Flaky tests (passed the first run, failed a rerun):
${rerun_fail_names}
${rerun_fail_detail}" "${rerun_fail_names}"
    fi
  fi

  # --- cargo clippy, per crate -----------------------------------------------
  for crate in ${crates[@]+"${crates[@]}"}; do
    log="${logs}/clippy-${crate}.log"
    start_check
    if cargo clippy -p "${crate}" --all-targets ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"} -- -D warnings > "${log}" 2>&1; then
      record "cargo clippy -p ${crate}" pass "no warnings"
    else
      record "cargo clippy -p ${crate}" fail "clippy reported errors" "$(first_errors "${log}")" "$(error_sig "${log}")"
    fi
  done
fi

# --- [[test_when]] suites (#3785) ------------------------------------------------
# After the mode's own checks, in either mode, and not behind a failed nextest or clippy:
# a separate suite, whose failure the fixer should see too. A failed build skips it. In
# command mode build_ok is 1 when no build ran (none configured, or only .conductor/ or
# Markdown changed), so a suite that needs a build builds it itself.
tw_i=0
while [ "${tw_i}" -lt "${tw_count}" ]; do
  if [ "${tw_matched[${tw_i}]}" -ne 1 ]; then
    record_test_when_skip "${tw_i}"
  elif [ "${build_ok}" -eq 0 ]; then
    if [ "${cmd_mode}" -eq 1 ]; then
      record "${tw_names[${tw_i}]}" skipped "not run: build failed"
    else
      record "${tw_names[${tw_i}]}" skipped "not run: cargo build failed"
    fi
  else
    run_test_when "${tw_names[${tw_i}]}" "${tw_cmds[${tw_i}]}" "${tw_repeat[${tw_i}]}" "$((tw_i + 1))"
  fi
  tw_i=$((tw_i + 1))
done

# --- conductor workflow validate ------------------------------------------------
# Uses the conductor built above from this worktree, so a change to the
# validator itself is checked by the new code. Static validate is read-only and
# never migrates the database (#3470), so it runs in the caller's environment
# (--templates resolves scripts from the worktree, #3455). One failure mode remains:
# the real database's schema newer than this build (another branch's build or a newer
# installed conductor migrated it) makes the read-only open fail with a schema error
# unrelated to the change. That error has no FAIL/✗ line, so the detail below falls
# back to the log's tail; the fix is to rebuild from a branch with that migration.
# In command mode the build is the repo's app, not conductor, so validate doesn't wait on it.
if [ "${validate_pipeline}" -eq 1 ]; then
  if [ "${cmd_mode}" -eq 0 ] && [ "${build_ok}" -eq 0 ]; then
    record "conductor workflow validate" skipped "not run: cargo build failed"
  elif start_check && "${conductor_cmd[@]}" workflow validate --all ${VC_TEMPLATES:+--templates} --path . > "${logs}/validate.log" 2>&1; then
    record "conductor workflow validate" pass "$(tail -n 1 "${logs}/validate.log")"
  else
    record "conductor workflow validate" fail "workflow or template validation failed" "$(grep -E '^(FAIL|\s*✗)' "${logs}/validate.log" | head -n 40 | grep . || tail -n 5 "${logs}/validate.log")" "$(grep -E '^(FAIL|\s*✗)' "${logs}/validate.log" | sed -E 's/^[[:space:]]+//' | sort -u)"
  fi
fi

# --- workflow smokes -----------------------------------------------------------
# CLAUDE.md's required `validate --dry-run` of each changed workflow and its callers
# (#3453). Skipped after a build or validate failure: a smoke of a broken build or a
# statically invalid workflow says nothing new. A skip inside smoke-workflows.sh (a
# required input with no value) is recorded in `smokes` but isn't a failure.
if [ "${smoke_workflows}" -eq 1 ] || { [ "${smoke_unknown}" -eq 1 ] && [ "${validate_pipeline}" -eq 1 ]; }; then
  if [ "${smoke_workflows}" -eq 0 ]; then
    record "workflow smokes" skipped "not run: could not list the changed files"
  elif [ "${cmd_mode}" -eq 0 ] && [ "${build_ok}" -eq 0 ]; then
    record "workflow smokes" skipped "not run: cargo build failed"
  elif [ "$(printf '%s' "${checks_json}" | jq -r '[.[] | select(.name == "conductor workflow validate") | .status][0]')" != "pass" ]; then
    record "workflow smokes" skipped "not run: conductor workflow validate failed"
  elif [ -n "${smoke_lookup_error}" ]; then
    record "workflow smokes" fail "smoke-workflows could not be found" "${smoke_lookup_error}"
  else
    smoke_status=0
    # The targets are the plan's (smokes, smoke_skips), passed as SMOKE_PLAN.
    printf '%s\n' "${VC_PLAN}" > "${logs}/plan.json"
    start_check
    # The layer variables go back for this one call: a repo's override needs them to find
    # lib-path.sh and the base's libraries.
    smoke_out=$(CONDUCTOR_PIPELINE_REPO="${layer_repo}" CONDUCTOR_PIPELINE_BASE="${layer_base}" \
      SMOKE_PLAN="${logs}/plan.json" lib_run "${smoke_script}" < /dev/null 2> "${logs}/smokes.err") || smoke_status=$?
    if smoke_json=$(jq -c '.smokes | arrays' <<< "${smoke_out}" 2>/dev/null) && [ -n "${smoke_json}" ]; then
      smokes_json="${smoke_json}"
      counts=$(jq -r '[(map(select(.status == "pass")) | length), (map(select(.status == "skip")) | length), (map(select(.status == "fail")) | length)] | "\(.[0]) passed, \(.[1]) skipped, \(.[2]) failed"' <<< "${smokes_json}")
      if [ "${smoke_status}" -eq 0 ]; then
        record "workflow smokes" pass "${counts}"
      else
        record "workflow smokes" fail "${counts}" "$(jq -r '.[] | select(.status == "fail") | "\(.workflow) (\(.reason))\(if .run_id != "" then " run " + .run_id else "" end):\n\(.detail)"' <<< "${smokes_json}" | head -n 40)" "$(jq -r '.[] | select(.status == "fail") | .workflow' <<< "${smokes_json}")"
      fi
    else
      record "workflow smokes" fail "smoke-workflows.sh exited ${smoke_status} without a result" "$(tail -n 20 "${logs}/smokes.err")"
    fi
  fi
fi

# --- pipeline script tests -----------------------------------------------------
# Needs no cargo build, so it runs even when the build failed.
if [ "${script_tests}" -eq 1 ]; then
  log="${logs}/script-tests.log"
  if [ ! -f .conductor/tests/run.sh ]; then
    record "pipeline script tests" skipped "not run: no .conductor/tests/run.sh"
  else
    script_status=0
    start_check
    bash .conductor/tests/run.sh > "${log}" 2>&1 || script_status=$?
    summary=$(grep -E '^passed: [0-9]+, failed: [0-9]+$' "${log}" | tail -n 1)
    if [ "${script_status}" -eq 0 ]; then
      record "pipeline script tests" pass "${summary:-passed}"
    else
      detail=$(grep -E -A3 '^FAIL  ' "${log}" | head -n 60)
      [ -n "${detail}" ] || detail=$(tail -n 30 "${log}")
      record "pipeline script tests" fail "${summary:-run.sh exited ${script_status}}" "Failing cases:
${detail}" "$(grep -E '^FAIL  ' "${log}" | sed -E 's/^FAIL  +//' | sort -u)"
    fi
  fi
fi

# --- cargo fmt -----------------------------------------------------------------
# fmt-fix runs just before verify, so a failure here means rustfmt itself
# couldn't format the code, usually a parse error. Command mode's lint commands cover
# formatting instead.
if [ "${cmd_mode}" -eq 0 ]; then
  start_check
  if cargo fmt --all --check -- --color never > "${logs}/fmt.log" 2>&1; then
    record "cargo fmt" pass "ok"
  else
    record "cargo fmt" fail "cargo fmt --all --check failed after fmt-fix (rustfmt couldn't format the code, usually a parse error)" "$(head -n 30 "${logs}/fmt.log")"
  fi
fi

# --- schema tripwire -----------------------------------------------------------
# Recorded only when it trips.
if [ -n "${schema_before}" ]; then
  schema_change=""
  if ! schema_after=$(real_schema_versions); then
    schema_change="its schema versions can't be read any more (${schema_after})"
  elif [ "${schema_after}" != "${schema_before}" ]; then
    schema_change=$(schema_changes "${schema_before}" "${schema_after}")
  fi
  if [ -n "${schema_change}" ]; then
    record "conductor database schema" fail "the real conductor database changed during verify: ${schema_change}" \
      "Something in this verify opened $(real_db_path) with this branch's build and migrated it. Every installed conductor older than this branch (the MCP server, TUI, web, and the conductor that running workflows' script steps call) now refuses to open it. Find the caller that ran this branch's build outside lib-branch-home.sh, and tell the user: they must install this branch's build or restore the database."
  fi
fi

if [ "${failed}" -eq 0 ]; then
  emit '[]' "PASS: ${pass_names:-no checks ran}." true
else
  context="FAIL:${fail_details}"
  context="${context:0:${max_context}}"
  [ -n "${pass_names}" ] && context="${context}
PASS: ${pass_names}."
  emit '["has_failures"]' "${context}" false
fi

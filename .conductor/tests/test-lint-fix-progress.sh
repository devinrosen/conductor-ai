#!/usr/bin/env bash
# lint-fix-progress.sh: lint-fix stops at the first fix round that changes nothing (#3667).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# entry STEP ITERATION CONTEXT [STRUCTURED_OUTPUT_JSON] — a prior_contexts entry;
# the structured output is stored as a JSON string, as the engine does.
entry() {
  jq -cn --arg s "$1" --argjson i "$2" --arg ctx "$3" --arg so "${4:-}" \
    '{step: $s, iteration: $i, context: $ctx, markers: [],
      structured_output: (if $so == "" then null else $so end)}'
}
arr() { jq -cs '.'; }

LINT='FAIL: clippy
Command: cargo clippy --workspace -- -D warnings'
RELINT='FAIL: clippy again
Command: cargo clippy --workspace -- -D warnings'
IMPL='No change made: verify.toml has an unknown [commands] table, nothing to fix in code.'

repo=$(scratch_repo)
commit_file "$repo" src/a.rs "fn a() {}" "init"
cd "$repo" || die "cd failed"

# snapshot_so PRIOR_CONTEXTS — run snapshot mode here and print its FLOW_OUTPUT.
snapshot_so() {
  run_script lint-fix-progress.sh LINT_FIX_MODE=snapshot PRIOR_CONTEXTS="$1"
  flow_output
}

case_begin "snapshot passes analyze-lint's context through with a fingerprint"
pc=$({ entry plan 0 "the plan"; entry analyze-lint 0 "$LINT"; } | arr)
run_script lint-fix-progress.sh LINT_FIX_MODE=snapshot PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_no_markers
assert_jq ".context == $(jq -cn --arg c "$LINT" '$c')"
assert_jq '(.fingerprint | type) == "string" and (.fingerprint | length) > 0'
assert_jq "(.head) == \"$(git rev-parse HEAD)\""

case_begin "snapshot passes the latest reanalyze-lint context through"
pc=$({ entry analyze-lint 0 "$LINT"; entry lint-fix-impl 0 "$IMPL"; entry reanalyze-lint 0 "$RELINT"; entry lint-fix-progress 0 "changed"; } | arr)
run_script lint-fix-progress.sh LINT_FIX_MODE=snapshot PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_no_markers
assert_jq ".context == $(jq -cn --arg c "$RELINT" '$c')"

case_begin "check fails on an unchanged tree with the agent's explanation and the lint failure"
snap=$(snapshot_so "$(entry analyze-lint 0 "$LINT" | arr)")
pc=$({ entry analyze-lint 0 "$LINT"; entry lint-fix-snapshot 0 "$LINT" "$snap"; entry lint-fix-impl 0 "$IMPL"; entry reanalyze-lint 0 "$RELINT"; } | arr)
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit_nonzero
assert_stderr_contains "made no change in round 1"
assert_stderr_contains "$IMPL"
assert_stderr_contains "FAIL: clippy again"
assert_stderr_contains "the outermost call that led here"
assert_stderr_contains "commit any change you make to tracked files"
for step in workflow:verify workflow:iterate-pr analyze-lint workflow:lint-fix; do
  assert_stderr_contains "--from-step $step"
done
assert_stderr_contains "Under verify-and-merge, push the fix and start a new run instead."

case_begin "check accepts structured_output as an object"
pc=$({ entry lint-fix-snapshot 0 "$LINT" "$snap"; entry lint-fix-impl 0 "$IMPL"; entry reanalyze-lint 0 "$RELINT"; } | arr | jq -c 'map(if .step == "lint-fix-snapshot" then .structured_output |= fromjson else . end)')
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit_nonzero
assert_stderr_contains "made no change"

case_begin "check passes after a new commit"
pc=$({ entry lint-fix-snapshot 0 "$LINT" "$snap"; entry lint-fix-impl 0 "fixed"; entry reanalyze-lint 0 "$RELINT"; } | arr)
commit_file "$repo" src/b.rs "fn b() {}" "fix lint"
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_no_markers
assert_context_contains "changed the tree"
assert_context_contains "FAIL: clippy again"

case_begin "check passes after an uncommitted edit"
snap=$(snapshot_so "$(entry analyze-lint 0 "$LINT" | arr)")
pc=$({ entry lint-fix-snapshot 0 "$LINT" "$snap"; entry lint-fix-impl 0 "edited"; entry reanalyze-lint 0 "$RELINT"; } | arr)
printf 'fn a() { let _x = 1; }\n' > src/a.rs
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_no_markers
git checkout -q -- src/a.rs

case_begin "check passes after adding an untracked file"
snap=$(snapshot_so "$(entry analyze-lint 0 "$LINT" | arr)")
pc=$({ entry lint-fix-snapshot 0 "$LINT" "$snap"; entry lint-fix-impl 0 "added"; entry reanalyze-lint 0 "$RELINT"; } | arr)
printf 'new\n' > src/new.rs
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_no_markers

case_begin "check passes after editing an untracked file"
snap=$(snapshot_so "$(entry analyze-lint 0 "$LINT" | arr)")
pc=$({ entry lint-fix-snapshot 0 "$LINT" "$snap"; entry lint-fix-impl 0 "edited"; entry reanalyze-lint 0 "$RELINT"; } | arr)
printf 'changed\n' > src/new.rs
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit 0
rm -f src/new.rs

case_begin "check uses the latest snapshot across iterations"
old=$(snapshot_so "$(entry analyze-lint 0 "$LINT" | arr)")
commit_file "$repo" src/c.rs "fn c() {}" "round 1 fix"
snap=$(snapshot_so "$(entry reanalyze-lint 0 "$RELINT" | arr)")
pc=$({ entry lint-fix-snapshot 0 "$LINT" "$old"; entry lint-fix-impl 0 "fixed"; entry reanalyze-lint 0 "$RELINT"; entry lint-fix-progress 0 "changed"; entry lint-fix-snapshot 1 "$RELINT" "$snap"; entry lint-fix-impl 1 "$IMPL"; entry reanalyze-lint 1 "$RELINT"; } | arr)
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit_nonzero
assert_stderr_contains "made no change in round 2"

case_begin "check passes with no snapshot or malformed input"
pc=$({ entry analyze-lint 0 "$LINT"; entry lint-fix-impl 0 "$IMPL"; entry reanalyze-lint 0 "$RELINT"; } | arr)
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_no_markers
pc=$({ entry lint-fix-snapshot 0 "$LINT" "{not json"; entry reanalyze-lint 0 "$RELINT"; } | arr)
run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$pc"
assert_exit 0
for input in "" "not json" "null" '{"step":"lint-fix-snapshot"}'; do
  run_script lint-fix-progress.sh LINT_FIX_MODE=check PRIOR_CONTEXTS="$input"
  assert_exit 0
  assert_no_markers
done

case_begin "done emits lint_fixed, whatever PRIOR_CONTEXTS holds"
for input in "$(entry analyze-lint 0 "$LINT" | arr)" "" "not json"; do
  run_script lint-fix-progress.sh LINT_FIX_MODE=done PRIOR_CONTEXTS="$input"
  assert_exit 0
  assert_marker lint_fixed
  assert_context_contains "lint passes"
done

case_begin "an unknown mode fails"
run_script lint-fix-progress.sh LINT_FIX_MODE=bogus PRIOR_CONTEXTS="[]"
assert_exit_nonzero
assert_stderr_contains "LINT_FIX_MODE"

case_begin "a PRIOR_CONTEXTS_FILE that can't be read fails the step and names the file"
D=$(scratch_dir)
run_with_prior_file "$D/missing.json" "$(big_exec_guard)" run_script lint-fix-progress.sh
assert_exit 1
assert_stderr_contains "$D/missing.json"
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"

finish

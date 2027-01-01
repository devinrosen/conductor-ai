#!/usr/bin/env bash
# verify-next.sh: what verify.wf does after a failed round of stages (#4115).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# round STAGE COUNT FAILURES_JSON [FIX_CHECKS] — a `verify` summary entry whose
# structured_output (a JSON string) failed at STAGE; STAGE "pass" is a passing round. The
# stages run build, lint, test, device: those before STAGE passed, those after are not_run.
round() {
  jq -cn --arg st "$1" --argjson n "$2" --argjson f "$3" --arg fc "${4:-}" '
    ["build", "lint", "test", "device"] as $order
    | ($order | index($st)) as $at
    | [$order | to_entries[] | {stage: .value,
        status: (if $st == "pass" then "pass"
                 elif .key < $at then "pass" elif .key == $at then "fail" else "not_run" end)}] as $stages
    | ("FAIL:\n[" + $st + " check] broke") as $ctx
    | {step: "verify", iteration: 0, context: $ctx,
       markers: (if $st == "pass" then [] else ["has_failures"] end),
       structured_output: ({markers: (if $st == "pass" then [] else ["has_failures"] end),
         context: $ctx, passed: ($st == "pass"), failures: $f, failure_count: $n,
         fix_checks: $fc, stages: $stages, stage: "all"} | tojson)}'
}
# stage_entry NAME — a verify-<stage> entry, which the decision ignores.
stage_entry() { jq -cn --arg s "verify-$1" '{step: $s, iteration: 0, context: "x", markers: [], structured_output: null}'; }
step() { jq -cn --arg s "$1" '{step: $s, iteration: 0, context: "x", markers: [], structured_output: null}'; }
arr() { jq -cs '.'; }
# with_checks CHECKS_JSON — sets `.checks` in the structured_output of the round on stdin.
with_checks() { jq -c --argjson c "$1" '.structured_output |= (fromjson | .checks = $c | tojson)'; }
# checks NAME=STATUS... — a `checks` list.
checks() { printf '%s\n' "$@" | jq -Rcs 'split("\n") | map(select(. != "") | capture("^(?<name>[^=]*)=(?<status>.*)$"))'; }

LINT1='["cargo clippy -p a: unused import"]'
LINT2='["cargo clippy -p a: unused import","cargo fmt"]'
TEST3='["nextest: t1","nextest: t2","nextest: t3"]'
TEST1='["nextest: t1"]'
DEV1='["ui-tests: login"]'
BUILD1='["cargo build: E0308"]'

case_begin "a first lint failure goes to the lint agent, with the reproducing commands"
pc=$({ stage_entry build; stage_entry lint; round lint 1 "$LINT1" "- Clippy error: \`cargo clippy\`"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_marker lint_failed
assert_no_marker check_failed
assert_no_marker out_of_fixes
assert_context_contains "Lint fix 1 of 2"
assert_context_contains "[lint check] broke"
assert_context_contains "Clippy error: \`cargo clippy\`"

case_begin "a first build, test or device failure goes to fix-verify"
for st in build test device; do
  pc=$({ round "$st" 1 "$TEST1"; } | arr)
  run_script verify-next.sh PRIOR_CONTEXTS="$pc"
  assert_exit 0
  assert_marker check_failed
  assert_no_marker lint_failed
  assert_context_contains "Fix 1 of 3"
  assert_context_contains "[${st} check] broke"
done

case_begin "the third lint failure, after two lint fixes, stops"
pc=$({ round lint 2 "$LINT2"; step lint-fix-impl; step fmt-fix-post-lint
       round test 1 "$TEST1"; step fix-verify
       round lint 1 "$LINT1"; step lint-fix-impl
       round test 3 "$TEST3"; step fix-verify
       round lint 1 "$LINT1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_marker out_of_fixes
assert_no_marker lint_failed
assert_context_contains "lint fixes are used up"

case_begin "check failures get up to three fixes, then stop"
pc=$({ round build 1 "$BUILD1"; step fix-verify
       round test 1 "$TEST1"; step fix-verify
       round device 1 "$DEV1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
assert_context_contains "Fix 3 of 3"
pc=$({ round build 1 "$BUILD1"; step fix-verify
       round test 1 "$TEST1"; step fix-verify
       round device 1 "$DEV1"; step fix-verify
       round build 1 '["cargo build: E0599"]'; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "fix-verify attempts are used up"

case_begin "lint fixes don't use up the fix-verify attempts"
pc=$({ round lint 1 "$LINT1"; step lint-fix-impl
       round test 3 "$TEST3"; step fix-verify
       round lint 2 "$LINT2"; step lint-fix-impl
       round test 1 "$TEST1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
assert_context_contains "Fix 2 of 3"

case_begin "the same stage with the same list stops"
pc=$({ round test 3 "$TEST3"; step fix-verify; step fmt-fix-pre-reverify; round test 3 "$TEST3"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "same failures"

case_begin "the same stage with a longer list stops"
pc=$({ round test 1 "$TEST1"; step fix-verify; round test 3 "$TEST3"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "didn't shrink (1 → 3)"

case_begin "the same stage with a different list of the same length stops"
pc=$({ round test 1 "$TEST1"; step fix-verify; round test 1 '["nextest: t9"]'; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes

case_begin "the same stage with a shorter list gets another fix"
pc=$({ round test 3 "$TEST3"; step fix-verify; round test 1 "$TEST1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
assert_context_contains "shrank (3 → 1)"
pc=$({ round lint 2 "$LINT2"; step lint-fix-impl; round lint 1 "$LINT1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker lint_failed
assert_context_contains "Lint fix 2 of 2"

case_begin "reaching a later stage is progress, even with a longer list"
pc=$({ round build 1 "$BUILD1"; step fix-verify; round test 3 "$TEST3"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
assert_context_contains "moved from the build stage to the test stage"

case_begin "falling back to an earlier stage goes on too"
pc=$({ round device 1 "$DEV1"; step fix-verify; round lint 1 "$LINT1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker lint_failed
assert_context_contains "moved from the device stage to the lint stage"

case_begin "a summary without stages counts as a check failure"
pc=$(jq -cn '[{step: "verify", context: "FAIL: x", structured_output: ({passed: false, failures: ["x"], failure_count: 1} | tojson)}]')
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
assert_context_contains "unknown stage"

case_begin "only verify entries with a structured output are rounds"
pc=$({ round test 3 "$TEST3"; step fix-verify
       jq -cn '{step: "verify", context: "Sub-workflow verify completed", structured_output: null}'
       round test 1 "$TEST1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
assert_context_contains "shrank (3 → 1)"

case_begin "a passing last verify, no verify, or unreadable input stops"
for input in "" "not json" "null" '{"step":"verify"}' '[]' "$(step plan | arr)" "$(round pass 0 '[]' | arr)"; do
  run_script verify-next.sh PRIOR_CONTEXTS="$input"
  assert_exit 0
  assert_marker out_of_fixes
done

# The rounds of run 01MB1JHJ4A6622RQBBCF2YM2GW (#4656): the fix made the test targets compile,
# so pending snapshots, skipped before, ran for the first time.
COMPILE1='["test targets compile: E0308"]'
SNAP11=$(jq -cn '[range(1; 12) | "pending snapshots: snap\(.)"]')
C_COMPILE_FAIL=$(checks "cargo build=pass" "test targets compile=fail" "pending snapshots=skipped")
C_SNAP_FAIL=$(checks "cargo build=pass" "test targets compile=pass" "pending snapshots=fail")
MOVED='the build stage'"'"'s failure moved from "test targets compile" to "pending snapshots", which couldn'"'"'t run before'

case_begin "a check that couldn't run before failing now gets another fix"
pc=$({ round build 1 "$COMPILE1" | with_checks "$C_COMPILE_FAIL"; step fix-verify
       round build 11 "$SNAP11" | with_checks "$C_SNAP_FAIL"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_exit 0
assert_marker check_failed
assert_no_marker out_of_fixes
assert_context_contains "Fix 2 of 3"
assert_context_contains "$MOVED"

case_begin "a check that failed before failing again beside a newly run one stops"
pc=$({ round build 1 "$COMPILE1" | with_checks "$C_COMPILE_FAIL"; step fix-verify
       round build 4 '["test targets compile: E0599","pending snapshots: a","pending snapshots: b","pending snapshots: c"]' \
         | with_checks "$(checks "cargo build=pass" "test targets compile=fail" "pending snapshots=fail")"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "didn't shrink (1 → 4)"

case_begin "a check that passed before failing now stops, with the same or a higher count"
for n in 1 3; do
  pc=$({ round test 1 '["unit tests: t1"]' | with_checks "$(checks "unit tests=fail" "doc tests=pass")"; step fix-verify
         round test "$n" "$(jq -cn --argjson n "$n" '[range($n) | "doc tests: d\(.)"]')" \
           | with_checks "$(checks "unit tests=pass" "doc tests=fail")"; } | arr)
  run_script verify-next.sh PRIOR_CONTEXTS="$pc"
  assert_marker out_of_fixes
  assert_context_contains "didn't shrink (1 → ${n})"
  assert_stdout_not_contains "couldn't run before"
done

case_begin "the same check with a longer list stops, with checks"
pc=$({ round test 1 "$TEST1" | with_checks "$(checks "nextest=fail")"; step fix-verify
       round test 3 "$TEST3" | with_checks "$(checks "nextest=fail")"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "didn't shrink (1 → 3)"

case_begin "a failing check missing from the previous checks keeps the count rule"
pc=$({ round build 1 "$COMPILE1" | with_checks "$(checks "cargo build=pass" "test targets compile=fail")"; step fix-verify
       round build 11 "$SNAP11" | with_checks "$C_SNAP_FAIL"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "didn't shrink (1 → 11)"

case_begin "without checks in one of the rounds the count rule decides"
pc=$({ round build 1 "$COMPILE1"; step fix-verify
       round build 11 "$SNAP11" | with_checks "$C_SNAP_FAIL"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "didn't shrink (1 → 11)"
pc=$({ round build 1 "$COMPILE1" | with_checks "$C_COMPILE_FAIL"; step fix-verify
       round build 11 "$SNAP11"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "didn't shrink (1 → 11)"

case_begin "after 3 fixes a check that couldn't run before failing now stops too"
pc=$({ round test 1 "$TEST1"; step fix-verify
       round device 1 "$DEV1"; step fix-verify
       round build 1 "$COMPILE1" | with_checks "$C_COMPILE_FAIL"; step fix-verify
       round build 11 "$SNAP11" | with_checks "$C_SNAP_FAIL"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_no_marker check_failed
assert_context_contains "fix-verify attempts are used up"

case_begin "after 2 lint fixes a lint check that couldn't run before failing now stops too"
pc=$({ round lint 1 "$LINT1" | with_checks "$(checks "clippy=fail" "doc lint=skipped")"; step lint-fix-impl
       round lint 1 "$LINT1" | with_checks "$(checks "clippy=fail" "doc lint=skipped")"; step lint-fix-impl
       round lint 3 '["doc lint: a","doc lint: b","doc lint: c"]' | with_checks "$(checks "clippy=pass" "doc lint=fail")"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_context_contains "lint fixes are used up"

# The design's three cases (docs/design/verify-stages.md), build first: the decision after
# each failed round matches its table.
case_begin "design case: everything passes, no fix runs"
# verify.wf runs verify-next only when verify failed; called anyway, it fixes nothing.
pc=$({ stage_entry build; stage_entry lint; stage_entry test; stage_entry device; round pass 0 '[]'; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker out_of_fixes
assert_no_marker lint_failed
assert_no_marker check_failed

case_begin "design case: only lint fails, the lint agent fixes it"
pc=$({ stage_entry build; stage_entry lint; round lint 1 "$LINT1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker lint_failed

case_begin "design case: a UI test fails, and its fix breaks lint"
pc=$({ stage_entry build; stage_entry lint; stage_entry test; stage_entry device; round device 1 "$DEV1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker check_failed
pc=$({ stage_entry build; stage_entry lint; stage_entry test; stage_entry device; round device 1 "$DEV1"
       step verify-next; step fix-verify; step fmt-fix-pre-reverify
       stage_entry build; stage_entry lint; round lint 1 "$LINT1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc"
assert_marker lint_failed
assert_context_contains "moved from the device stage to the lint stage"

case_begin "the limits can be set for a test"
pc=$({ round test 1 "$TEST1"; } | arr)
run_script verify-next.sh PRIOR_CONTEXTS="$pc" VERIFY_MAX_FIXES=0
assert_marker out_of_fixes
run_script verify-next.sh PRIOR_CONTEXTS="$pc" VERIFY_MAX_FIXES=junk
assert_marker check_failed

case_begin "a PRIOR_CONTEXTS_FILE that can't be read fails the step and names the file"
D=$(scratch_dir)
run_with_prior_file "$D/missing.json" "$(big_exec_guard)" run_script verify-next.sh
assert_exit 1
assert_stderr_contains "$D/missing.json"
assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"

finish

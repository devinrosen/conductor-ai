#!/usr/bin/env bash
# aggregate-reviews.sh: the wrapper around `conductor pipeline review-state` (#3707).
#
# The aggregation rules (verdict and counts, merges, answered, decided, carried and off-diff
# findings) are conductor-core's pipeline::review_state, tested in Rust, including every case
# this file had before #3707, byte for byte against the jq output they recorded
# (conductor-core/src/pipeline/review_state/testdata/aggregate_golden.jsonl). What stays here:
# the recorded review-pr runs end to end, the FLOW_OUTPUT envelope and exit status, the
# `[review] warnings_block` setting reaching the command, and failing closed when the command
# can't run. run.sh exports a real conductor as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

FIX="$TESTS_DIR/fixtures/aggregate"

agg() { run_script aggregate-reviews.sh "PRIOR_CONTEXTS=$1"; }

# rev STEP APPROVED FINDINGS_JSON — a reviewer's entry.
rev() {
  jq -cn --arg step "$1" --argjson ap "$2" --argjson f "$3" '
    {step: $step, iteration: 0, context: "", markers: (if $ap then [] else ["has_review_issues"] end),
     structured_output: ({approved: $ap, findings: $f, off_diff_findings: [], summary: "s"} | tojson)}'
}
arr() { jq -cs '.'; }

APPROVE_ALL=$( { rev review-architecture true '[]'; rev review-security true '[]'; } | arr)
WARN_ONLY=$( { rev review-architecture false '[{"file":"src/a.rs","line":10,"severity":"warning","message":"m"}]'; } | arr)

# --- recorded runs ---------------------------------------------------------
for f in "$FIX"/recorded-*.json; do
  case "$f" in *.expect.json) continue ;; esac
  name=$(basename "$f" .json)
  case_begin "$name matches its expected decision"
  agg "$(jq -c . "$f")"
  require_flow_output || continue
  exp="${f%.json}.expect.json"
  want=$(jq -S . "$exp")
  got=$(flow_output | jq -S '{markers, overall_approved, reviewed_by,
    blocking: [.blocking_findings[] | {reviewer, file, line, severity}
                                  + (if .also_raised_by then {also_raised_by} else {} end)],
    answered: (.answered_findings | length),
    off_diff: [.off_diff_findings[] | {file, line, severity, reviewer}]}')
  assert_eq "$want" "$got" "key fields of $name"
done

# --- the wrapper -----------------------------------------------------------
case_begin "an approval passes through in a FLOW_OUTPUT block, exit 0"
agg "$APPROVE_ALL"
assert_exit 0; assert_marker approved
assert_jq '.overall_approved == true and .reviewed_by == "Architecture, Security" and .context == .summary'
assert_eq "<<<FLOW_OUTPUT>>>" "$(printf '%s\n' "$STDOUT" | head -n 1)" "first line"
assert_eq "<<<END_FLOW_OUTPUT>>>" "$(printf '%s\n' "$STDOUT" | tail -n 1)" "last line"

case_begin "a blocking finding passes through, exit 0"
agg "$WARN_ONLY"
assert_exit 0
assert_marker has_review_issues; assert_marker has_blocking_findings; assert_marker has_warnings
assert_jq '.overall_approved == false and (.blocking_findings | length) == 1'

case_begin "empty PRIOR_CONTEXTS fails closed"
agg ""
assert_exit 1; assert_marker has_review_issues
assert_jq '.overall_approved == false'
assert_stderr_contains "PRIOR_CONTEXTS is empty or not a JSON array"

case_begin "non-array PRIOR_CONTEXTS fails closed"
agg '{"step":"x"}'
assert_exit 1; assert_jq '.overall_approved == false'

case_begin "no reviewer entries fails closed"
agg "$(jq -cn '[{step: "detect-file-types", iteration: 0, context: "", markers: [], structured_output: null}]')"
assert_exit 1
assert_jq '.overall_approved == false and (.summary | contains("no reviewer output"))'

case_begin "REVIEW_WARNINGS_BLOCK=false reaches the command"
run_script aggregate-reviews.sh "PRIOR_CONTEXTS=$WARN_ONLY" REVIEW_WARNINGS_BLOCK=false
assert_exit 0; assert_marker approved
assert_jq '(.nonblocking_warnings | length) == 1 and .blocking_findings == []'

case_begin "warnings_block = false is read from the worktree's .conductor/pipeline.toml"
wb_dir=$(scratch_dir)
mkdir -p "$wb_dir/.conductor"
printf '[review]\nwarnings_block = false   # warnings are follow-ups\n' > "$wb_dir/.conductor/pipeline.toml"
wb_prev=$PWD
cd "$wb_dir" || die "cd failed"
agg "$WARN_ONLY"
assert_exit 0; assert_marker approved
assert_jq '(.nonblocking_warnings | length) == 1'

case_begin "an invalid warnings_block warns and keeps warnings blocking"
printf '[review]\nwarnings_block = maybe\n' > "$wb_dir/.conductor/pipeline.toml"
agg "$WARN_ONLY"
assert_exit 0; assert_marker has_blocking_findings; assert_no_marker approved
assert_stderr_contains "warnings_block must be true or false"
assert_jq '.nonblocking_warnings == []'
cd "$wb_prev" || die "cd failed"

# --- a conductor that can't aggregate ---------------------------------------
STUB_DIR=$(scratch_dir)
cat > "$STUB_DIR/old-conductor" <<'EOF'
#!/usr/bin/env bash
echo "error: unrecognized subcommand 'review-state'" >&2
exit 2
EOF
cat > "$STUB_DIR/silent-conductor" <<'EOF'
#!/usr/bin/env bash
exit 0
EOF
chmod +x "$STUB_DIR/old-conductor" "$STUB_DIR/silent-conductor"

case_begin "a conductor without pipeline review-state fails closed with an upgrade message"
run_script aggregate-reviews.sh "PRIOR_CONTEXTS=$APPROVE_ALL" VERIFY_CONFIG_CONDUCTOR="$STUB_DIR/old-conductor"
assert_exit 1; assert_no_marker approved; assert_marker has_review_issues
assert_jq '.overall_approved == false and (.summary | contains("install-cli.sh"))'

case_begin "no conductor at all fails closed"
run_script aggregate-reviews.sh "PRIOR_CONTEXTS=$APPROVE_ALL" VERIFY_CONFIG_CONDUCTOR=/nonexistent/conductor
assert_exit 1; assert_jq '.overall_approved == false'

case_begin "a conductor that prints no aggregate fails closed"
run_script aggregate-reviews.sh "PRIOR_CONTEXTS=$APPROVE_ALL" VERIFY_CONFIG_CONDUCTOR="$STUB_DIR/silent-conductor"
assert_exit 1; assert_jq '.overall_approved == false and (.summary | contains("printed no aggregate"))'

finish

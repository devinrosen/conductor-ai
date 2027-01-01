#!/usr/bin/env bash
# aggregate-reviews.sh: the wrapper around `conductor pipeline review-state` (#3707).
#
# The aggregation rules (verdict and counts, merges, answered, decided, carried and off-diff
# findings) are conductor-core's pipeline::review_state, tested in Rust, including every case
# this file had before #3707, byte for byte against the jq output they recorded
# (conductor-core/src/pipeline/review_state/testdata/aggregate_golden.jsonl). What stays here:
# the recorded review-pr runs end to end, the FLOW_OUTPUT envelope and exit status, the
# `[review] warnings_block` setting reaching the command, and failing closed when the command
# can't run, and the wording of a carried previous finding end to end (#4289). run.sh exports
# a real conductor as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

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

# --- a carried previous finding's wording (#4289) ----------------------------
# ent STEP OUTPUT_JSON — an entry with OUTPUT as its structured_output.
ent() { jq -cn --arg step "$1" --argjson o "$2" '{step: $step, iteration: 0, context: "", markers: [], structured_output: ($o | tojson)}'; }
# prev_entry FIELDS_JSON — fetch-previous-round with one Architecture warning on src/a.rs:5,
# plus FIELDS.
prev_entry() {
  ent fetch-previous-round "$(jq -cn --argjson x "$1" '{previous_available: "true", previous_head: "abcdef0123456",
    previous_blocking: [{reviewer: "Architecture", file: "src/a.rs", line: 5, severity: "warning", message: "old"} + $x]}')"
}
# check_entry STATUS REASON — review-reply-check's verdict on that finding.
check_entry() {
  ent review-reply-check "$(jq -cn --arg st "$1" --arg r "$2" '{answered: [], summary: "s",
    previous: [{reviewer: "review-architecture", file: "src/a.rs", line: 5, status: $st, reason: $r}]}')"
}
# carry REVIEWERS_JSON PREV_FIELDS_JSON [STATUS REASON] — run the aggregate on a previous round.
carry() {
  local entries
  entries=$( { printf '%s\n' "$1" | jq -c '.[]'; prev_entry "$2"; [ $# -lt 3 ] || check_entry "$3" "$4"; } | arr)
  agg "$entries"
}
PARTLY_WHY="start and stop moved, but nothing shows no other holder is cut off"
CARRIED="Still open from the previous review (abcdef01): "

case_begin "an open finding with a reason on a changed file is carried as partly fixed in its last change"
carry "$APPROVE_ALL" '{"file_changed": true, "last_change": "1a2b3c4"}' open "$PARTLY_WHY"
assert_exit 0; assert_no_marker approved; assert_marker has_blocking_findings
assert_jq '.blocking_findings[0] | .carried_from == "abcdef01" and .message == "'"${CARRIED}partly fixed in 1a2b3c4: ${PARTLY_WHY}"'. old"'

case_begin "with no last_change, the sha is HEAD's short sha"
lc_repo=$(scratch_repo)
commit_file "$lc_repo" src/a.rs "fn a() {}" "init"
lc_short=$(git -C "$lc_repo" rev-parse --short HEAD)
lc_prev=$PWD
cd "$lc_repo" || die "cd failed"
carry "$APPROVE_ALL" '{"file_changed": true}' open "$PARTLY_WHY"
cd "$lc_prev" || die "cd failed"
assert_exit 0; assert_no_marker approved
assert_jq '.blocking_findings[0].message == "'"${CARRIED}partly fixed in ${lc_short}: ${PARTLY_WHY}"'. old"'

case_begin "an open finding with no reason keeps neither fixed nor answered"
carry "$APPROVE_ALL" '{"file_changed": true, "last_change": "1a2b3c4"}' open ""
assert_exit 0; assert_no_marker approved
assert_jq '.blocking_findings[0].message == "'"${CARRIED}"'neither fixed nor answered. old"'

case_begin "an open finding with a reason on an unchanged file keeps neither fixed nor answered"
carry "$APPROVE_ALL" '{"file_changed": false}' open "$PARTLY_WHY"
assert_exit 0; assert_no_marker approved
assert_jq '.blocking_findings[0].message == "'"${CARRIED}"'neither fixed nor answered. old"'

case_begin "an unverified finding whose reviewer didn't run keeps not confirmed fixed"
carry "$( { rev review-security true '[]'; } | arr)" '{"file_changed": true, "last_change": "1a2b3c4"}' unverified "diff cut off"
assert_exit 0; assert_no_marker approved
assert_jq '.blocking_findings[0].message == "'"${CARRIED}"'not confirmed fixed (diff cut off). old"'

# checked_for REVIEWER STEP SEVERITY — a previous finding that review-reply-check lists as
# answered by address-reviews' [Checked for …] bot reply.
checked_for() {
  local reply_body entries
  reply_body="[Checked for $2 — src/a.rs:5]: only Session holds it, and it disconnects in teardown: src/s.rs:12"
  entries=$( {
    printf '%s\n' "$APPROVE_ALL" | jq -c '.[]'
    ent fetch-previous-round "$(jq -cn --arg r "$1" --arg sv "$3" '{previous_available: "true", previous_head: "abcdef0123456",
      previous_blocking: [{reviewer: $r, file: "src/a.rs", line: 5, severity: $sv, message: "old",
                           file_changed: true, last_change: "1a2b3c4"}]}')"
    ent fetch-pr-replies "$(jq -cn --arg b "$reply_body" '{replies: [{author: "conductor[bot]", author_association: "NONE",
      author_type: "Bot", path: "", body: $b, kind: "comment"}]}')"
    ent review-reply-check "$(jq -cn --arg s "$2" --arg b "$reply_body" '{answered: [], summary: "s",
      previous: [{reviewer: $s, file: "src/a.rs", line: 5, status: "answered", answered_by: "conductor[bot]",
                  reply: $b, reason: "the fixer checked it"}]}')"
  } | arr)
  agg "$entries"
}

case_begin "a [Checked for …] bot reply answers a previous Architecture warning"
checked_for Architecture review-architecture warning
assert_exit 0; assert_marker approved
assert_jq '(.answered_findings | length) == 1 and .answered_findings[0].answered_by == "conductor[bot]" and .blocking_findings == []'

case_begin "the same reply on a Security finding leaves it blocking"
checked_for Security review-security warning
assert_exit 0; assert_no_marker approved
assert_jq '.answered_findings == [] and (.blocking_findings | length) == 1'

case_begin "the same reply on a critical finding leaves it blocking"
checked_for Architecture review-architecture critical
assert_exit 0; assert_no_marker approved
assert_jq '.answered_findings == [] and (.blocking_findings | length) == 1'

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

# #4413: a history too large for the environment arrives as PRIOR_CONTEXTS_FILE, which the
# command reads itself; the script doesn't export it.
case_begin "a history of 300,000 bytes in PRIOR_CONTEXTS_FILE aggregates as in PRIOR_CONTEXTS"
for f in "$FIX"/recorded-*.json; do
  case "$f" in *.expect.json) continue ;; esac
  break
done
big_compare "$(jq -c . "$f")" run_script aggregate-reviews.sh
require_flow_output
assert_jq 'has("overall_approved") and (.context | startswith("Review aggregation failed") | not)'

case_begin "a blocking finding in a 300,000-byte PRIOR_CONTEXTS_FILE still blocks"
big_compare "$WARN_ONLY" run_script aggregate-reviews.sh
assert_exit 0
assert_marker has_blocking_findings
assert_jq '.overall_approved == false and (.blocking_findings | length) == 1'

case_begin "a PRIOR_CONTEXTS_FILE that can't be read fails closed and names the file"
D=$(scratch_dir)
run_with_prior_file "$D/missing.json" "$(big_exec_guard)" run_script aggregate-reviews.sh
assert_exit 1
assert_marker has_blocking_findings
assert_jq '.overall_approved == false'
assert_stderr_contains "$D/missing.json"

finish

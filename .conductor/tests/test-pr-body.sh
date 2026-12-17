#!/usr/bin/env bash
# pr-body.sh: the PR description built from PRIOR_CONTEXTS (#3333).
#
# Since #3708 the text comes from `conductor pipeline pr-body` (conductor-core's
# pipeline::pr_body), tested in Rust, including every case this file had before, byte for byte
# against the jq output they recorded
# (conductor-core/src/pipeline/pr_body/testdata/pr_body_golden.jsonl). What stays here is the
# wrapper: the exit contract push-and-pr.sh relies on (1 with no stderr for empty or template
# contexts, non-zero with stderr for unreadable ones), PR_BODY_SECTION and PLAN_GATE_FEEDBACK
# passed through, one body end to end, and the old-conductor fallback. run.sh exports a real
# conductor as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

PLAN='{"summary":"Plan summary text.","risks":["A risk worth reading"],"tasks":[],"decisions":[{"question":"Rename the flag?","default":"Keep the name"}]}'
VERIFY_PASS='{"markers":[],"context":"PASS","passed":true,"checks":[{"name":"cargo nextest -p conductor-core","status":"pass","summary":"2433 tests run: 2433 passed, 0 skipped"},{"name":"cargo clippy","status":"pass","summary":"no warnings"}]}'
SMOKES='{"passed":true,"checks":[],"smokes":[{"workflow":"child","reason":"changed","status":"pass","run_id":"01RUNCHILD","detail":""}]}'

# entry STEP CONTEXT [STRUCTURED_OUTPUT_JSON] — one PRIOR_CONTEXTS element.
entry() {
  jq -nc --arg step "$1" --arg ctx "$2" --arg so "${3:-}" \
    '{step:$step, iteration:0, context:$ctx, markers:[]} + (if $so == "" then {} else {structured_output:$so} end)'
}

# contexts ENTRY... — a PRIOR_CONTEXTS array.
contexts() { printf '%s\n' "$@" | jq -sc .; }

body() { run_script pr-body.sh "PRIOR_CONTEXTS=$1" "${@:2}"; }

FULL=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder. Nothing was built or tested here.')" "$(entry verify PASS "$VERIFY_PASS")")

case_begin "a full body end to end"
body "$FULL"
assert_exit 0
assert_eq "## Summary

Plan summary text.

## Implementation

Changed the builder.

## Verification

The verify step passed before this PR was opened:

- cargo nextest -p conductor-core: 2433 tests run: 2433 passed, 0 skipped
- cargo clippy: no warnings

## Risks and open questions

- A risk worth reading" "$STDOUT" "stdout"
assert_eq "" "$STDERR" "stderr"

case_begin "PLAN_GATE_FEEDBACK set (even empty) adds Decisions; unset or the template does not"
body "$FULL" "PLAN_GATE_FEEDBACK="
assert_exit 0
assert_stdout_contains "## Decisions"
assert_stdout_contains "Answer at the gate: kept the defaults."
body "$FULL" "PLAN_GATE_FEEDBACK={{human_review.feedback}}"
assert_exit 0
assert_stdout_not_contains "## Decisions"

case_begin "PR_BODY_SECTION=decisions prints the section body only"
body "$FULL" PR_BODY_SECTION=decisions "PLAN_GATE_FEEDBACK=Fix them here."
assert_exit 0
assert_stdout_contains "1. Rename the flag?"
assert_stdout_contains "> Fix them here."
assert_stdout_not_contains "## "

case_begin "PR_BODY_SECTION=smokes prints only the section, empty without smokes"
body "$(contexts "$(entry plan x "$PLAN")" "$(entry verify PASS "$SMOKES")")" PR_BODY_SECTION=smokes
assert_exit 0
assert_eq '## Smokes

`conductor workflow validate --dry-run` from this branch'"'"'s worktree:

- `child` (changed): pass, run `01RUNCHILD`' "$STDOUT" "stdout"
body "$(contexts "$(entry verify PASS "$VERIFY_PASS")")" PR_BODY_SECTION=smokes
assert_exit 0
assert_eq "" "$STDOUT" "section-only output without smokes"

case_begin "only verify: empty output so push-and-pr falls back to --fill"
body "$(contexts "$(entry verify PASS "$VERIFY_PASS")")"
assert_exit 0
assert_eq "" "$STDOUT" "stdout"

case_begin "unsubstituted template exits non-zero without stderr"
body '{{prior_contexts}}'
assert_exit_nonzero
assert_eq "" "$STDERR" "stderr"
body $'  {{prior_contexts}}\n'
assert_exit_nonzero
assert_eq "" "$STDERR" "stderr"

case_begin "empty PRIOR_CONTEXTS exits non-zero without stderr"
body ''
assert_exit_nonzero
assert_eq "" "$STDERR" "stderr"

case_begin "malformed JSON exits non-zero with the reason"
body 'not json'
assert_exit_nonzero
[ -n "$STDERR" ] || fail "expected a parse error on stderr"
assert_eq "" "$STDOUT" "stdout"

# --- The tested commit (#4022) ----------------------------------------------------------
SHA_REPO=$(scratch_repo)
SHA_HEAD=$(git -C "$SHA_REPO" rev-parse HEAD)
TESTED=0123456789abcdef0123456789abcdef01234567
VERIFY_SHA=$(jq -c --arg sha "$TESTED" '. + {tested_sha: $sha}' <<< "$VERIFY_PASS")
SHA_CTX=$(contexts "$(entry plan x "$PLAN")" "$(entry verify PASS "$VERIFY_SHA")")

case_begin "PR_BODY_HEAD defaults to the checkout's HEAD, flagged when verify tested another commit"
STDOUT=$(cd "$SHA_REPO" && env PR_BODY_HEAD= "PRIOR_CONTEXTS=$SHA_CTX" bash "$SCRIPTS/pr-body.sh" 2>/dev/null)
EXIT=$?
assert_exit 0
assert_stdout_contains "The verify step passed at \`$TESTED\`:"
assert_stdout_contains "Commits followed it: \`$SHA_HEAD\`"
assert_stdout_contains "<!-- conductor:verified-sha $TESTED -->"

case_begin "a PR_BODY_HEAD equal to the tested commit adds no flag"
body "$SHA_CTX" "PR_BODY_HEAD=$TESTED"
assert_exit 0
assert_stdout_contains "<!-- conductor:verified-sha $TESTED -->"
assert_stdout_not_contains "Commits followed it"

case_begin "PR_BODY_SECTION=verification prints only that section"
body "$SHA_CTX" "PR_BODY_HEAD=$TESTED" PR_BODY_SECTION=verification
assert_exit 0
case "$STDOUT" in "## Verification"*) ;; *) fail "expected the section alone: $STDOUT" ;; esac
assert_stdout_not_contains "## Summary"
assert_stdout_contains '<!-- conductor:verified-passed ["cargo nextest -p conductor-core","cargo clippy"] -->'

# A conductor that predates the subcommand, as clap reports it.
OLD_DIR=$(scratch_dir)
cat > "$OLD_DIR/conductor" <<'STUB'
#!/usr/bin/env bash
echo "error: unrecognized subcommand '$2'" >&2
exit 2
STUB
chmod +x "$OLD_DIR/conductor"

case_begin "an old conductor: exit 1 with one line on stderr, so push-and-pr falls back to --fill"
body "$FULL" "VERIFY_CONFIG_CONDUCTOR=$OLD_DIR/conductor"
assert_exit 1
assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "has no \`pipeline pr-body\` (conductor older than 0.29.0)"
assert_eq "1" "$(printf '%s\n' "$STDERR" | wc -l | tr -d ' ')" "stderr lines"

finish

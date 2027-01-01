#!/usr/bin/env bash
# check-measurements.sh (#4522): the measurements the plan lists, compared with the ones the agents
# took before the push, and ticket-to-pr's one more try for a missing one. The PR body's
# `## Measurements` section is in test-push-and-pr.sh and test-pr-body.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

WF="$REPO_ROOT/.conductor/workflows/ticket-to-pr.wf"
BRIEF="$REPO_ROOT/.conductor/agents/take-measurements.md"

TIME_CRIT="The PR gives the time of the import before and after"
SIZE_CRIT="The PR gives the size of the binary"

# entry STEP [STRUCTURED_OUTPUT_JSON] — one PRIOR_CONTEXTS element.
entry() {
  jq -nc --arg step "$1" --arg so "${2:-}" \
    '{step: $step, iteration: 0, context: "x", markers: []} + (if $so == "" then {} else {structured_output: $so} end)'
}
contexts() { printf '%s\n' "$@" | jq -sc .; }

# plan MEASUREMENTS(JSON) — a plan's structured output with that list.
plan() { jq -nc --argjson m "$1" '{summary: "s", tasks: [], measurements: $m}'; }
# took MEASUREMENTS(JSON) — a change report with that list.
took() { jq -nc --argjson m "$1" '{context: "c", measurements: $m}'; }

PLANNED=$(jq -nc --arg a "$TIME_CRIT" --arg b "$SIZE_CRIT" \
  '[{criterion: $a, command: "time ./import", commits: ["origin/main", "HEAD"]}, {criterion: $b, command: "du -h bin/app"}]')
TIME_ENTRY=$(jq -nc --arg a "$TIME_CRIT" \
  '{criterion: $a, command: "time ./import", commit: "before abc1234, after def5678", result: "before 4.1 s, after 0.9 s", load_avg: "before 1.2, after 1.4"}')
SIZE_ENTRY=$(jq -nc --arg b "$SIZE_CRIT" '{criterion: $b, command: "du -h bin/app", commit: "def5678", result: "12M"}')

check() { run_script check-measurements.sh "PRIOR_CONTEXTS=$1"; }

case_begin "a missing entry gives the agent one more try that names it"
check "$(contexts "$(entry plan "$(plan "$PLANNED")")" "$(entry implement "$(took "[$TIME_ENTRY]")")" "$(entry verify '{"passed":true}')")"
assert_exit 0
assert_marker measurements_missing
assert_jq '.missing_measurements == "1. The PR gives the size of the binary"'
assert_jq '.missing_measurements | contains("time of the import") | not'
assert_context_contains "Missing 1 of 2 planned measurements: $SIZE_CRIT"

case_begin "every planned measurement taken gives no marker, matched without case, spacing or a full stop"
upper=$(jq -c '.criterion |= (ascii_upcase + ".") ' <<< "$SIZE_ENTRY")
check "$(contexts "$(entry plan "$(plan "$PLANNED")")" "$(entry implement "$(took "[$TIME_ENTRY, $upper]")")")"
assert_exit 0
assert_no_markers
assert_jq '.missing_measurements == ""'
assert_context_contains "All 2 planned measurements are in the change report."

case_begin "the last list counts: take-measurements' whole list fills the gap implement left"
check "$(contexts "$(entry plan "$(plan "$PLANNED")")" "$(entry implement "$(took "[$TIME_ENTRY]")")" \
  "$(entry take-measurements "$(took "[$TIME_ENTRY, $SIZE_ENTRY]")")" "$(entry hook-context '{"markers":[]}')")"
assert_exit 0
assert_no_markers

case_begin "an entry without a result is not a measurement"
blank=$(jq -c '.result = "  "' <<< "$SIZE_ENTRY")
check "$(contexts "$(entry plan "$(plan "$PLANNED")")" "$(entry implement "$(took "[$TIME_ENTRY, $blank]")")")"
assert_marker measurements_missing
assert_jq '.missing_measurements == "1. The PR gives the size of the binary"'

case_begin "a ticket without such a criterion gives an empty list"
check "$(contexts "$(entry plan "$(plan '[]')")" "$(entry implement "$(took '[]')")")"
assert_exit 0
assert_no_markers
assert_jq '.missing_measurements == ""'
assert_context_contains "No measurement planned."

case_begin "a plan without the field (an older plan output) counts as an empty list"
check "$(contexts "$(entry plan '{"summary":"s","tasks":[]}')" "$(entry implement '{"context":"c"}')")"
assert_exit 0
assert_no_markers
assert_jq '.missing_measurements == ""'

case_begin "the history from PRIOR_CONTEXTS_FILE is read too (#4413)"
f=$(mktemp "$TEST_TMP/history.XXXXXX")
contexts "$(entry plan "$(plan "$PLANNED")")" "$(entry implement "$(took "[$TIME_ENTRY]")")" > "$f"
run_script check-measurements.sh "PRIOR_CONTEXTS_FILE=$f"
assert_exit 0
assert_marker measurements_missing

case_begin "an unreadable history warns, emits no marker and never fails the run"
check 'not json'
assert_exit 0
assert_no_markers
assert_jq '.missing_measurements == ""'
assert_stderr_contains "WARNING: check-measurements"
run_script check-measurements.sh "PRIOR_CONTEXTS_FILE=$TEST_TMP/no-such-file"
assert_exit 0
assert_no_markers
assert_stderr_contains "WARNING: check-measurements"

case_begin "a comparison that fails warns and never reports the measurements as all present"
FAKE_BIN="$TEST_TMP/fake-jq-bin"
mkdir -p "$FAKE_BIN"
REAL_JQ=$(command -v jq)
printf '#!/usr/bin/env bash\ncase "$*" in *"have[]"*) exit 1 ;; esac\nexec "%s" "$@"\n' "$REAL_JQ" > "$FAKE_BIN/jq"
chmod +x "$FAKE_BIN/jq"
run_script check-measurements.sh "PATH=$FAKE_BIN:$PATH" \
  "PRIOR_CONTEXTS=$(contexts "$(entry plan "$(plan "$PLANNED")")" "$(entry implement "$(took "[$TIME_ENTRY]")")")"
assert_exit 0
assert_no_markers
assert_stderr_contains "could not be compared"
assert_context_contains "could not be compared"
assert_jq '.context | contains("All ") | not'

case_begin "a dry run compares nothing"
run_script check-measurements.sh "PRIOR_CONTEXTS=$(contexts "$(entry plan "$(plan "$PLANNED")")")" DRY_RUN=true
assert_exit 0
assert_no_markers
assert_context_contains "dry run"

# --- The wiring in ticket-to-pr -------------------------------------------------------------
line_of() { grep -nF -- "$1" "$WF" | head -n 1 | cut -d: -f1; }

case_begin "ticket-to-pr calls take-measurements once, only on measurements_missing, after verify and before push-and-pr"
verify=$(line_of 'call workflow verify {')
check_step=$(line_of 'script check-measurements {')
cond=$(line_of 'if check-measurements.measurements_missing {')
call=$(line_of 'call take-measurements {')
push=$(line_of 'script push-and-pr {')
for v in verify check_step cond call push; do
  [ -n "${!v}" ] || fail "ticket-to-pr.wf has no $v step"
done
if [ -n "$verify" ] && [ -n "$check_step" ] && [ -n "$cond" ] && [ -n "$call" ] && [ -n "$push" ]; then
  [ "$verify" -lt "$check_step" ] && [ "$check_step" -lt "$cond" ] && [ "$cond" -lt "$call" ] && [ "$call" -lt "$push" ] \
    || fail "order: verify $verify, check-measurements $check_step, if $cond, take-measurements $call, push-and-pr $push"
fi
assert_eq 1 "$(grep -cF 'call take-measurements' "$WF")" "take-measurements calls"
block=$(awk '/^ *script check-measurements \{/ { p = 1 } p { print } p && /^ *\}/ { exit }' "$WF")
grep -F 'run = ".conductor/scripts/check-measurements"' <<< "$block" >/dev/null || fail "check-measurements runs another script: $block"
grep -F 'PRIOR_CONTEXTS = "{{prior_contexts}}"' <<< "$block" >/dev/null || fail "check-measurements gets no PRIOR_CONTEXTS"
callb=$(awk '/^ *call take-measurements \{/ { p = 1 } p { print } p && /^ *\}/ { exit }' "$WF")
grep -F 'output = "change-report"' <<< "$callb" >/dev/null || fail "take-measurements has no change-report output"
grep -F '"developer-context"' <<< "$callb" >/dev/null || fail "take-measurements gets no developer context"
grep -E 'retries|loop|while' <<< "$callb" >/dev/null && fail "take-measurements is retried: $callb"

case_begin "take-measurements gets the missing names and returns the whole list"
[ -f "$BRIEF" ] || fail "no take-measurements.md"
for phrase in '{{missing_measurements}}' '**whole** list' '1-minute load average' 'git worktree add --detach' \
  'git status --short' '$TMPDIR' '"measurements": [{"criterion":'; do
  grep -F -- "$phrase" "$BRIEF" >/dev/null || fail "take-measurements.md does not say '$phrase'"
done

finish

#!/usr/bin/env bash
# check-proof.sh (#4365): the tests a PR lists as the proof of its criteria, compared with the
# issue and with what ran on the head. gh is a stub. Most cases give the states of the tests
# themselves; the last ones get them from acceptance-checks.sh and the real conductor
# (VERIFY_CONFIG_CONDUCTOR, set by run.sh), over a scratch repo in command mode. The states of
# Rust tests are in test-acceptance-checks.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$SCRIPTS/lib-criteria-proof.sh" || exit 1

HEAD=0123456789abcdef0123456789abcdef01234567
STUB=$(scratch_dir)
export STUB
mkdir -p "$STUB/bin"
# The PR's body and isCrossRepository are in body and fork, an issue's body in issue-<n>.
cat > "$STUB/bin/gh" <<'S'
#!/usr/bin/env bash
echo "$*" >> "$STUB/gh"
case "$1 $2" in
  "pr view")
    [ ! -e "$STUB/fail-pr" ] || { echo "gh stub: no such PR" >&2; exit 1; }
    jq -n --rawfile b "$STUB/body" --argjson f "$(cat "$STUB/fork")" '{body: $b, headRefOid: "", isCrossRepository: $f}' ;;
  "issue view")
    [ -f "$STUB/issue-$3" ] || { echo "gh stub: no such issue" >&2; exit 1; }
    cat "$STUB/issue-$3" ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
S
chmod +x "$STUB/bin/gh"

# new_case PROOF(JSON) — a PR that lists PROOF, and issue 1 with two criteria.
new_case() {
  rm -f "$STUB"/issue-* "$STUB/fail-pr" "$STUB/gh"
  : > "$STUB/gh"
  echo false > "$STUB/fork"
  printf '## Summary\n\ntext\n\n%s\n\nCloses #1\n' "$(proof_section "$1")" > "$STUB/body"
  cat > "$STUB/issue-1" <<'I'
## Problem

- [ ] not a criterion

## Acceptance

- [ ] The queue holds a blocked ticket
- [x] `queue status` names the blocker,
  with its number.

## Notes

- [ ] not one either
I
}

check() { # [ENV=VAL...]
  run_script check-proof.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PR_NUMBER=7 LINKED_ISSUES=1 \
    HEAD_SHA="$HEAD" DRY_RUN=false PROOF_TESTS="" DEVICE_PROOF_TESTS="" "$@"
}
report() { flow_output | jq -r .proof_report; }
assert_report() { case "$(report)" in *"$1"*) ;; *) fail "the report lacks [$1]: $(report)" ;; esac; }
assert_report_lacks() { case "$(report)" in *"$1"*) fail "the report has [$1]: $(report)" ;; esac; }
assert_nothing() {
  assert_exit 0
  assert_no_markers
  assert_jq '.proof_report == "" and .suite_report == ""'
}

A='{"file":"core/src/a.rs","name":"a::tests::holds"}'
B='{"file":"ios/CardTests.swift","name":"testCard"}'
BOTH="[{\"criterion\":\"The queue holds a blocked ticket\",\"tests\":[$A]},{\"criterion\":\"queue status names the blocker, with its number\",\"tests\":[$B]}]"
# states TEST STATE WHY [TEST STATE WHY…] — one part's answer.
states() {
  local out='[]'
  while [ $# -gt 0 ]; do
    out=$(jq -c --argjson t "$1" --arg s "$2" --arg w "$3" '. + [$t + {state: $s, why: $w}]' <<< "$out")
    shift 3
  done
  printf '%s' "$out"
}

# --- the criteria -------------------------------------------------------------------------------

case_begin "a complete list: every criterion is in it, whatever its spacing, case and backticks"
new_case "$BOTH"
check PROOF_TESTS="$(states "$A" passed "ran" "$B" passed "ran")"
assert_exit 0
assert_no_markers
assert_jq '.suite_report == ""'
assert_report "Every criterion in the checklist of #1 is in the list."
assert_report_lacks "What does not fit"
assert_report '1. The queue holds a blocked ticket
   - `a::tests::holds` in `core/src/a.rs`: **passed** (ran)'
assert_context_contains "2 criteria listed with 2 tests, 2 of them passed; 0 of the issue's criteria not in the list"

case_begin "a criterion that isn't listed is named, and so is one the issue doesn't have"
new_case "[{\"criterion\":\"The queue holds a blocked ticket\",\"tests\":[$A]},{\"criterion\":\"It is fast\",\"tests\":[],\"no_test\":\"a judgement\"}]"
check PROOF_TESTS="$(states "$A" passed "ran")"
assert_no_markers
assert_report '- Not in the list, or worded differently there (issue #1): `queue status` names the blocker, with its number.'
assert_report "- In the list, but not a criterion of the issue: It is fast"
assert_report_lacks "not a criterion"$'\n'
assert_report "   - no test: a judgement"

case_begin "a reworded criterion counts as not listed"
new_case "[{\"criterion\":\"Blocked tickets are held\",\"tests\":[$A]},{\"criterion\":\"queue status names the blocker, with its number.\",\"tests\":[$B]}]"
check
assert_report "worded differently there (issue #1): The queue holds a blocked ticket"
assert_report "not a criterion of the issue: Blocked tickets are held"

case_begin "an entry with neither a test nor a reason is named"
new_case '[{"criterion":"The queue holds a blocked ticket","tests":[]}]'
check
assert_report "- Listed with no test and no reason: The queue holds a blocked ticket"
assert_report "   - no test, and no reason given"

case_begin "checklists of two issues are both compared; sub-headings, plain bullets and fences don't confuse it"
new_case "$BOTH"
cat > "$STUB/issue-2" <<'I'
### Acceptance criteria

- context, not an item
#### Queue
* [ ] A third thing holds
```
- [ ] in a fence
```
### Later
- [ ] out of scope
I
check LINKED_ISSUES="1 2"
assert_report "worded differently there (issue #2): A third thing holds"
for absent in "in a fence" "out of scope" "context, not"; do assert_report_lacks "$absent"; done

case_begin "an issue without a checklist gets a note, and nothing is called foreign"
new_case "$BOTH"
echo "Make it hold." > "$STUB/issue-1"
check
assert_no_markers
assert_report "- Issue #1 has no checklist under an \"Acceptance\" heading"
assert_report_lacks "not a criterion of the issue"

case_begin "an issue gh can't read warns and is named; no linked issue is said too"
new_case "$BOTH"
rm "$STUB/issue-1"
check
assert_exit 0
assert_stderr_contains "could not read issue #1"
assert_report "- Issue #1 could not be read."
check LINKED_ISSUES=""
assert_report "No issue is linked"

# --- the tests' states ---------------------------------------------------------------------------

case_begin "a listed test that doesn't exist, and one that didn't run, are named and stop nothing"
new_case "$BOTH"
check PROOF_TESTS="$(states "$A" missing "the file has no test of that name" "$B" not_run "no suite ran it")"
assert_exit 0
assert_no_markers
assert_report '- A listed test does not exist: `a::tests::holds` in `core/src/a.rs`'
assert_report '- A listed test did not run: `testCard` in `ios/CardTests.swift`'
assert_report "**missing** (the file has no test of that name)"
assert_report "**not run** (no suite ran it)"

case_begin "the two parts are merged: what the device part knows wins over not run"
new_case "$BOTH"
check PROOF_TESTS="$(states "$A" passed "CI" "$B" not_run "no")" \
  DEVICE_PROOF_TESTS="$(states "$A" not_run "no" "$B" unclear "the device suite passed")"
assert_no_markers
assert_report "**passed** (CI)"
assert_report "**unclear** (the device suite passed)"
assert_report_lacks "did not run"

case_begin "a listed test that failed stops like a failed check, and the report names it"
new_case "$BOTH"
check PROOF_TESTS="$(states "$A" passed "CI" "$B" not_run "no")" \
  DEVICE_PROOF_TESTS="$(states "$B" failed "the device suite failed on it")"
assert_exit 0
assert_marker suites_failed
assert_jq '.suite_report | fromjson | .verified == false and .suite_failure == true and .source == "acceptance-checks" and .criteria == []'
assert_jq '.suite_report | fromjson | .checks == [{command: "proof test: testCard", result: "fail", tests: "testCard",
  excerpt: "ios/CardTests.swift: the device suite failed on it\nListed as the proof of: queue status names the blocker, with its number"}]'
assert_jq '.suite_report | fromjson | .summary | contains("failed on 0123456") and contains("testCard in ios/CardTests.swift")'
assert_stderr_contains "testCard in ios/CardTests.swift failed"

case_begin "no state for a test, or unreadable states: unknown, never passed"
for v in "" "not json" '{{proof_tests}}' '[]'; do
  new_case "$BOTH"
  check PROOF_TESTS="$v" DEVICE_PROOF_TESTS="$v"
  assert_exit 0
  assert_no_markers
  assert_report "**unknown** (no check before this step says whether it ran)"
  assert_report_lacks "**passed**"
done

# --- no list ---------------------------------------------------------------------------------------

case_begin "a PR without a list, or with one that can't be read, gets empty outputs"
new_case '[]'
check
assert_nothing
assert_context_contains "lists no tests"
new_case "$BOTH"
printf '## Proof of the criteria\n\n<!-- conductor:criteria-proof [broken -->\n' > "$STUB/body"
check
assert_nothing
new_case "$BOTH"
cat "$STUB/body" "$STUB/body" > "$STUB/two" && mv "$STUB/two" "$STUB/body"
check
assert_nothing

case_begin "a PR from a fork: its list is ignored"
for fork in true null; do
  new_case "$BOTH"
  echo "$fork" > "$STUB/fork"
  check PROOF_TESTS="$(states "$A" passed "CI")"
  assert_nothing
done

case_begin "a dry run and a run without a PR number call no gh"
new_case "$BOTH"
check DRY_RUN=true
assert_nothing
check PR_NUMBER=""
assert_nothing
assert_eq "" "$(cat "$STUB/gh")" "gh calls"

case_begin "every output names probe-copy.sh as probe_copy_script, an early one too (#4563)"
new_case "$BOTH"
for args in "DRY_RUN=true" "PR_NUMBER=" "DRY_RUN=false"; do
  check "$args"
  assert_exit 0
  helper=$(flow_output | jq -r .probe_copy_script)
  case "$helper" in /*/probe-copy.sh) ;; *) fail "probe_copy_script with $args: [$helper]" ;; esac
  [ -f "$helper" ] || fail "probe_copy_script with $args names no file: $helper"
done

case_begin "a PR gh can't read warns, and gives empty outputs"
new_case "$BOTH"
touch "$STUB/fail-pr"
check
assert_nothing
assert_stderr_contains "could not read PR #7"

case_begin "text in the list can't open an HTML comment or break the report's lines"
new_case '[{"criterion":"a <!-- b\nc","tests":[{"file":"x.rs","name":"n`m"}]}]'
check
assert_report "1. a &lt;!-- b c"
assert_report "\`n'm\` in \`x.rs\`"

# --- with acceptance-checks.sh and conductor ---------------------------------------------------------

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh"
SHELL_PROOF='[{"criterion":"The queue holds a blocked ticket","tests":[{"file":".conductor/tests/test-a.sh","name":"a \"held\" ticket"},{"file":".conductor/tests/test-a.sh","name":"never written"}]},{"criterion":"`queue status` names the blocker, with its number.","tests":[{"file":".conductor/tests/test-b.sh","name":"b names it"}]}]'

# chain [ENV=VAL...] — part checks of acceptance-checks.sh in a repo whose change adds test-a.sh,
# then check-proof.sh with its answer.
chain() {
  local repo sha proof
  repo=$(scratch_repo)
  # The change also runs `conductor workflow validate`, and CI has no conductor.
  commit_file "$repo" .conductor/verify.toml 'conductor = "true"
[commands]
lint = ["true"]
test = ["true"]' config
  commit_file "$repo" .conductor/tests/run.sh 'echo "passed: 1, failed: 0"' run
  commit_file "$repo" .conductor/tests/test-b.sh 'case_begin "b names it"' b
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" .conductor/tests/test-a.sh 'case_begin "a \"held\" ticket"' a
  sha=$(git -C "$repo" rev-parse HEAD)
  cd "$repo" || die "cd failed"
  run_script acceptance-checks.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PART=checks HEAD_SHA="$sha" \
    PR_NUMBER=7 BASE_BRANCH=main DRY_RUN=false ACCEPTANCE_CI_WAIT=0 "$@"
  assert_exit 0
  proof=$(flow_output | jq -r .proof_tests)
  check PROOF_TESTS="$proof"
}

case_begin "conductor's answer: a test that ran, one that doesn't exist and one whose file was left out"
new_case "$SHELL_PROOF"
chain
assert_exit 0
assert_no_markers
assert_report "\`a \"held\" ticket\` in \`.conductor/tests/test-a.sh\`: **passed**"
assert_report '- A listed test does not exist: `never written` in `.conductor/tests/test-a.sh`'
assert_report '- A listed test did not run: `b names it` in `.conductor/tests/test-b.sh`'

case_begin "an older conductor: every state is unknown, and the criteria are still compared"
new_case "$(jq -c '.[:1]' <<< "$SHELL_PROOF")"
printf '#!/usr/bin/env bash\n[ "$2" != acceptance-checks ] || { echo "error: unrecognized subcommand" >&2; exit 2; }\nexec %s "$@"\n' \
  "$VERIFY_CONFIG_CONDUCTOR" > "$STUB/bin/old-conductor"
chmod +x "$STUB/bin/old-conductor"
chain VERIFY_CONFIG_CONDUCTOR=old-conductor
assert_exit 0
assert_no_markers
assert_report "**unknown** (this conductor is older than 0.44.0)"
assert_report_lacks "**passed**"
assert_report "- Not in the list, or worded differently there (issue #1)"

finish

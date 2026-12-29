#!/usr/bin/env bash
# wait-criterion-checks.sh against a stub gh (#4521): a criterion verify-acceptance gave
# needs_check is settled from the GitHub check it names, on the verified head only, and
# merge-gate.sh reads the rewritten report.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The stub gh, driven by files in $GH_STUB_DIR:
#   checks/<name, URL-encoded>/<n>.json
#               what the n-th `gh api repos/o/r/commits/<sha>/check-runs?check_name=<name>...`
#               prints; after the last file, the last one again. No folder: no check run.
#   heads       one head per line: what the n-th `gh pr view <n> --json headRefOid` prints; after
#               the last line, the last one again
#   calls       written: one line per call
# Any other call fails loudly, so a test can't reach the network.
write_stub() { # DIR
  mkdir -p "$1/bin" "$1/checks"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
# next FILE_PREFIX COUNTER — the counter's next number, held at the highest file there is.
case "$1 $2" in
  "api repos/o/r/commits/"*)
    path="${2#repos/o/r/commits/}"
    sha="${path%%/*}"
    name="${2#*check_name=}"; name="${name%%&*}"
    echo "$sha $name" >> "$d/check-reads"
    dir="$d/checks/$name"
    if [ ! -d "$dir" ]; then echo '{"total_count":0,"check_runs":[]}'; exit 0; fi
    n=$(( $(cat "$dir/n" 2>/dev/null || echo 0) + 1 ))
    [ -f "$dir/$n.json" ] || n=$((n - 1))
    echo "$n" > "$dir/n"
    cat "$dir/$n.json"; exit 0 ;;
  "pr view")
    n=$(( $(cat "$d/heads.n" 2>/dev/null || echo 0) + 1 ))
    total=$(wc -l < "$d/heads" | tr -d ' ')
    [ "$n" -le "$total" ] || n="$total"
    echo "$n" > "$d/heads.n"
    sed -n "${n}p" "$d/heads"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

SHA=0123456789abcdef0123456789abcdef01234567
NEW=fedcba9876543210fedcba9876543210fedcba98
URL=https://github.com/o/r/actions/runs/1/job/42

new_case() {
  stub=$(scratch_dir)
  write_stub "$stub"
  : > "$stub/calls"
  echo "$SHA" > "$stub/heads"
}

# check_seq NAME STATE... — the check run NAME reads as each STATE in turn: pending, success,
# failure, skipped or missing.
check_seq() {
  local name="$1" n=0 enc dir st
  shift
  enc=$(jq -rn --arg s "$name" '$s | @uri')
  dir="$stub/checks/$enc"
  mkdir -p "$dir"
  for st in "$@"; do
    n=$((n + 1))
    case "$st" in
      pending) printf '{"check_runs":[{"id":42,"name":"%s","status":"in_progress","conclusion":null,"html_url":"%s"}]}\n' "$name" "$URL" ;;
      missing) printf '{"check_runs":[]}\n' ;;
      *) printf '{"check_runs":[{"id":42,"name":"%s","status":"completed","conclusion":"%s","html_url":"%s"}]}\n' "$name" "$st" "$URL" ;;
    esac > "$dir/$n.json"
  done
}

# heads SHA... — the PR's head at each read, in turn.
heads() { printf '%s\n' "$@" > "$stub/heads"; }

# criterion STATUS TEXT [CHECK] / report CRITERION... — a verify-acceptance report.
criterion() {
  jq -cn --arg s "$1" --arg c "$2" --arg k "${3:-}" \
    '{criterion: $c, status: $s, evidence: "Open the checks of the PR and see \($c).", proven_by: "none"}
     + (if $k == "" then {} else {check: $k} end)'
}
report() {
  printf '%s\n' "$@" | jq -sc '{verified: true, issues: [4521], criteria: ., checks: [{command: "cargo test", result: "pass", excerpt: "ok"}],
    defects: [], run_ids: [], summary: "Checked it.", context: "VERIFIED"}'
}

run_wait() { # REPORT [ENV=VAL...]
  local r="$1"
  shift
  run_script wait-criterion-checks.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_REPO=o/r GH_RETRY_DELAYS=0 \
    PRIOR_OUTPUT="$r" HEAD_SHA="$SHA" PR_NUMBER=7 BASE_BRANCH="" DRY_RUN=false \
    CRITERION_CHECK_POLL=0 CRITERION_CHECK_GRACE=0 CRITERION_CHECK_WAIT=1m "$@"
}

# crit N — criterion N of the output.
crit() { flow_output | jq -c ".criteria[$1]"; }

# gate_contexts REPORT WAIT_OUTPUT — prior_contexts with verify-acceptance's report, the wait's
# output and the steps after it up to the gate, as prepare-merge runs them.
gate_contexts() {
  jq -cn --arg r "$1" --arg w "$2" '
    [ {step: "check-pr-ready", iteration: 0, context: "ready", markers: ["pr_ready"], structured_output: null},
      {step: "verify-acceptance", iteration: 0, context: "VERIFIED", markers: ["verified"], structured_output: $r},
      {step: "wait-for-criterion-checks", iteration: 0, context: "waited", markers: ["verified"], structured_output: $w},
      {step: "post-verification", iteration: 0, context: "posted", markers: ["verified"], structured_output: null},
      {step: "refresh-summary", iteration: 0, context: "c", markers: [], structured_output: "{\"summary\":\"s\"}"} ]'
}
run_gate() { # CONTEXTS
  run_script merge-gate.sh CONFIRM=false PR_NUMBER=7 PRIOR_CONTEXTS="$1"
}

CI_PASSES="The Pipeline Scripts job passes"
ON_PHONE="The screen looks right on a phone"

case_begin "Fixture: a check that passes while waiting makes the criterion pass, and the merge has no gate for it"
new_case
check_seq "Pipeline Scripts" pending pending success
R=$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")" "$(criterion pass "It builds")")
run_wait "$R"
assert_exit 0
assert_marker verified
assert_jq '.verified == true'
assert_jq ".criteria[0].status == \"pass\" and .criteria[0].proven_by == \"own_check\" and .criteria[0].check == \"Pipeline Scripts\""
assert_jq ".criteria[0].evidence | contains(\"$URL\") and contains(\"passed on \`0123456\`\")"
assert_jq '.criteria[1].status == "pass" and .criteria[1].criterion == "It builds"'
assert_jq ".checks | length == 2 and .[1].result == \"pass\" and .[1].link == \"$URL\""
assert_jq '.summary | contains("1 passed, 0 failed, 0 need a person")'
assert_jq '.issues == [4521] and .run_ids == [] and .defects == []'
assert_eq "3" "$(grep -c "^$SHA Pipeline%20Scripts$" "$stub/check-reads")" "reads of the check on the verified head"
WAITED="$(flow_output)"
run_gate "$(gate_contexts "$R" "$WAITED")"
assert_exit 0
assert_no_markers
assert_jq '.merge_gate_prompt == "" and .asked_person == "false" and .shown_criteria == "[]"'

case_begin "a report whose evidence quotes a {{placeholder}} is read, not taken as unfilled"
new_case
run_wait "$(report "$(criterion pass "the brief uses {{missing_measurements}}")")"
assert_exit 0
assert_marker verified
assert_jq '.criteria[0].criterion == "the brief uses {{missing_measurements}}"'
run_wait "{{prior_output}}"
assert_exit 1

case_begin "Fixture: a check that fails while waiting makes it fail"
new_case
check_seq "Pipeline Scripts" pending failure
run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")"
assert_exit 0
assert_marker verification_failed
assert_no_marker verified
assert_jq '.verified == false'
assert_jq ".criteria[0].status == \"fail\" and (.criteria[0].evidence | contains(\"$URL\")) and (.criteria[0].evidence | contains(\"failed on\"))"
assert_jq ".checks[-1].result == \"fail\" and .checks[-1].link == \"$URL\""
assert_context_contains "Verification failed: \`Pipeline Scripts\` failed on \`0123456\`."

case_begin "Fixture: a check still running at the limit, and a name that isn't on the head, both give needs_person with the reason"
new_case
check_seq "Pipeline Scripts" pending
run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")" "$(criterion needs_check "Docs build" "Docs")")" \
  CRITERION_CHECK_WAIT=1s CRITERION_CHECK_POLL=1
assert_exit 0
assert_marker verified
assert_jq '.verified == true'
assert_jq '.criteria[0].status == "needs_person" and .criteria[0].proven_by == "none"'
assert_jq ".criteria[0].evidence | startswith(\"Open $URL and confirm that \`Pipeline Scripts\` passed on \`0123456\`\")"
assert_jq '.criteria[0].evidence | contains("the wait ran out after 1s with the check still running")'
assert_jq '.criteria[1].status == "needs_person"'
assert_jq '.criteria[1].evidence | contains("no check named `Docs` is on `0123456`")'
assert_jq '.criteria[1].evidence | startswith("Open the checks of PR #7")'
assert_jq '.checks | length == 1'
assert_jq '.summary | contains("0 passed, 0 failed, 2 need a person")'

case_begin "Fixture: a missing check is read again during its grace, and found"
new_case
check_seq "Pipeline Scripts" missing success
run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")" CRITERION_CHECK_GRACE=600
assert_exit 0
assert_jq '.criteria[0].status == "pass"'

case_begin "Fixture: a skipped check gives needs_person at once"
new_case
check_seq "Pipeline Scripts" skipped
run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")"
assert_exit 0
assert_jq '.criteria[0].status == "needs_person" and (.criteria[0].evidence | contains("was skipped"))'

case_begin "Fixture: a new head during the wait doesn't count the old head's result"
new_case
check_seq "Pipeline Scripts" pending success
heads "$SHA" "$NEW"
run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")"
assert_exit 0
assert_jq '.criteria[0].status == "needs_person"'
assert_jq '.criteria[0].evidence | contains("the PR head moved to `fedcba9` during the wait, so no result on `0123456` was counted")'
assert_jq '.checks | length == 1'
assert_eq "0" "$(grep -vc "^$SHA " "$stub/check-reads")" "reads of a check on another head"

case_begin "Fixture: one criterion waiting for a check and one for a person still ask the person, with only that criterion"
new_case
check_seq "Pipeline Scripts" pending success
R=$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")" "$(criterion needs_person "$ON_PHONE")")
run_wait "$R"
assert_exit 0
assert_jq '.criteria[0].status == "pass" and .criteria[1].status == "needs_person"'
run_gate "$(gate_contexts "$R" "$(flow_output)")"
assert_exit 0
assert_marker ask_person
assert_jq ".shown_criteria == ([\"$ON_PHONE\"] | tojson)"
assert_jq '.merge_gate_prompt | contains("1 acceptance criterion needs a person")'
assert_jq ".merge_gate_prompt | contains(\"$CI_PASSES\") | not"

case_begin "Fixture: without the wait step, needs_check asks a person at the gate"
new_case
R=$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")
run_gate "$(jq -cn --arg r "$R" '[{step: "verify-acceptance", iteration: 0, context: "VERIFIED", markers: [], structured_output: $r}]')"
assert_exit 0
assert_marker ask_person
assert_jq ".shown_criteria == ([\"$CI_PASSES\"] | tojson)"

case_begin "Fixture: no needs_check criterion passes the report on, without asking GitHub"
new_case
R=$(report "$(criterion pass "It builds")" "$(criterion needs_person "$ON_PHONE")")
run_wait "$R"
assert_exit 0
assert_marker verified
assert_eq "$(jq -c 'del(.markers)' <<< "$R")" "$(flow_output | jq -c 'del(.markers)')" "the report"
assert_eq "" "$(cat "$stub/calls")" "gh calls"

case_begin "Fixture: a dry run waits for nothing and passes the report on"
new_case
R=$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")
run_wait "$R" DRY_RUN=true
assert_exit 0
assert_jq '.criteria[0].status == "needs_check"'
assert_eq "" "$(cat "$stub/calls")" "gh calls"
run_wait '{{prior_output}}' DRY_RUN=true
assert_exit 0
assert_jq '.markers == [] and (.criteria == null)'

case_begin "Fixture: an unreadable report or a needs_check without a check name fails the step"
new_case
run_wait "not json"
assert_exit 1
assert_stderr_contains "could not read verify-acceptance's report"
run_wait "$(report "$(criterion needs_check "$CI_PASSES")")"
assert_exit 1
assert_stderr_contains "without the name of its check"
assert_eq "" "$(cat "$stub/calls")" "gh calls"

case_begin "Fixture: max_check_wait is read from the base branch; invalid means 30m, and 0s doesn't wait"
# A scratch origin with .conductor/pipeline.toml on main, and a clone of it.
origin=$(scratch_repo)
work=$(scratch_dir)
setting() { # VALUE — commit [acceptance] max_check_wait = VALUE on origin's main
  commit_file "$origin" .conductor/pipeline.toml "$(printf 'base = "0.49.0"\n\n[ci]\nruns_on_prs = true\nmax_check_wait = "9h"\n\n[acceptance] # the check\nmax_check_wait = %s # a comment\n' "$1")" "setting $1"
}
setting '"0s"'
rm -rf "$work" && git clone -q "$origin" "$work"
new_case
check_seq "Pipeline Scripts" pending success
(cd "$work" && run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")" BASE_BRANCH=main CRITERION_CHECK_WAIT= \
  && printf '%s\n%s\n' "$EXIT" "$STDOUT" > "$TEST_TMP/out")
EXIT=$(head -1 "$TEST_TMP/out"); STDOUT=$(tail -n +2 "$TEST_TMP/out")
assert_exit 0
assert_jq '.criteria[0].status == "needs_person" and (.criteria[0].evidence | contains("the wait for checks is off"))'
assert_eq "0" "$(grep -c "check-runs" "$stub/calls")" "check reads with the wait off"
for bad in '"30"' '"soon"' '30'; do
  setting "$bad"
  new_case
  check_seq "Pipeline Scripts" success
  (cd "$work" && run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")" BASE_BRANCH=main CRITERION_CHECK_WAIT= \
    && printf '%s\n%s\n%s\n' "$EXIT" "$(printf '%s' "$STDERR" | tr '\n' ' ')" "$STDOUT" > "$TEST_TMP/out")
  EXIT=$(head -1 "$TEST_TMP/out"); STDERR=$(sed -n 2p "$TEST_TMP/out"); STDOUT=$(tail -n +3 "$TEST_TMP/out")
  assert_exit 0
  assert_stderr_contains "must be a duration such as \"30m\""
  assert_stderr_contains "waiting up to 30m"
  assert_jq '.criteria[0].status == "pass"'
done
setting '"10m"'
new_case
check_seq "Pipeline Scripts" success
(cd "$work" && run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")" BASE_BRANCH=main CRITERION_CHECK_WAIT= \
  && printf '%s\n%s\n' "$EXIT" "$(printf '%s' "$STDERR" | tr '\n' ' ')" > "$TEST_TMP/out")
EXIT=$(head -1 "$TEST_TMP/out"); STDERR=$(sed -n 2p "$TEST_TMP/out")
assert_exit 0
assert_stderr_contains "waiting up to 10m"

case_begin "Fixture: a check that can't be read until the limit says so, not that it is still running"
new_case
mkdir -p "$stub/checks/Pipeline%20Scripts"
echo 'not json' > "$stub/checks/Pipeline%20Scripts/1.json"
run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")" CRITERION_CHECK_WAIT=1s CRITERION_CHECK_POLL=1
assert_exit 0
assert_jq '.criteria[0].status == "needs_person"'
assert_jq '.criteria[0].evidence | contains("the check could not be read from GitHub (last error: ")'
assert_jq '.criteria[0].evidence | contains("still running") | not'
assert_stderr_contains "could not read 'Pipeline Scripts'"

case_begin "Fixture: a base branch without the settings file is not a failure"
origin=$(scratch_repo)
commit_file "$origin" README.md "x" "readme"
work=$(scratch_dir)
rm -rf "$work" && git clone -q "$origin" "$work"
new_case
check_seq "Pipeline Scripts" success
(cd "$work" && run_wait "$(report "$(criterion needs_check "$CI_PASSES" "Pipeline Scripts")")" BASE_BRANCH=main CRITERION_CHECK_WAIT= \
  && printf '%s\n%s\n' "$EXIT" "$(printf '%s' "$STDERR" | tr '\n' ' ')" > "$TEST_TMP/out")
EXIT=$(head -1 "$TEST_TMP/out"); STDERR=$(sed -n 2p "$TEST_TMP/out")
assert_exit 0
assert_stderr_contains "waiting up to 30m"
case "$STDERR" in *"could not read .conductor/pipeline.toml"*) fail "an absent pipeline.toml was reported as unreadable" ;; esac
finish

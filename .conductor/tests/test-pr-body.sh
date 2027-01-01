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
source "$(dirname "$0")/lib.sh" || exit 1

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

case_begin "a blank PRIOR_CONTEXTS (only whitespace) exits non-zero without stderr"
body '   '
assert_exit_nonzero
assert_eq "" "$STDERR" "stderr"
body $'  \n'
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

# --- ## Workflow diagrams (#4283) ---------------------------------------------------------
# workflow-diagrams.sh's own cases are in test-workflow-diagrams.sh; here a stub draws, and the
# section lands between the body's sections.
DIAGRAM_STUB=$(scratch_dir)/draw
printf '#!/bin/sh\nprintf "flowchart TD\\n  stub\\n"\n' > "$DIAGRAM_STUB"
chmod +x "$DIAGRAM_STUB"
WF_REPO=$(scratch_repo)
commit_file "$WF_REPO" .conductor/workflows/one.wf "workflow one {}" "base"
git -C "$WF_REPO" checkout -q -b feat
commit_file "$WF_REPO" .conductor/workflows/two.wf "workflow two {}" "add"

# body_in REPO ENV... — pr-body.sh run in REPO.
body_in() {
  local r=$1
  shift
  STDOUT=$(cd "$r" && env "$@" bash "$SCRIPTS/pr-body.sh" 2>"$TEST_TMP/body-err")
  EXIT=$?
  STDERR=$(cat "$TEST_TMP/body-err")
}

case_begin "the Workflow diagrams section goes before Risks, for the whole body only"
body_in "$WF_REPO" "PRIOR_CONTEXTS=$FULL" PR_BODY_BASE=main "WORKFLOW_DIAGRAM_CONDUCTOR=$DIAGRAM_STUB"
assert_exit 0
assert_stdout_contains "<code>.conductor/workflows/two.wf</code> (added)"
order=$(printf '%s\n' "$STDOUT" | grep -E '^## ' | tr '\n' '|')
assert_eq "## Summary|## Implementation|## Verification|## Workflow diagrams|## Risks and open questions|" "$order" "section order"
assert_stdout_contains "</details>

## Risks and open questions"
body_in "$WF_REPO" "PRIOR_CONTEXTS=$SHA_CTX" PR_BODY_BASE=main PR_BODY_SECTION=verification \
  "WORKFLOW_DIAGRAM_CONDUCTOR=$DIAGRAM_STUB"
assert_exit 0
assert_stdout_not_contains "## Workflow diagrams"
body_in "$WF_REPO" "PRIOR_CONTEXTS=$FULL" "WORKFLOW_DIAGRAM_CONDUCTOR=$DIAGRAM_STUB"
assert_exit 0
assert_stdout_not_contains "## Workflow diagrams"

case_begin "workflow-diagrams.sh's skip note reaches the caller instead of being discarded"
OLD_DRAW=$(scratch_dir)/old-draw
printf '#!/bin/sh\necho "error: unrecognized subcommand diagram" >&2\nexit 2\n' > "$OLD_DRAW"
chmod +x "$OLD_DRAW"
body_in "$WF_REPO" "PRIOR_CONTEXTS=$FULL" PR_BODY_BASE=main "WORKFLOW_DIAGRAM_CONDUCTOR=$OLD_DRAW"
assert_exit 0
assert_stdout_not_contains "## Workflow diagrams"
assert_stderr_contains "conductor older than 0.41.0"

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

# --- ## Proof of the criteria (#4365) ------------------------------------------------------
source "$SCRIPTS/lib-criteria-proof.sh" || exit 1
# The criterion holds what would end an HTML comment, and the name a double dash.
PROOF='[{"criterion":"`run --wait` prints <a> --> b","tests":[{"file":"core/src/a.rs","name":"a::tests::waits"},{"file":".conductor/tests/test-a.sh","name":"--wait: it `waits`"}]},{"criterion":"It looks right","tests":[],"no_test":"a person looks at it"}]'
# with_proof JSON — an agent's structured output with that proof.
with_proof() { jq -nc --argjson p "$1" '{context: "x", proof: $p}'; }
PROOF_CTX=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder.' "$(with_proof "$PROOF")")" "$(entry verify PASS "$VERIFY_PASS")")
SECTION='## Proof of the criteria

The tests the author of the change lists for each acceptance criterion. The acceptance check compares them with the issue.

- `run --wait` prints <a> --> b
  - `a::tests::waits` in `core/src/a.rs`
  - `--wait: it '"'waits'"'` in `.conductor/tests/test-a.sh`
- It looks right
  - no test: a person looks at it'

case_begin "the proof goes before ## Verification, and reads back as it was given (#4365)"
body "$PROOF_CTX"
assert_exit 0
assert_eq "" "$STDERR" "stderr"
order=$(printf '%s\n' "$STDOUT" | grep -E '^## ' | tr '\n' '|')
assert_eq "## Summary|## Implementation|## Proof of the criteria|## Verification|## Risks and open questions|" "$order" "section order"
assert_stdout_contains "$SECTION"
assert_eq "$PROOF" "$(proof_from_body "$STDOUT")" "the list read back"
assert_eq 1 "$(grep -c '^<!-- conductor:criteria-proof ' <<< "$STDOUT")" "data comments"
data=$(grep '^<!-- conductor:criteria-proof ' <<< "$STDOUT")
data=${data#"<!-- conductor:criteria-proof "}
data=${data%" -->"}
case "$data" in *'>'* | *--*) fail "the data can end the comment: $data" ;; esac

case_begin "PR_BODY_SECTION=proof prints the section alone, also with an old conductor (#4365)"
body "$PROOF_CTX" PR_BODY_SECTION=proof "VERIFY_CONFIG_CONDUCTOR=$OLD_DIR/conductor"
assert_exit 0
case "$STDOUT" in "$SECTION"*) ;; *) fail "expected the section alone: $STDOUT" ;; esac
assert_stdout_not_contains "## Summary"
body "$FULL" PR_BODY_SECTION=proof
assert_exit 0
assert_eq "" "$STDOUT" "without a proof"
body 'not json' PR_BODY_SECTION=proof
assert_exit_nonzero
assert_stderr_contains "not a JSON array"

case_begin "the last step with a non-empty proof wins, whatever its name (#4365)"
NEWER='[{"criterion":"It looks right","tests":[{"file":"x.rs","name":"looks"}]}]'
later=$(jq -c --argjson a "$(entry fix-verify x "$(with_proof "$NEWER")")" \
  --argjson b "$(entry address-reviews x '{"context":"x","proof":[]}')" --argjson c "$(entry push x)" '. + [$a, $b, $c]' <<< "$PROOF_CTX")
body "$later"
assert_eq "$NEWER" "$(proof_from_body "$STDOUT")" "the list"

case_begin "proof_splice: replaces the section, keeps the rest, and finds a place without one (#4365)"
new=$(proof_section "$NEWER")
body "$PROOF_CTX"
with_note="$STDOUT

<!-- conductor-summary-head: abc -->

Closes #5"
STDOUT=$(proof_splice "$with_note" "$new")
assert_eq "$NEWER" "$(proof_from_body "$STDOUT")" "the list after a replacement"
assert_eq "$(sed '/^## Proof/,/^<!-- conductor:criteria-proof/d' <<< "$with_note")" \
  "$(sed '/^## Proof/,/^<!-- conductor:criteria-proof/d' <<< "$STDOUT")" "the rest of the body"
# Its data comment was edited out: up to the next heading or the note at the end, nothing more.
STDOUT=$(proof_splice $'## Proof of the criteria\n\n- old\n\n<!-- conductor-summary-head: abc -->\n\nCloses #5' "$new")
assert_eq "$new

<!-- conductor-summary-head: abc -->

Closes #5" "$STDOUT" "without the data comment"
STDOUT=$(proof_splice $'## Summary\n\ntext\n\n<!-- conductor-summary-head: abc -->\n\nCloses #5' "$new")
assert_eq "## Summary

text

$new

<!-- conductor-summary-head: abc -->

Closes #5" "$STDOUT" "no other section"
STDOUT=$(proof_splice $'## Summary\n\ntext\n\n## Smokes\n\n- s' "$new")
assert_eq "## Summary

text

$new

## Smokes

- s" "$STDOUT" "before Smokes"

case_begin "proof_from_body: only one section with one valid comment counts (#4365)"
comment=$(grep '^<!-- conductor:criteria-proof ' <<< "$new")
for text in "$comment" "## Summary

$comment" "$new

$new" "## Proof of the criteria

$comment
$comment" "## Proof of the criteria

## Verification

$comment" "## Proof of the criteria

<!-- conductor:criteria-proof {\"a\":1} -->"; do
  assert_eq "" "$(proof_from_body "$text")" "the list in: $text"
done
assert_eq "$NEWER" "$(proof_from_body "$(sed $'s/$/\r/' <<< "$new")")" "a body with CRLF"


# --- ## Measurements (#4522) -----------------------------------------------------------------
source "$SCRIPTS/lib-measurements.sh" || exit 1
MCRIT="The PR gives the time before and after"
MPLAN=$(jq -c --arg c "$MCRIT" '. + {measurements: [{criterion: $c, command: "time ./run", commits: ["origin/main", "HEAD"]}]}' <<< "$PLAN")
# took JSON — a change report with that measurements list.
took() { jq -nc --argjson m "$1" '{context: "x", measurements: $m}'; }
MTAKEN=$(jq -nc --arg c "$MCRIT" '[{criterion: $c, command: "time ./run", commit: "before abc1234, after def5678",
  result: "## Times\n\nbefore 4.1 s, after 0.9 s <!-- x -->", load_avg: "before 1.2, after 1.4"}]')
MSECTION='## Measurements

The measurements the acceptance criteria ask for, taken after the last code change. The acceptance check reads them as evidence.

**The PR gives the time before and after**

- Command: `time ./run`
- Commit: `before abc1234, after def5678`
- 1-minute load average: before 1.2, after 1.4

### Times

before 4.1 s, after 0.9 s &lt;!-- x -->'

case_begin "PR_BODY_SECTION=measurements prints the section alone, also with an old conductor (#4522)"
MCTX=$(contexts "$(entry plan x "$MPLAN")" "$(entry implement 'Changed the builder.' "$(took "$MTAKEN")")" "$(entry verify PASS "$VERIFY_PASS")")
body "$MCTX" PR_BODY_SECTION=measurements "VERIFY_CONFIG_CONDUCTOR=$OLD_DIR/conductor"
assert_exit 0
assert_eq "$MSECTION" "$STDOUT" "the section"
body "$FULL" PR_BODY_SECTION=measurements
assert_exit 0
assert_eq "" "$STDOUT" "without measurements"
body 'not json' PR_BODY_SECTION=measurements
assert_exit_nonzero
assert_stderr_contains "not a JSON array"

case_begin "the measurements go before the proof and ## Verification (#4522)"
both=$(contexts "$(entry plan x "$MPLAN")" \
  "$(entry implement 'Changed the builder.' "$(jq -c --argjson p "$PROOF" '. + {proof: $p}' <<< "$(took "$MTAKEN")")")" \
  "$(entry verify PASS "$VERIFY_PASS")")
body "$both"
assert_exit 0
assert_eq "" "$STDERR" "stderr"
order=$(printf '%s\n' "$STDOUT" | grep -E '^## ' | tr '\n' '|')
assert_eq "## Summary|## Implementation|## Measurements|## Proof of the criteria|## Verification|## Risks and open questions|" "$order" "section order"
assert_stdout_contains "$MSECTION"
assert_eq "$PROOF" "$(proof_from_body "$STDOUT")" "the proof read back"

case_begin "the last list wins: take-measurements' list replaces implement's (#4522)"
NEWER_M=$(jq -c '.[0].result = "before 4.0 s, after 0.8 s"' <<< "$MTAKEN")
later=$(jq -c --argjson a "$(entry take-measurements x "$(took "$NEWER_M")")" \
  --argjson b "$(entry address-reviews x '{"context":"x","measurements":[]}')" '. + [$a, $b]' <<< "$MCTX")
body "$later" PR_BODY_SECTION=measurements
assert_exit 0
assert_stdout_contains "before 4.0 s, after 0.8 s"
assert_stdout_not_contains "before 4.1 s"
assert_stdout_not_contains "No measurement for:"

case_begin "a planned measurement no step took gets a line that names it (#4522)"
body "$(contexts "$(entry plan x "$MPLAN")" "$(entry implement 'Changed the builder.')")" PR_BODY_SECTION=measurements
assert_exit 0
assert_stdout_contains "## Measurements"
assert_stdout_contains "No measurement for: $MCRIT (the plan asked for it)."
assert_stdout_not_contains "- Command:"

case_begin "a measurements section that can't be built warns instead of vanishing silently (#4522)"
FAKE_BIN="$TEST_TMP/fake-jq-bin"
mkdir -p "$FAKE_BIN"
printf '#!/usr/bin/env bash\ncase "$*" in *"have[]"*) exit 1 ;; esac\nexec "%s" "$@"\n' "$(command -v jq)" > "$FAKE_BIN/jq"
chmod +x "$FAKE_BIN/jq"
body "$both" "PATH=$FAKE_BIN:$PATH"
assert_exit 0
assert_stderr_contains "the measurements section could not be built"
assert_stdout_not_contains "## Measurements"

case_begin "measurements_splice: replaces the section and keeps the rest (#4522)"
old=$'## Summary\n\ntext\n\n## Measurements\n\nold numbers\n\n## Verification\n\n- v\n\nCloses #5'
STDOUT=$(measurements_splice "$old" "$MSECTION")
assert_eq "## Summary

text

$MSECTION

## Verification

- v

Closes #5" "$STDOUT" "the body"
STDOUT=$(measurements_splice $'## Summary\n\ntext\n\nCloses #5' "$MSECTION")
assert_eq "## Summary

text

$MSECTION

Closes #5" "$STDOUT" "above Closes"

# --- ## Needs a person (#4785) ----------------------------------------------------------------
source "$SCRIPTS/lib-needs-person.sh" || exit 1
NPA='{"what":"Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.","command":"git push origin --delete release/0.22.2"}'
NPB='{"what":"Rotate the deploy key of the staging server."}'
# needs JSON — a change report with that needs_person list.
needs() { jq -nc --argjson n "$1" '{context: "x", needs_person: $n}'; }
NP_A_LINES='- Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.
  `git push origin --delete release/0.22.2`'
NP_B_LINE='- Rotate the deploy key of the staging server.'

case_begin "needs a person: no entry, or an empty list, leaves the section out (#4785)"
for report in '{"context":"x"}' "$(needs '[]')"; do
  ctx=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder.' "$report")" "$(entry verify PASS "$VERIFY_PASS")")
  body "$ctx"
  assert_exit 0
  assert_eq "" "$STDERR" "stderr"
  assert_stdout_not_contains "## Needs a person"
  assert_stdout_not_contains "conductor:needs-person"
  body "$ctx" PR_BODY_SECTION=needs_person
  assert_exit 0
  assert_eq "" "$STDOUT" "the section alone"
done

case_begin "needs a person: one entry with a command and one without, each as the ticket shows it (#4785)"
ctx=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder.' "$(needs "[$NPA,$NPB]")")" "$(entry verify PASS "$VERIFY_PASS")")
body "$ctx" PR_BODY_SECTION=needs_person
assert_exit 0
assert_eq "## Needs a person

$NP_A_LINES
$NP_B_LINE
<!-- conductor:needs-person $(jq -rn --argjson a "$NPA" --argjson b "$NPB" '[$a, $b] | tojson | @base64') -->" "$STDOUT" "the section"
assert_eq "[$NPA,$NPB]" "$(needs_person_from_body <<< "$STDOUT")" "the entries read back"
body "$ctx"
assert_exit 0
order=$(printf '%s\n' "$STDOUT" | grep -E '^## ' | tr '\n' '|')
assert_eq "## Summary|## Implementation|## Needs a person|## Verification|## Risks and open questions|" "$order" "section order"

case_begin "needs a person: the entries of two rounds are listed together, the first round's first (#4785)"
ctx=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder.' "$(needs "[$NPA]")")" \
  "$(entry verify FAIL '{"passed":false}')" "$(entry fix-verify x "$(needs "[$NPB]")")" "$(entry verify PASS "$VERIFY_PASS")")
body "$ctx" PR_BODY_SECTION=needs_person
assert_exit 0
assert_eq "## Needs a person

$NP_A_LINES
$NP_B_LINE" "$(sed '$d' <<< "$STDOUT")" "the section"

case_begin "needs a person: the same entry twice is listed once (#4785)"
again=$(jq -c '.what = "  delete the branch   release/0.22.2 on github. I pushed it by mistake, and a repository rule refuses my delete" | .command = "other"' <<< "$NPA")
ctx=$(contexts "$(entry implement 'Changed the builder.' "$(needs "[$NPA,$NPA]")")" "$(entry address-reviews x "$(needs "[$again,$NPB]")")")
body "$ctx" PR_BODY_SECTION=needs_person
assert_exit 0
assert_eq "## Needs a person

$NP_A_LINES
$NP_B_LINE" "$(sed '$d' <<< "$STDOUT")" "the section"
assert_eq 2 "$(grep -c '^- ' <<< "$STDOUT" | tr -d ' ')" "entries"
body 'not json' PR_BODY_SECTION=needs_person
assert_exit_nonzero
assert_stderr_contains "not a JSON array"

case_begin "needs a person: the section goes before ## Measurements, which keeps its place (#4785)"
ctx=$(contexts "$(entry plan x "$MPLAN")" "$(entry implement 'Changed the builder.' "$(jq -c --argjson n "[$NPB]" '. + {needs_person: $n}' <<< "$(took "$MTAKEN")")")" "$(entry verify PASS "$VERIFY_PASS")")
body "$ctx"
assert_exit 0
order=$(printf '%s\n' "$STDOUT" | grep -E '^## ' | tr '\n' '|')
assert_eq "## Summary|## Implementation|## Needs a person|## Measurements|## Verification|## Risks and open questions|" "$order" "section order"
assert_stdout_contains "$MSECTION"

finish

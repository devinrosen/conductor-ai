#!/usr/bin/env bash
# A standalone review-pr round blocks, then iterate-pr follows on the same head with no reply:
# the aggregate must not approve (#3587, runkon#217). Runs the real scripts in sequence against
# one stub gh and a scratch repo, through both ways iterate-pr can follow a standalone review
# on an unchanged head: a forced / pushback re-review (the full swarm runs, and every reviewer
# may skip the earlier finding), and the reuse path (the earlier review is handed on).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

# The stub gh serves $GH_STUB_DIR/reviews.json (the PR's reviews) for every reviews call and
# empty arrays for the comment calls; `gh api .../reviews/55` returns the one review.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "pr view") exit 1 ;;
  "api --paginate")
    case "$3" in
      */reviews) jq -c '.[]' "$d/reviews.json"; exit 0 ;;
      */issues/*/comments | */pulls/*/comments) exit 0 ;;
    esac ;;
  "api repos/o/r/pulls/7/reviews/55") jq -c '.[0]' "$d/reviews.json"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

# assert_posted FIELD — the review built from the last script's output (an aggregate) has its FIELD
# findings, unchanged, in the data the next round reads.
assert_posted() {
  local want got
  want=$(flow_output | jq -cS --arg f "$1" '.[$f]')
  # shellcheck disable=SC2086  # the conductor command is word-split, as in lib-pipeline-conductor.sh
  got=$(flow_output | jq -c '{aggregate: ., delivery: "review", own_pr: false, base: null,
      reviewed_commit: null, pr_head: null, scope: {kind: "full"}, previous_round: null,
      detected: {code: false, security: false, workflow: false}, pipeline_notice: null,
      sections: {skipped_reviewers: false, coverage: false, since_last_review: false},
      repo_sections: null, file_issues: false}' \
    | ${VERIFY_CONFIG_CONDUCTOR} pipeline review-body 2> /dev/null \
    | jq -c '{id: 1, body: .body, user: {login: "owner", type: "User"}, author_association: "OWNER"}' \
    | ${VERIFY_CONFIG_CONDUCTOR} pipeline posted-reviews --delivery review \
    | jq -cS --arg f "$1" '.reviews[0].data[$f]')
  assert_eq "$want" "$got" "$1 in the posted data"
}

BOT='conductor-ai-reviewer[bot]'
b64() { printf '%s' "$1" | base64 | tr -d '\n'; }

repo=$(scratch_repo)
commit_file "$repo" src/t.rs "fn parse() {}" "init"
cd "$repo" || die "cd failed"
head=$(git rev-parse HEAD)
stub=$(scratch_dir)
write_stub "$stub"

# The standalone round's posted review: blocked on one Test Coverage warning, on HEAD.
payload=$(jq -nc '{v: 1, overall_approved: false, summary: "1 blocking finding(s)", scope: "full", since: "",
  reviewed_by: "Test Coverage", answered_findings: [],
  blocking_findings: [{reviewer: "Test Coverage", file: "src/t.rs", line: 4, severity: "warning",
                       message: "no test for the parse-error branch"}]}')
body=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload")")
jq -nc --arg c "$head" --arg b "$body" --arg bot "$BOT" \
  '[{id: 55, user: {login: $bot, type: "Bot"}, author_association: "NONE", state: "CHANGES_REQUESTED",
     commit_id: $c, body: $b, submitted_at: "2026-01-02T00:00:00Z", html_url: "https://example/r/55"}]' > "$stub/reviews.json"

ENVV=(PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 PR_NUMBER=7 TRUSTED_REVIEW_BOTS="$BOT")

case_begin "forced re-review on the same head: the carried finding keeps the aggregate from approving"
run_script review-scope.sh "${ENVV[@]}" FORCE_REVIEW=true
assert_exit 0
assert_jq '.review_scope == "full" and .reuse_review_id == ""'
assert_no_marker reuse_review

run_script fetch-previous-round.sh "${ENVV[@]}"
assert_exit 0
assert_jq '.previous_needs_check == "false" and .previous_available == "true" and (.previous_blocking | length) == 1'
prev_out=$(flow_output | jq -c .)

# No reply and an unchanged head: the reply-check agent has nothing to judge and doesn't run.
run_script fetch-pr-replies.sh "${ENVV[@]}" PREVIOUS_NEEDS_CHECK=false
assert_exit 0
assert_no_marker needs_reply_check
replies_out=$(flow_output | jq -c .)

# Every reviewer that ran approves and none repeats the finding (Test Coverage didn't run).
ctx() { # STEP OUTPUT_JSON
  jq -cn --arg s "$1" --argjson o "$2" '{step: $s, iteration: 0, context: "", markers: [], structured_output: ($o | tojson)}'
}
approve='{"approved": true, "findings": [], "summary": "ok"}'
PC=$(jq -cn \
  --argjson a "$(ctx fetch-previous-round "${prev_out}")" \
  --argjson b "$(ctx fetch-pr-replies "${replies_out}")" \
  --argjson c "$(ctx review-architecture "${approve}")" \
  --argjson d "$(ctx review-security "${approve}")" '[$a, $b, $c, $d]')
run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
assert_exit 0
assert_jq '.overall_approved == false'
assert_no_marker approved
assert_marker has_blocking_findings
assert_jq '(.blocking_findings | length) == 1 and .blocking_findings[0].reviewer == "Test Coverage" and .blocking_findings[0].carried_from == "'"${head:0:8}"'"'
assert_jq '.blocking_findings[0].message | startswith("Still open from the previous review")'

# The carried finding travels into the next round's payload (submit-review passes the field on).
assert_posted blocking_findings

case_begin "reuse path on the same head: the earlier review's blocking finding is handed on"
run_script review-scope.sh "${ENVV[@]}"
assert_exit 0
assert_marker reuse_review
assert_jq '.reuse_review_id == "55"'
run_script reuse-review.sh "${ENVV[@]}" REVIEW_ID=55
assert_exit 0
assert_marker has_blocking_findings
assert_no_marker approved
assert_jq '.overall_approved == false and (.blocking_findings | length) == 1'

case_begin "a trusted reply on the file answers the carried finding, so the aggregate can approve"
reply_out=$(jq -cn '{markers: ["has_replies", "needs_reply_check"], context: "", replies: [
  {kind: "inline", author: "owner", author_type: "User", author_association: "OWNER", path: "src/t.rs", line: 4, body: "by design"}]}')
check_out=$(jq -cn '{answered: [], previous: [{reviewer: "review-test-coverage", file: "src/t.rs", line: 4, status: "answered",
  answered_by: "owner", reply: "by design", reason: "explained"}], summary: "s"}')
PC=$(jq -cn \
  --argjson a "$(ctx fetch-previous-round "${prev_out}")" \
  --argjson b "$(ctx fetch-pr-replies "${reply_out}")" \
  --argjson k "$(ctx review-reply-check "${check_out}")" \
  --argjson c "$(ctx review-architecture "${approve}")" \
  --argjson d "$(ctx review-security "${approve}")" '[$a, $b, $k, $c, $d]')
run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
assert_exit 0
assert_marker approved
assert_jq '(.blocking_findings | length) == 0 and (.answered_findings | length) == 1'

case_begin "a finding fixed two rounds back is reported fixed, not carried (#3624)"
repo2=$(scratch_repo)
commit_file "$repo2" src/f.rs $'fn f() {\n  old();\n}' "A"
a_sha=$(git -C "$repo2" rev-parse HEAD)
commit_file "$repo2" src/f.rs $'fn f() {\n  fixed();\n}' "B fix"
commit_file "$repo2" src/other.rs "fn o() {}" "C"
c_sha=$(git -C "$repo2" rev-parse HEAD)
cd "$repo2" || die "cd failed"
payload2=$(jq -nc --arg cf "${a_sha:0:8}" '{v: 1, overall_approved: false, summary: "1", scope: "incremental", since: "",
  reviewed_by: "Security", answered_findings: [],
  blocking_findings: [{reviewer: "Security", file: "src/f.rs", line: 2, severity: "critical", carried_from: $cf,
                       message: "Still open from the previous review (\($cf)): neither fixed nor answered. old() is unsafe"}]}')
body2=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload2")")
jq -nc --arg c "$c_sha" --arg b "$body2" --arg bot "$BOT" \
  '[{id: 55, user: {login: $bot, type: "Bot"}, author_association: "NONE", state: "CHANGES_REQUESTED",
     commit_id: $c, body: $b, submitted_at: "2026-01-02T00:00:00Z", html_url: "https://example/r/55"}]' > "$stub/reviews.json"
run_script fetch-previous-round.sh "${ENVV[@]}"
assert_exit 0
assert_jq '.previous_needs_check == "true" and .previous_blocking[0].file_changed == true'
prev2=$(flow_output | jq -c .)
none_replies=$(jq -cn '{markers: [], context: "", replies: []}')
fixed_check=$(jq -cn '{answered: [], previous: [{reviewer: "review-security", file: "src/f.rs", line: 2, status: "fixed", reason: "head shows fixed()"}], summary: "s"}')
PC=$(jq -cn \
  --argjson a "$(ctx fetch-previous-round "${prev2}")" \
  --argjson b "$(ctx fetch-pr-replies "${none_replies}")" \
  --argjson k "$(ctx review-reply-check "${fixed_check}")" \
  --argjson c "$(ctx review-architecture "${approve}")" \
  --argjson d "$(ctx review-security "${approve}")" '[$a, $b, $k, $c, $d]')
run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
assert_exit 0
assert_marker approved
assert_jq '(.blocking_findings | length) == 0 and (.summary | contains("fixed or answered"))'

case_begin "a person's basename-only reply answers a carried Security finding; a bot's doesn't (#3624)"
person_replies=$(jq -cn '{markers: ["has_replies"], context: "", replies: [
  {kind: "comment", author: "owner", author_type: "User", author_association: "OWNER", path: "", body: "Security, f.rs:2 was fixed in B"}]}')
bot_replies=$(jq -cn '{markers: ["has_replies"], context: "", replies: [
  {kind: "comment", author: "triage[bot]", author_type: "Bot", author_association: "NONE", path: "", body: "Security, f.rs:2 is fine"}]}')
ans_check() { jq -cn --arg by "$1" '{answered: [], previous: [{reviewer: "review-security", file: "src/f.rs", line: 2, status: "answered", answered_by: $by, reply: "r", reason: "r"}], summary: "s"}'; }
PC=$(jq -cn \
  --argjson a "$(ctx fetch-previous-round "${prev2}")" \
  --argjson b "$(ctx fetch-pr-replies "${person_replies}")" \
  --argjson k "$(ctx review-reply-check "$(ans_check owner)")" \
  --argjson c "$(ctx review-architecture "${approve}")" \
  --argjson d "$(ctx review-security "${approve}")" '[$a, $b, $k, $c, $d]')
run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
assert_exit 0
assert_marker approved
assert_jq '(.answered_findings | length) == 1 and .answered_findings[0].answered_by_person == true'
PC=$(jq -cn \
  --argjson a "$(ctx fetch-previous-round "${prev2}")" \
  --argjson b "$(ctx fetch-pr-replies "${bot_replies}")" \
  --argjson k "$(ctx review-reply-check "$(ans_check 'triage[bot]')")" \
  --argjson c "$(ctx review-architecture "${approve}")" \
  --argjson d "$(ctx review-security "${approve}")" '[$a, $b, $k, $c, $d]')
run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
assert_exit 0
assert_no_marker approved
assert_jq '(.blocking_findings | length) == 1'

# --- a fix reply-check can't see (#3749) ---
# A: the cited file; B: grows it past the cited file's diff cap, so its diff is cut off. The
# latest review is at A and blocked on one finding there; HEAD is B.
repo3=$(scratch_repo)
commit_file "$repo3" src/u.rs $'fn parse() {\n  todo!()\n}' "A"
a3=$(git -C "$repo3" rev-parse HEAD)
big=$(awk 'BEGIN { for (i = 0; i < 600; i++) printf "fn filler_%04d() { let _value = %d; }\n", i, i }')
commit_file "$repo3" src/u.rs "$(printf 'fn parse() {\n  Ok(())\n}\n%s' "$big")" "B: fix plus a large test module"
b3=$(git -C "$repo3" rev-parse HEAD)
cd "$repo3" || die "cd failed"

# uv_round REVIEWER SEVERITY STATUS [QUOTE] — the review at A blocked on one finding by REVIEWER;
# run fetch-previous-round at B, then aggregate with reply-check saying STATUS (none: no entry),
# with QUOTE as its quote when given, and every reviewer, the raising one included, running this
# round and approving.
uv_round() {
  local pl bd check entries
  pl=$(jq -nc --arg r "$1" --arg sv "$2" '{v: 1, overall_approved: false, summary: "1", scope: "full", since: "",
    reviewed_by: $r, answered_findings: [],
    blocking_findings: [{reviewer: $r, file: "src/u.rs", line: 2, severity: $sv, message: "parse is unimplemented"}]}')
  bd=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$pl")")
  jq -nc --arg c "$a3" --arg b "$bd" --arg bot "$BOT" \
    '[{id: 55, user: {login: $bot, type: "Bot"}, author_association: "NONE", state: "CHANGES_REQUESTED",
       commit_id: $c, body: $b, submitted_at: "2026-01-02T00:00:00Z", html_url: "https://example/r/55"}]' > "$stub/reviews.json"
  run_script fetch-previous-round.sh "${ENVV[@]}"
  assert_exit 0
  assert_jq '.previous_blocking[0] | .file_changed == true and .diff_truncated == true and (.diff | endswith("[truncated]")) and .last_change == "'"${b3:0:7}"'"'
  assert_jq '.previous_blocking[0].evidence_complete == false'
  local prev3
  prev3=$(flow_output | jq -c .)
  entries=("$(ctx fetch-previous-round "${prev3}")" "$(ctx fetch-pr-replies "${none_replies}")")
  if [ "$3" != none ]; then
    check=$(jq -cn --arg st "$3" --arg r "$1" --arg q "${4:-}" '{answered: [], previous: [{reviewer: $r, file: "src/u.rs", line: 2, status: $st,
      reason: "the diff is truncated before the change that matters"} + (if $q != "" then {quote: $q} else {} end)], summary: "s"}')
    entries+=("$(ctx review-reply-check "${check}")")
  fi
  entries+=("$(ctx review-architecture "${approve}")" "$(ctx review-security "${approve}")" "$(ctx review-test-coverage "${approve}")")
  PC=$(printf '%s\n' "${entries[@]}" | jq -cs '.')
  run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
  assert_exit 0
}

case_begin "a truncated diff, reply-check unverified, the reviewer doesn't re-raise it: a note, not blocking"
uv_round "Test Coverage" warning unverified
assert_marker approved
assert_jq '(.blocking_findings | length) == 0 and (.unverified_findings | length) == 1'
assert_jq '.unverified_findings[0].message | ascii_downcase | contains("may be fixed in")'
# submit-review would list it and carry it in its payload.
assert_posted unverified_findings

case_begin "the same with a Security finding still blocks, as not confirmed fixed"
uv_round "Security" warning unverified
assert_no_marker approved
assert_jq '(.unverified_findings | length) == 0 and (.blocking_findings | length) == 1'
assert_jq '.blocking_findings[0].message | startswith("Still open from the previous review") and (contains("neither fixed nor answered") | not) and contains("not confirmed fixed")'

case_begin "the same with a critical finding still blocks, as not confirmed fixed"
uv_round "Test Coverage" critical unverified
assert_no_marker approved
assert_jq '(.unverified_findings | length) == 0 and (.blocking_findings | length) == 1'
assert_jq '.blocking_findings[0].message | startswith("Still open from the previous review") and (contains("neither fixed nor answered") | not)'

case_begin "an open finding quoting a line at HEAD on the same change still blocks, partly fixed in its last change (#4289)"
uv_round "Test Coverage" warning open "fn parse() {"
assert_no_marker approved
assert_jq '(.unverified_findings | length) == 0 and (.blocking_findings[0].message | contains("partly fixed in '"${b3:0:7}"': the diff is truncated"))'

case_begin "an open finding without a quote on the same change: possibly fixed, not blocking (#3866)"
uv_round "Test Coverage" warning open
assert_marker approved
assert_jq '(.blocking_findings | length) == 0 and (.unverified_findings | length) == 1'
assert_jq '.unverified_findings[0].reason | startswith("Reply check said open, but its evidence was cut off and it quoted no line found at HEAD: ")'

case_begin "an open finding quoting a line that isn't at HEAD: treated as no quote (#3866)"
uv_round "Test Coverage" warning open "  todo!()"
assert_marker approved
assert_jq '(.unverified_findings | length) == 1'

case_begin "an open Security finding without a quote still blocks (#3866)"
uv_round "Security" warning open
assert_no_marker approved
assert_jq '(.unverified_findings | length) == 0 and (.blocking_findings | length) == 1'

case_begin "no reply-check entry on the same change still blocks, neither fixed nor answered"
uv_round "Test Coverage" warning none
assert_no_marker approved
assert_jq '(.unverified_findings | length) == 0 and (.blocking_findings[0].message | contains("neither fixed nor answered"))'

case_begin "unverified when the raising reviewer didn't run this round still blocks"
uv_round "DRY Abstraction" warning unverified
assert_no_marker approved
assert_jq '(.unverified_findings | length) == 0 and (.blocking_findings[0].message | contains("not confirmed fixed"))'

# --- the fix is in another file (#3783) ---
# The downstream run: round 1 asked for a test of a build script's failure paths, and the fix
# added one without touching the script. A: the script; B: the new test file.
repo4=$(scratch_repo)
commit_file "$repo4" scripts/build.sh $'#!/bin/sh\nmake ui-tests || exit 1' "A"
a4=$(git -C "$repo4" rev-parse HEAD)
commit_file "$repo4" tests/test-build.sh 'ui_test_build_failure_exits_1() { :; }' "B: test the failure paths"
b4=$(git -C "$repo4" rev-parse HEAD)
cd "$repo4" || die "cd failed"
changes='{"approved": false, "findings": [{"file": "scripts/build.sh", "line": 4, "severity": "warning", "message": "still no test"}], "summary": "s"}'

# ef_round REVIEWER SEVERITY STATUS OUTPUT [COMMIT] — the review at COMMIT (default A) blocked on
# one finding by REVIEWER on the build script; HEAD is B. Runs fetch-previous-round, then
# fetch-pr-replies with the needs-check value it gave, then the aggregate with reply-check saying
# STATUS. OUTPUT is this round's Test Coverage output: JSON, "unreadable", or "absent".
ef_round() {
  local pl bd prev4 needs replies4 check entries
  pl=$(jq -nc --arg r "$1" --arg sv "$2" '{v: 1, overall_approved: false, summary: "1", scope: "full", since: "",
    reviewed_by: $r, answered_findings: [],
    blocking_findings: [{reviewer: $r, file: "scripts/build.sh", line: 2, severity: $sv, message: "the failure paths have no test"}]}')
  bd=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$pl")")
  jq -nc --arg c "${5:-$a4}" --arg b "$bd" --arg bot "$BOT" \
    '[{id: 55, user: {login: $bot, type: "Bot"}, author_association: "NONE", state: "CHANGES_REQUESTED",
       commit_id: $c, body: $b, submitted_at: "2026-01-02T00:00:00Z", html_url: "https://example/r/55"}]' > "$stub/reviews.json"
  run_script fetch-previous-round.sh "${ENVV[@]}"
  assert_exit 0
  prev4=$(flow_output | jq -c .)
  needs=$(jq -r '.previous_needs_check' <<< "${prev4}")
  run_script fetch-pr-replies.sh "${ENVV[@]}" PREVIOUS_NEEDS_CHECK="${needs}"
  assert_exit 0
  if [ "${needs}" = true ]; then assert_marker needs_reply_check; else assert_no_marker needs_reply_check; fi
  replies4=$(flow_output | jq -c .)
  check=$(jq -cn --arg st "$3" --arg r "$1" '{answered: [], previous: [{reviewer: $r, file: "scripts/build.sh", line: 2, status: $st,
    reason: "tests/test-build.sh covers the UI test build failure"}], summary: "s"}')
  entries=("$(ctx fetch-previous-round "${prev4}")" "$(ctx fetch-pr-replies "${replies4}")" "$(ctx review-reply-check "${check}")"
    "$(ctx review-architecture "${approve}")" "$(ctx review-security "${approve}")")
  case "$4" in
    absent) ;;
    unreadable) entries+=('{"step":"review-test-coverage","iteration":0,"context":"not json","markers":[],"structured_output":null}') ;;
    *) entries+=("$(ctx review-test-coverage "$4")") ;;
  esac
  PC=$(printf '%s\n' "${entries[@]}" | jq -cs '.')
  run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
  assert_exit 0
}
assert_still_blocks() {
  assert_no_marker approved
  assert_marker has_blocking_findings
  assert_jq '(has("fixed_elsewhere_findings") | not) and (.unverified_findings | length) == 0'
}

case_begin "a new test file fixes a finding on an unchanged script: settled and listed as fixed"
ef_round "Test Coverage" warning fixed "${approve}"
assert_marker approved
assert_jq '(.blocking_findings | length) == 0 and (.fixed_elsewhere_findings | length) == 1'
assert_jq '.fixed_elsewhere_findings[0] | .file == "scripts/build.sh" and .carried_from == "'"${a4:0:8}"'"'
source "$SCRIPTS/lib-review-sections.sh" || exit 1
assert_eq "- **Fixed:** \`scripts/build.sh:2\` (Test Coverage) — in another file: tests/test-build.sh covers the UI test build failure" \
  "$(since_review_entry '{"file":"scripts/build.sh","line":2,"reviewer":"Test Coverage"}' "$(flow_output)" "$a4")" "listed as fixed"

case_begin "the same, reply-check unverified: possibly fixed, not blocking"
ef_round "Test Coverage" warning unverified "${approve}"
assert_marker approved
assert_jq '(.unverified_findings | length) == 1 and .unverified_findings[0].in_other_file == true'

case_begin "the same, but the reviewer didn't run this round: still blocks"
ef_round "Test Coverage" warning fixed absent
assert_still_blocks

case_begin "the same, but the reviewer's output is unreadable: still blocks"
ef_round "Test Coverage" warning fixed unreadable
assert_still_blocks
assert_jq 'any(.blocking_findings[]; .file == "scripts/build.sh" and .carried_from != null)'

case_begin "the same, but the reviewer raises it again: blocks"
ef_round "Test Coverage" warning fixed "${changes}"
assert_still_blocks
assert_jq '(.blocking_findings | length) == 1 and .blocking_findings[0].line == 4'

case_begin "the same with a Security finding: still blocks"
ef_round "Security" warning fixed "${approve}"
assert_still_blocks

case_begin "the same with a critical finding: still blocks"
ef_round "Test Coverage" critical fixed "${approve}"
assert_still_blocks

case_begin "no file changed since the review: fixed is not accepted"
ef_round "Test Coverage" warning fixed "${approve}" "$b4"
assert_still_blocks

case_begin "the reviewed commit isn't available (file_changed null): fixed is not accepted"
ef_round "Test Coverage" warning fixed "${approve}" ffffffffffffffffffffffffffffffffffffffff
assert_still_blocks

# --- a large round whose evidence left out the fix (#3866) ---
# PR #3862's second round: 19 findings from seven reviewers, and the new tests are each larger
# than the 6,000-byte related-diff cap, so reply-check saw none of them in full. It answered
# `open` for three Test Coverage findings although the tests exist at HEAD. A: the code the
# first round reviewed. B: a small change to every source file, plus the three test files.
repo5=$(scratch_repo)
src_file() { # NAME VERSION — 70 lines; VERSION is on lines 10, 40, 60 and 70
  awk -v n="$1" -v v="$2" 'BEGIN { for (i = 1; i <= 70; i++)
    printf "fn %s_%02d() { %s(%d); }\n", n, i, ((i % 30 == 10 || i == 60) ? v : "a"), i }'
}
mkdir -p "$repo5/src" "$repo5/scripts" "$repo5/tests"
for f in runner api queue model web db auth; do src_file "$f" a > "$repo5/src/$f.rs"; done
src_file verify a > "$repo5/scripts/verify.sh"
git -C "$repo5" add -A && git -C "$repo5" commit -q -m "A"
a5=$(git -C "$repo5" rev-parse HEAD)
for f in runner api queue model web db auth; do src_file "$f" b > "$repo5/src/$f.rs"; done
src_file verify b > "$repo5/scripts/verify.sh"
# The queue's Test Coverage finding is still visible at HEAD: this line stays.
printf 'fn queue_retry() { unchecked_retry(); }\n' >> "$repo5/src/queue.rs"
big_test() { # NAME — about 7,500 bytes
  awk -v n="$1" 'BEGIN { for (i = 0; i < 150; i++) printf "#[test] fn %s_%03d() { assert!(check(%d)); }\n", n, i, i }'
}
big_test runner_retries_after_limit > "$repo5/tests/runner_tests.rs"
big_test api_rejects_a_bad_gate > "$repo5/tests/api_tests.rs"
big_test verify_merge_fails_closed > "$repo5/tests/test-verify-and-merge.sh"
git -C "$repo5" add -A && git -C "$repo5" commit -q -m "B: fixes and the tests"
for t in runner_tests.rs api_tests.rs test-verify-and-merge.sh; do
  [ "$(wc -c < "$repo5/tests/$t" | tr -d ' ')" -gt 6000 ] || die "tests/$t is not larger than the cap"
done
cd "$repo5" || die "cd failed"

# step|file|line for each first-round finding.
R3862='review-test-coverage|src/runner.rs|10
review-test-coverage|src/api.rs|10
review-test-coverage|scripts/verify.sh|10
review-test-coverage|src/queue.rs|10
review-architecture|src/model.rs|10
review-architecture|src/web.rs|10
review-architecture|src/db.rs|10
review-error-handling|src/runner.rs|40
review-error-handling|src/api.rs|40
review-error-handling|src/queue.rs|40
review-error-handling|src/web.rs|40
review-dry-abstraction|src/model.rs|40
review-dry-abstraction|src/db.rs|40
review-dry-abstraction|src/auth.rs|40
review-performance|src/db.rs|60
review-performance|src/web.rs|60
review-security|src/auth.rs|10
review-security|src/api.rs|60
review-doc-accuracy|src/model.rs|60'
# Each with its display name, as submit-review records it.
steps5=$(printf '%s\n' "$R3862" | jq -Rsc '
  {"review-test-coverage": "Test Coverage", "review-architecture": "Architecture",
   "review-error-handling": "Error Handling", "review-dry-abstraction": "DRY Abstraction",
   "review-performance": "Performance", "review-security": "Security", "review-doc-accuracy": "Doc Accuracy"} as $names
  | split("\n") | map(select(. != "") | split("|")
    | {step: .[0], reviewer: $names[.[0]], file: .[1], line: (.[2] | tonumber)})')
[ "$(jq length <<< "${steps5}")" -eq 19 ] || die "expected 19 findings"
payload5=$(jq -nc --argjson s "${steps5}" '{v: 1, overall_approved: false, summary: "19", scope: "full", since: "",
  reviewed_by: "all", answered_findings: [],
  blocking_findings: [$s[] | {reviewer, file, line, severity: "warning", message: "\(.reviewer) finding at \(.file):\(.line)"}]}')
body5=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload5")")
jq -nc --arg c "$a5" --arg b "$body5" --arg bot "$BOT" \
  '[{id: 55, user: {login: $bot, type: "Bot"}, author_association: "NONE", state: "CHANGES_REQUESTED",
     commit_id: $c, body: $b, submitted_at: "2026-01-02T00:00:00Z", html_url: "https://example/r/55"}]' > "$stub/reviews.json"

# Reply-check: three Test Coverage findings open with no quote or one that isn't at HEAD, the
# queue's open with a line that is at HEAD, the Security one open, the rest fixed or unverified.
check5=$(jq -c '{answered: [], summary: "s", previous: map(
  {reviewer: .step, file, line, reason: "r"} + (
    if .step == "review-test-coverage" and .file == "src/runner.rs" then
      {status: "open", reason: "the runner_tests.rs content that could hold one is not shown"}
    elif .step == "review-test-coverage" and .file == "src/api.rs" then
      {status: "open", quote: "fn api_has_no_test() {}"}
    elif .step == "review-test-coverage" and .file == "scripts/verify.sh" then
      {status: "open", quote: "verify_merge_fails_open", quote_file: "tests/test-verify-and-merge.sh"}
    elif .step == "review-test-coverage" and .file == "src/queue.rs" then
      {status: "open", quote: "fn queue_retry() { unchecked_retry(); }"}
    elif .step == "review-security" and .file == "src/auth.rs" then {status: "open"}
    elif .step == "review-doc-accuracy" then {status: "unverified"}
    else {status: "fixed"} end))}' <<< "${steps5}")
ALL5="review-test-coverage review-architecture review-error-handling review-dry-abstraction review-performance review-security review-doc-accuracy"

# round5 REVIEWERS [ENV=VAL...] — fetch-previous-round at B, then the aggregate with check5 and
# each of REVIEWERS (space-separated steps) running this round and approving.
round5() {
  local revs="$1" r entries prev5
  shift
  run_script fetch-previous-round.sh "${ENVV[@]}" "$@"
  assert_exit 0
  prev5=$(flow_output | jq -c .)
  PREV5="${prev5}"
  entries=("$(ctx fetch-previous-round "${prev5}")" "$(ctx fetch-pr-replies "${none_replies}")" "$(ctx review-reply-check "${check5}")")
  for r in ${revs}; do entries+=("$(ctx "$r" "${approve}")"); done
  PC=$(printf '%s\n' "${entries[@]}" | jq -cs '.')
  run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
  assert_exit 0
}
is_blocking() { # FILE LINE
  jq -e --arg f "$1" --argjson l "$2" 'any(.blocking_findings[]; .file == $f and .line == $l)' <<< "$(flow_output)" >/dev/null
}

case_begin "the #3862 round: unquoted Test Coverage opens with cut evidence are possibly fixed, not blocking"
round5 "${ALL5}"
jq -e '.previous_blocking | length == 19 and ([.[] | select(.reviewer == "Test Coverage")] | all(.evidence_complete == false))' \
  <<< "${PREV5}" >/dev/null || fail "the Test Coverage findings' evidence should be incomplete"
assert_no_marker approved
assert_jq '(.blocking_findings | length) == 2'
is_blocking src/queue.rs 10 || fail "the open finding quoted at HEAD should block"
is_blocking src/auth.rs 10 || fail "the open Security finding should block"
for f in src/runner.rs src/api.rs scripts/verify.sh; do
  jq -e --arg f "$f" 'any(.unverified_findings[]; .file == $f and .line == 10 and .reviewer == "Test Coverage"
    and (.reason | startswith("Reply check said open, but its evidence was cut off")))' <<< "$(flow_output)" >/dev/null \
    || fail "$f:10 should be listed as possibly fixed"
  ! is_blocking "$f" 10 || fail "$f:10 should not block"
done
assert_jq '[.unverified_findings[] | select(.reviewer == "Test Coverage")] | length == 3'
assert_jq 'any(.unverified_findings[]; .reviewer == "Doc Accuracy")'

case_begin "the #3862 round with every evidence item complete: the unquoted open blocks"
round5 "${ALL5}" PREV_ROUND_MAX_RELATED_DIFF_CHARS=1000000 PREV_ROUND_MAX_TOTAL_EVIDENCE_CHARS=10000000 PREV_ROUND_MAX_OTHER_FILES_CHARS=100000
jq -e '.previous_blocking | all(.evidence_complete == true)' <<< "${PREV5}" >/dev/null \
  || fail "the evidence should be complete with raised caps"
assert_no_marker approved
is_blocking src/runner.rs 10 || fail "an unquoted open with complete evidence should block"
assert_jq '[.unverified_findings[] | select(.reviewer == "Test Coverage")] | length == 0'

case_begin "the #3862 round when Test Coverage didn't run: its open findings block"
round5 "${ALL5/review-test-coverage /}"
assert_no_marker approved
for f in src/runner.rs src/api.rs scripts/verify.sh; do
  is_blocking "$f" 10 || fail "$f:10 should block when Test Coverage didn't run"
done

# --- the reviewer that raised a finding rules on it (#4689) ---
# The downstream round 3: the gate answer asked for one isRefused per enum behind the protocol, the
# fix did that, and reply-check still called the finding open, quoting a line that is at HEAD.
repo6=$(scratch_repo)
enum_file="Sources/Kit/RecheckOutcome.swift"
commit_file "$repo6" "$enum_file" $'enum RecheckOutcome {\n  public var isRefused: Bool { true }\n}' "A"
a6=$(git -C "$repo6" rev-parse HEAD)
commit_file "$repo6" "$enum_file" $'enum RecheckOutcome: Refusable {\n  public var isRefused: Bool { true }\n}' "B: a shared protocol"
cd "$repo6" || die "cd failed"
bd6=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$(jq -nc --arg f "$enum_file" '{v: 1,
  overall_approved: false, summary: "1", scope: "full", since: "", reviewed_by: "DRY Abstraction", answered_findings: [],
  blocking_findings: [{reviewer: "DRY Abstraction", file: $f, line: 2, severity: "warning", message: "drop the two per-enum copies"}]}')")")
jq -nc --arg c "$a6" --arg b "$bd6" --arg bot "$BOT" \
  '[{id: 55, user: {login: $bot, type: "Bot"}, author_association: "NONE", state: "CHANGES_REQUESTED",
     commit_id: $c, body: $b, submitted_at: "2026-01-02T00:00:00Z", html_url: "https://example/r/55"}]' > "$stub/reviews.json"

case_begin "feedback given at a rejected review gate is next to the finding in the reviewers' and reply-check's input (#4689)"
answer="One isRefused per enum behind the protocol; the enums' cases differ."
gate_contexts=$(jq -cn '[
  {step: "review-aggregator", iteration: 0, context: "", markers: ["has_blocking_findings"], structured_output: null},
  {step: "review-stop", iteration: 0, context: "", markers: ["stop_for_review"], structured_output: null},
  {step: "stop-gate-rejected", iteration: 0, context: "", markers: ["stop_gate_rejected"], structured_output: null}]')
run_script needs-triage.sh PRIOR_CONTEXTS="$gate_contexts" GATE_FEEDBACK="$answer"
assert_exit 0
assert_marker needs_triage
feedback=$(flow_output | jq -r '.review_gate_feedback')
run_script fetch-previous-round.sh "${ENVV[@]}" GATE_FEEDBACK="$feedback"
assert_exit 0
prev6=$(flow_output | jq -c .)
assert_eq "$answer" "$(jq -r '.previous_blocking[0].gate_feedback' <<< "$prev6")" "reply-check's input"
assert_eq "  - A person's answer at the review gate: $answer" \
  "$(jq -r '.previous_round' <<< "$prev6" | grep -A1 -F "${enum_file}:2 — " | sed -n 2p)" "the reviewers' input, under the finding"
# The workflows hand it on: iterate-pr to both review-pr calls, review-pr to the step.
wf="$SCRIPTS/../workflows"
assert_eq 2 "$(grep -cE '^ *review_gate_feedback = "\{\{review_gate_feedback\}\}"$' "$wf/iterate-pr.wf")" "review-pr calls in iterate-pr that pass the feedback"
assert_eq 2 "$(grep -cE '^ *call workflow review-pr ' "$wf/iterate-pr.wf")" "review-pr calls in iterate-pr"
grep -E '^ *review_gate_feedback default = ""$' "$wf/review-pr.wf" >/dev/null || fail "review-pr.wf doesn't declare review_gate_feedback"
awk '/script fetch-previous-round \{/ { on = 1 } on { print } on && /^  }/ { exit }' "$wf/review-pr.wf" \
  | grep -E 'GATE_FEEDBACK += "\{\{review_gate_feedback\}\}"' >/dev/null \
  || fail "review-pr.wf doesn't pass GATE_FEEDBACK to fetch-previous-round"

# ruled_round REVIEWER_OUTPUT — the aggregate with DRY Abstraction's output and reply-check's open.
check6=$(jq -cn --arg f "$enum_file" '{answered: [], summary: "s", previous: [{reviewer: "review-dry-abstraction", file: $f, line: 2,
  status: "open", reason: "the per-enum copies are still there", quote: "public var isRefused: Bool {"}]}')
ruled_round() {
  PC=$(printf '%s\n' "$(ctx fetch-previous-round "$prev6")" "$(ctx fetch-pr-replies "$none_replies")" "$(ctx review-reply-check "$check6")" \
    "$(ctx review-architecture "$approve")" "$(ctx review-dry-abstraction "$1")" | jq -cs '.')
  run_script aggregate-reviews.sh PRIOR_CONTEXTS="${PC}"
  assert_exit 0
}
ruling6() { # APPROVED STATUS REASON
  jq -cn --argjson ap "$1" --arg st "$2" --arg why "$3" --arg f "$enum_file" \
    '{approved: $ap, findings: [], previous: [{file: $f, line: 2, status: $st, reason: $why}], summary: "s"}'
}

case_begin "the reviewer rules resolved, reply-check open with a quote at HEAD: settled with the reviewer's reason (#4689)"
ruled_round "$(ruling6 true resolved "the enums' cases differ, so one per enum stays")"
assert_marker approved
assert_jq '(.blocking_findings | length) == 0 and (.resolved_findings | length) == 1'
assert_eq "- **Resolved:** \`${enum_file}:2\` (DRY Abstraction) — the reviewer: the enums' cases differ, so one per enum stays" \
  "$(since_review_entry "$(jq -c '.previous_blocking[0]' <<< "$prev6")" "$(flow_output)" "$a6")" "listed as resolved"

case_begin "the reviewer rules open and lists no finding: one blocking finding with its reason (#4689)"
ruled_round "$(ruling6 false open "the third copy is left")"
assert_no_marker approved
assert_jq '(.blocking_findings | length) == 1 and (.blocking_findings[0].message | contains("the reviewer says it is still there: the third copy is left. "))'

case_begin "the reviewer gives no ruling: reply-check's open with a quote at HEAD blocks (#4689)"
ruled_round "$approve"
assert_no_marker approved
assert_jq '(.blocking_findings | length) == 1 and (has("resolved_findings") | not)'

finish

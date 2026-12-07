#!/usr/bin/env bash
# A standalone review-pr round blocks, then iterate-pr follows on the same head with no reply:
# the aggregate must not approve (#3587, runkon#217). Runs the real scripts in sequence against
# one stub gh and a scratch repo, through both ways iterate-pr can follow a standalone review
# on an unchanged head: a forced / pushback re-review (the full swarm runs, and every reviewer
# may skip the earlier finding), and the reuse path (the earlier review is handed on).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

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
grep -q 'blocking_findings: (.blocking_findings // \[\])' "$SCRIPTS/submit-review.sh" \
  || fail "submit-review.sh no longer embeds blocking_findings verbatim in its payload"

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

finish

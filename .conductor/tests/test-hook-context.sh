#!/usr/bin/env bash
# hook-context.sh (#3620): the caller values a non-review hook receives. Every hook_*
# field is always present as a string, "" when unknown, and gh never fails the step.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

URL="https://github.com/o/r/pull/7"

# Stub gh, driven by files in $GH_STUB_DIR:
#   calls      every call, one line each
#   view.fail  makes `gh pr view` fail
STUB_ROOT=$(scratch_dir)
mkdir -p "$STUB_ROOT/bin"
cat > "$STUB_ROOT/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="$GH_STUB_DIR"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "pr view")
    if [ -e "$d/view.fail" ]; then
      echo "gh stub: no pull requests found" >&2
      exit 1
    fi
    case "$*" in
      *"--json number,url"*) echo '{"number":7,"url":"https://github.com/o/r/pull/7"}' ;;
      *"--json url"*) echo "https://github.com/o/r/pull/7" ;;
      *) echo "gh stub: unexpected pr view" >&2; exit 1 ;;
    esac
    ;;
  *)
    echo "gh stub: unexpected call: $*" >&2
    exit 1
    ;;
esac
STUB
chmod +x "$STUB_ROOT/bin/gh"

REPO=$(scratch_repo)
commit_file "$REPO" a.txt a "init"
HEAD_SHA=$(git -C "$REPO" rev-parse HEAD)
cd "$REPO" || die "cd failed"

new_stub() {
  stub=$(scratch_dir)
  : > "$stub/calls"
}

run_hc() { # [ENV=VAL...]
  run_script hook-context.sh PATH="$STUB_ROOT/bin:$PATH" GH_STUB_DIR="$stub" "$@"
}

has_call() { grep -q -- "$1" "$stub/calls" 2>/dev/null; }

# entry STEP [STRUCTURED_OUTPUT_JSON] [MARKERS_JSON] — structured_output is a JSON string,
# as the engine serializes it; omitted when empty. MARKERS_JSON defaults to [].
entry() {
  jq -nc --arg step "$1" --arg so "${2:-}" --argjson m "${3:-[]}" \
    '{step:$step, iteration:0, context:"x", markers:$m} + (if $so == "" then {} else {structured_output:$so} end)'
}
contexts() { printf '%s\n' "$@" | jq -sc .; }

VERIFY_PASS='{"passed":true,"checks":[{"name":"build","status":"pass","summary":""}],"failures":[],"failure_count":0}'
VERIFY_FAIL='{"passed":false,"checks":[{"name":"test","status":"fail","summary":"3 failed"}],"failures":[],"failure_count":3}'
AGG_OK='{"overall_approved":true,"blocking_findings":[],"summary":"Looks good."}'
AGG_CR='{"overall_approved":false,"blocking_findings":[{"file":"a"},{"file":"b"}],"summary":"Two blocking findings."}'

ALL_KEYS='["hook_pr_number","hook_pr_url","hook_head_sha","hook_verify_result","hook_verify_failures","hook_verify_runs","hook_review_verdict","hook_review_rounds","hook_review_blocking","hook_review_summary","hook_pr_created"]'
assert_all_strings() {
  assert_jq ". as \$o | $ALL_KEYS | all(. as \$k | \$o | has(\$k) and (.[\$k] | type) == \"string\")"
}

case_begin "verify passed first time and an approved review"
new_stub
CTX=$(contexts "$(entry verify "$VERIFY_PASS")" "$(entry verify)" "$(entry review-aggregator "$AGG_OK")" "$(entry review-pr)")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_no_markers
assert_all_strings
assert_jq '.hook_verify_result == "passed" and .hook_verify_runs == "1" and .hook_verify_failures == "0"'
assert_jq '.hook_review_verdict == "approved" and .hook_review_rounds == "1" and .hook_review_blocking == "0"'
assert_jq '.hook_review_summary == "Looks good."'
assert_jq '.hook_pr_number == "7"'
assert_jq ".hook_pr_url == \"$URL\""
assert_jq ".hook_head_sha == \"$HEAD_SHA\""
[ ! -s "$stub/calls" ] || fail "gh was called: $(cat "$stub/calls")"

case_begin "a verify fix loop counts only entries with structured output"
new_stub
CTX=$(contexts "$(entry verify "$VERIFY_FAIL")" "$(entry fix-verify)" "$(entry verify "$VERIFY_PASS")" "$(entry verify)")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_verify_runs == "2" and .hook_verify_result == "passed" and .hook_verify_failures == "0"'
assert_jq '.hook_review_verdict == "" and .hook_review_rounds == ""'

case_begin "a failing verify reports its failure count"
new_stub
CTX=$(contexts "$(entry verify "$VERIFY_FAIL")")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_verify_result == "failed" and .hook_verify_failures == "3" and .hook_verify_runs == "1"'

case_begin "changes requested after an earlier approved round"
new_stub
CTX=$(contexts "$(entry review-aggregator "$AGG_OK")" "$(entry review-aggregator "$AGG_CR")")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_review_verdict == "changes_requested" and .hook_review_blocking == "2" and .hook_review_rounds == "2"'
assert_jq '.hook_review_summary == "Two blocking findings."'

case_begin "no verify and no review: every field present and empty"
new_stub
run_hc 'PRIOR_CONTEXTS=[]' PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_all_strings
assert_jq '[.hook_verify_result, .hook_verify_failures, .hook_verify_runs, .hook_review_verdict, .hook_review_rounds, .hook_review_blocking, .hook_review_summary, .hook_pr_created] | all(. == "")'

case_begin "literal placeholders and a failing gh leave the PR fields empty"
new_stub
touch "$stub/view.fail"
run_hc 'PRIOR_CONTEXTS={{prior_contexts}}' 'PR_NUMBER={{pr_number}}' 'PR_URL={{pr_url}}'
assert_exit 0
assert_all_strings
assert_jq '.hook_pr_number == "" and .hook_pr_url == ""'
has_call "pr view" || fail "gh pr view was not called"

case_begin "no PR values resolve the PR with gh"
new_stub
run_hc 'PRIOR_CONTEXTS=[]' 'PR_NUMBER={{pr_number}}' 'PR_URL={{pr_url}}'
assert_exit 0
assert_jq ".hook_pr_number == \"7\" and .hook_pr_url == \"$URL\""

case_begin "a PR URL with a literal number: the number comes from the URL, no gh call"
new_stub
run_hc 'PRIOR_CONTEXTS=[]' 'PR_NUMBER={{pr_number}}' "PR_URL=$URL"
assert_exit 0
assert_jq ".hook_pr_number == \"7\" and .hook_pr_url == \"$URL\""
[ ! -s "$stub/calls" ] || fail "gh was called: $(cat "$stub/calls")"

case_begin "a PR number without a URL looks the URL up, tolerating a gh failure"
new_stub
touch "$stub/view.fail"
run_hc 'PRIOR_CONTEXTS=[]' PR_NUMBER=7
assert_exit 0
assert_jq '.hook_pr_number == "7" and .hook_pr_url == ""'
has_call "pr view 7" || fail "gh pr view 7 was not called"

case_begin "malformed PRIOR_CONTEXTS gives empty fields"
new_stub
run_hc 'PRIOR_CONTEXTS=not json' PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_all_strings
assert_jq '.hook_verify_result == "" and .hook_review_verdict == ""'

case_begin "structured_output given as an object is parsed too"
new_stub
CTX=$(jq -nc --argjson v "$VERIFY_FAIL" --argjson r "$AGG_CR" \
  '[{step:"verify", structured_output:$v}, {step:"review-aggregator", structured_output:$r}]')
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_verify_result == "failed" and .hook_review_verdict == "changes_requested"'

case_begin "push-and-pr with the pr_created marker: pr_created is true"
new_stub
CTX=$(contexts "$(entry push-and-pr "" '["pr_created"]')")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_all_strings
assert_jq '.hook_pr_created == "true"'
assert_context_contains "(created)"

case_begin "push-and-pr without the marker (PR already open): pr_created is false"
new_stub
CTX=$(contexts "$(entry push-and-pr)")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_pr_created == "false"'

case_begin "push-and-pr with no_changes: pr_created is false"
new_stub
CTX=$(contexts "$(entry push-and-pr "" '["no_changes"]')")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_pr_created == "false"'

case_begin "no push-and-pr step: pr_created is empty"
new_stub
CTX=$(contexts "$(entry verify "$VERIFY_PASS")" "$(entry other "" '["pr_created"]')")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_pr_created == ""'

case_begin "two push-and-pr entries: the last one wins"
new_stub
CTX=$(contexts "$(entry push-and-pr "" '["pr_created"]')" "$(entry push-and-pr)")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_pr_created == "false"'
CTX=$(contexts "$(entry push-and-pr)" "$(entry push-and-pr "" '["pr_created"]')")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_pr_created == "true"'

case_begin "push-and-pr with non-array markers: pr_created is false"
new_stub
CTX=$(jq -nc '[{step:"push-and-pr", markers:"pr_created"}]')
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_all_strings
assert_jq '.hook_pr_created == "false"'

case_begin "jq fails: exit 0, all eleven hook_* keys empty, and a stderr message"
new_stub
mkdir -p "$stub/bin"
printf '#!/usr/bin/env bash\necho "jq: shim failure" >&2\nexit 1\n' > "$stub/bin/jq"
chmod +x "$stub/bin/jq"
# The test's own assertions need the real jq, so the shim is on PATH for the script only.
run_script hook-context.sh PATH="$stub/bin:$STUB_ROOT/bin:$PATH" GH_STUB_DIR="$stub" 'PRIOR_CONTEXTS=[]' PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_stderr_contains "jq failed"
assert_all_strings
assert_jq '([.hook_pr_number,.hook_pr_url,.hook_head_sha,.hook_verify_result,.hook_verify_failures,.hook_verify_runs,.hook_review_verdict,.hook_review_rounds,.hook_review_blocking,.hook_review_summary,.hook_pr_created] | length == 11 and all(. == ""))'

finish

#!/usr/bin/env bash
# hook-context.sh (#3620): the caller values a non-review hook receives. Every hook_*
# field is always present as a string, "" when unknown, and gh never fails the step.
#
# Since #3707 the values come from `conductor pipeline hook-context` (conductor-core's
# pipeline::hook_context), tested in Rust, including every case this file had before, byte for
# byte against the jq output they recorded
# (conductor-core/src/pipeline/hook_context/testdata/hook_context_golden.jsonl). What stays
# here is the wrapper: the PR number and URL (gh) and head SHA (git) it resolves, one #3681
# case end to end, and the all-empty fallback when the command can't run. run.sh exports a
# real conductor as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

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

# hc_entry VERDICT ROUNDS BLOCKING SUMMARY — a hook-context entry as the engine stores it
# (structured_output a JSON string with the hook_review_* keys, among others).
hc_entry() {
  entry hook-context "$(jq -nc --arg v "$1" --arg r "$2" --arg b "$3" --arg s "$4" \
    '{hook_pr_number:"7", hook_verify_result:"", hook_review_verdict:$v, hook_review_rounds:$r,
      hook_review_blocking:$b, hook_review_summary:$s}')"
}

# #3681: ticket-to-pr calls iterate-pr, which calls review-pr. The engine passes only
# iterate-pr's own steps up to ticket-to-pr, then the `iterate-pr` summary entry.
case_begin "a review inside a called iterate-pr reaches the caller"
new_stub
CTX=$(contexts "$(entry verify "$VERIFY_PASS")" "$(entry verify)" \
  "$(hc_entry "" "" "" "")" \
  "$(entry push-and-pr "" '["pr_created"]')" \
  "$(hc_entry "" "" "" "")" \
  "$(hc_entry changes_requested 1 2 "Two blocking findings.")" \
  "$(hc_entry approved 2 0 "Looks good.")" \
  "$(entry iterate-pr)")
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_all_strings
assert_jq '.hook_review_verdict == "approved" and .hook_review_rounds == "2" and .hook_review_blocking == "0"'
assert_jq '.hook_review_summary == "Looks good."'
assert_jq '.hook_verify_result == "passed" and .hook_verify_runs == "1" and .hook_pr_created == "true"'
assert_context_contains "review approved"

EMPTY_KEYS='([.hook_pr_number,.hook_pr_url,.hook_head_sha,.hook_verify_result,.hook_verify_failures,.hook_verify_runs,.hook_review_verdict,.hook_review_rounds,.hook_review_blocking,.hook_review_summary,.hook_pr_created] | length == 11 and all(. == ""))'

case_begin "a conductor without pipeline hook-context: exit 0, all eleven hook_* keys empty, and a stderr message"
new_stub
printf '#!/usr/bin/env bash\necho "error: unrecognized subcommand '"'"'hook-context'"'"'" >&2\nexit 2\n' > "$stub/old-conductor"
chmod +x "$stub/old-conductor"
run_hc 'PRIOR_CONTEXTS=[]' PR_NUMBER=7 "PR_URL=$URL" VERIFY_CONFIG_CONDUCTOR="$stub/old-conductor"
assert_exit 0
assert_stderr_contains "has no \`pipeline hook-context\`"
assert_all_strings
assert_jq "$EMPTY_KEYS"
assert_context_contains "unavailable"

case_begin "no conductor at all: exit 0 with empty values"
new_stub
run_hc 'PRIOR_CONTEXTS=[]' PR_NUMBER=7 "PR_URL=$URL" VERIFY_CONFIG_CONDUCTOR=/nonexistent/conductor
assert_exit 0
assert_stderr_contains "passing empty hook values"
assert_jq "$EMPTY_KEYS"

case_begin "an unreadable value: exit 0 with empty values"
new_stub
CTX=$(jq -nc '[{step:"verify", structured_output:{passed:true, checks:"all"}}]')
run_hc "PRIOR_CONTEXTS=$CTX" PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_all_strings
assert_jq "$EMPTY_KEYS"

# #4413: a history too large for the environment arrives as PRIOR_CONTEXTS_FILE, which the
# command reads itself; nothing gets it as an argument or in the environment.
case_begin "a history of 300,000 bytes in PRIOR_CONTEXTS_FILE gives the same values as in PRIOR_CONTEXTS"
new_stub
CTX=$(contexts "$(entry verify "$VERIFY_PASS")" "$(entry verify)" "$(entry review-aggregator "$AGG_OK")" "$(entry review-pr)")
BIG_RESET=': > "$stub/calls"' BIG_SNAPSHOT='cat "$stub/calls"' big_compare "$CTX" run_hc PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_jq '.hook_verify_result == "passed" and .hook_review_verdict == "approved" and .hook_review_summary == "Looks good."'

case_begin "a PRIOR_CONTEXTS_FILE that can't be read: exit 0 with empty values, and stderr names the file"
new_stub
run_with_prior_file "$stub/missing.json" "$(big_exec_guard)" run_hc PR_NUMBER=7 "PR_URL=$URL"
assert_exit 0
assert_stderr_contains "$stub/missing.json"
assert_jq "$EMPTY_KEYS"

finish

#!/usr/bin/env bash
# review-scope.sh in review-pr mode (SCOPE set, #3627): explicit scopes pass through without gh,
# auto chooses from the last conductor review without reusing it, and an unknown scope fails.
# Without SCOPE it keeps the iterate-pr contract (no scope/since fields). review-pr mode also
# emits review_head, the commit the reviewers read (#3860).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The stub gh, driven by files in $GH_STUB_DIR:
#   reviews.json  one JSON array: the PR's reviews (`gh api --paginate .../reviews`, which the
#                 script reads with `--jq '.[]'`, so the stub prints one review per line)
#   calls         every call, one per line, so a case can check that gh was never called
# Any call it doesn't know fails loudly, so a test can't reach the network.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api --paginate") jq -c '.[]' "$d/reviews.json"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

b64() { printf '%s' "$1" | base64 | tr -d '\n'; }

# review COMMIT — a MEMBER's conductor review on COMMIT with a reusable data payload.
review() {
  local payload body
  payload=$(jq -nc '{v: 1, overall_approved: true, blocking_findings: [], summary: "s", scope: "full", since: ""}')
  body=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload")")
  jq -nc --arg commit "$1" --arg body "$body" \
    '{id: 55, user: {login: "alice", type: "User"}, author_association: "MEMBER", state: "COMMENTED",
      commit_id: $commit, body: $body, submitted_at: "2026-01-02T00:00:00Z"}'
}

# new_case — a scratch repo with two commits ($base, then $head) and a stub with no reviews.
new_case() {
  repo=$(scratch_repo)
  commit_file "$repo" README.md base init
  base=$(git -C "$repo" rev-parse HEAD)
  commit_file "$repo" README.md next second
  cd "$repo" || die "cd failed"
  head=$(git rev-parse HEAD)
  stub=$(scratch_dir)
  write_stub "$stub"
  echo "[]" > "$stub/reviews.json"
}

# reviewed_on COMMIT — the PR's only conductor review is on COMMIT.
reviewed_on() {
  echo "[$(review "$1")]" > "$stub/reviews.json"
}

run_scope() {
  run_script review-scope.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 "$@"
}

assert_no_gh_calls() {
  if [ -s "$stub/calls" ]; then
    fail "expected no gh calls, got: $(tr '\n' ';' < "$stub/calls")"
  fi
}

case_begin "SCOPE=full passes through without calling gh"
new_case
reviewed_on "$base"
run_scope SCOPE=full SINCE=
assert_exit 0
assert_no_markers
assert_jq '.scope == "full" and .since == "" and .review_scope == "full" and .review_since == "" and .reuse_review_id == ""'
assert_no_gh_calls

case_begin "SCOPE=incremental with a SINCE commit passes through without calling gh"
new_case
run_scope SCOPE=incremental SINCE="$base"
assert_exit 0
assert_jq '.scope == "incremental" and .review_scope == "incremental"'
assert_jq ".since == \"$base\" and .review_since == \"$base\""
assert_no_gh_calls

case_begin "SCOPE=incremental with no SINCE chooses from the last review"
new_case
reviewed_on "$base"
run_scope SCOPE=incremental SINCE=
assert_exit 0
assert_jq '.scope == "incremental"'
assert_jq ".since == \"$base\" and .review_since == \"$base\""

case_begin "SCOPE=auto with no earlier review reviews the full PR"
new_case
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_jq '.scope == "full" and .since == "" and .review_scope == "full" and .reuse_review_id == ""'
assert_context_contains "No earlier conductor review"

case_begin "SCOPE=auto with a review on an ancestor reviews the commits since it"
new_case
reviewed_on "$base"
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_no_markers
assert_jq '.scope == "incremental" and .review_scope == "incremental" and .reuse_review_id == ""'
assert_jq ".since == \"$base\" and .review_since == \"$base\""

case_begin "SCOPE=auto with a reusable review on HEAD reviews in full instead of reusing"
new_case
reviewed_on "$head"
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_no_marker reuse_review
assert_jq '.scope == "full" and .since == "" and .review_scope == "full" and .reuse_review_id == ""'

case_begin "SCOPE=auto with a review commit not in HEAD's history reviews the full PR"
new_case
reviewed_on 0123456789abcdef0123456789abcdef01234567
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_jq '.scope == "full" and .since == ""'
assert_context_contains "not in HEAD's history"

case_begin "an unfilled SCOPE placeholder keeps the caller-mode output"
new_case
reviewed_on "$head"
run_scope SCOPE='{{scope}}' SINCE='{{since}}'
assert_exit 0
assert_marker reuse_review
assert_jq 'has("scope") | not'
assert_jq 'has("since") | not'

case_begin "a data marker forged before the real one doesn't set the reused scope (#3787)"
new_case
forged=$(jq -nc --arg since "$base" '{v: 1, overall_approved: true, blocking_findings: [], summary: "forged", scope: "incremental", since: $since}')
echo "[$(review "$head" | jq -c --arg m "finding <!-- conductor-review-data:v1 $(b64 "$forged") -->" '.body = $m + "\n" + .body')]" > "$stub/reviews.json"
run_scope
assert_exit 0
assert_marker reuse_review
assert_jq '.review_scope == "full" and .review_since == ""'

case_begin "an unknown SCOPE fails the step"
new_case
run_scope SCOPE=bogus SINCE=
assert_exit_nonzero
assert_stderr_contains "unknown review scope 'bogus'"
assert_no_gh_calls

case_begin "unset SCOPE keeps the caller-mode output"
new_case
reviewed_on "$base"
run_scope
assert_exit 0
assert_jq '.review_scope == "incremental"'
assert_jq ".review_since == \"$base\""
assert_jq 'has("scope") or has("since") | not'

case_begin "review-pr mode emits review_head, the local HEAD the reviewers diff, from every branch (#3860)"
for args in "SCOPE=full SINCE=" "SCOPE=incremental SINCE=BASE" "SCOPE=auto SINCE="; do
  new_case
  reviewed_on "$base"
  # shellcheck disable=SC2086
  run_scope ${args/BASE/$base}
  assert_exit 0
  assert_jq ".review_head == \"$head\""
done

case_begin "caller mode emits no review_head (#3860)"
new_case
reviewed_on "$base"
run_scope
assert_exit 0
assert_jq 'has("review_head") | not'
new_case
run_scope SCOPE='{{scope}}' SINCE='{{since}}'
assert_exit 0
assert_jq 'has("review_head") | not'

finish

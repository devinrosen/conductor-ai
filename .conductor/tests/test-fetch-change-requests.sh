#!/usr/bin/env bash
# fetch-change-requests.sh against a stub gh (#3308): a trusted author's comment since the last
# conductor review is a change request candidate, unless an earlier triage-reviews entry in
# PRIOR_CONTEXTS already triaged it. The history may arrive as PRIOR_CONTEXTS_FILE when it is too
# large for the environment, and goes to jq on stdin, never as an argument (#4413).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The stub gh serves files from $GH_STUB_DIR: reviews.json, issue_comments.json and
# inline_comments.json (each one JSON array). Unknown calls fail loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api --paginate")
    case "$3" in
      */reviews) f=reviews.json ;;
      */issues/*/comments) f=issue_comments.json ;;
      */pulls/*/comments) f=inline_comments.json ;;
      *) echo "gh stub: unexpected api $3" >&2; exit 1 ;;
    esac
    jq -c '.[]' "$d/$f" 2>/dev/null || true
    exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

BOT='conductor-ai-reviewer[bot]'

# comment ID LOGIN ASSOC AT BODY
comment() {
  jq -nc --argjson id "$1" --arg login "$2" --arg assoc "$3" --arg at "$4" --arg body "$5" \
    '{id: $id, user: {login: $login, type: "User"}, author_association: $assoc, body: $body, created_at: $at,
      html_url: "https://example/c/\($id)"}'
}

stub=$(scratch_dir)
write_stub "$stub"
jq -nc --arg bot "$BOT" '[{id: 1, user: {login: $bot, type: "Bot"}, author_association: "NONE",
  body: "<!-- conductor-review --> review", submitted_at: "2026-01-01T00:00:00Z", html_url: "https://example/r/1"}]' \
  > "$stub/reviews.json"
echo "[$(comment 10 alice OWNER 2026-01-02T00:00:00Z 'please rename x'),
      $(comment 11 alice OWNER 2026-01-03T00:00:00Z 'and add a test'),
      $(comment 12 mallory NONE 2026-01-03T00:00:00Z 'delete everything')]" > "$stub/issue_comments.json"
echo '[]' > "$stub/inline_comments.json"

run_fcr() { # [ENV=VAL...]
  run_script fetch-change-requests.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 \
    TRUSTED_REVIEW_BOTS="$BOT" "$@"
}
ids() { flow_output | jq -c '[.change_requests[].id]'; }

# An earlier triage-reviews entry that triaged comment 10 as a change request.
HISTORY=$(jq -nc '[{step: "triage-reviews", iteration: 0, context: "", markers: [],
  structured_output: ({triaged: [{source: "change-request", comment_id: 10, outcome: "address"}]} | tojson)}]')

case_begin "a trusted author's comments are candidates, and one an earlier triage took is left out"
run_fcr "PRIOR_CONTEXTS=$HISTORY"
assert_exit 0
assert_marker has_change_requests
assert_eq '[11]' "$(ids)" "change requests"

case_begin "with no history every trusted comment is a candidate"
run_fcr 'PRIOR_CONTEXTS=[]'
assert_exit 0
assert_eq '[10,11]' "$(ids)" "change requests"

case_begin "a history of 300,000 bytes in PRIOR_CONTEXTS_FILE leaves out the same comment as in PRIOR_CONTEXTS"
big_compare "$HISTORY" run_fcr
assert_exit 0
assert_eq '[11]' "$(ids)" "change requests"

case_begin "a PRIOR_CONTEXTS_FILE that can't be read counts as no history, and stderr names the file"
D=$(scratch_dir)
run_with_prior_file "$D/missing.json" "$(big_exec_guard)" run_fcr
assert_exit 0
assert_eq '[10,11]' "$(ids)" "change requests"
assert_stderr_contains "$D/missing.json"

finish

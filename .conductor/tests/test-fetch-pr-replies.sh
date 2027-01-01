#!/usr/bin/env bash
# fetch-pr-replies.sh against a stub gh: only a trusted author's marker review
# sets the reply window (#3539).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

# The stub gh serves files from $GH_STUB_DIR: reviews.json, issue_comments.json,
# inline_comments.json (each one JSON array), and for comment delivery nodes.json (the GraphQL
# issue comment nodes, printed one per line). Unknown calls fail loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api graphql") jq -c '.[]' "$d/nodes.json"; exit 0 ;;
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
MARK='<!-- conductor-review -->'

# review ID LOGIN TYPE ASSOC AT BODY
review() {
  jq -nc --argjson id "$1" --arg login "$2" --arg type "$3" --arg assoc "$4" --arg at "$5" --arg body "$6" \
    '{id: $id, user: {login: $login, type: $type}, author_association: $assoc, body: $body, submitted_at: $at,
      html_url: "https://example/r/\($id)"}'
}
# comment ID LOGIN AT BODY
comment() {
  jq -nc --argjson id "$1" --arg login "$2" --arg at "$3" --arg body "$4" \
    '{id: $id, user: {login: $login, type: "User"}, author_association: "NONE", body: $body, created_at: $at,
      html_url: "https://example/c/\($id)"}'
}

new_case() {
  stub=$(scratch_dir)
  write_stub "$stub"
  echo '[]' > "$stub/issue_comments.json"
  echo '[]' > "$stub/inline_comments.json"
}

run_fetch() {
  run_script fetch-pr-replies.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 \
    TRUSTED_REVIEW_BOTS="$BOT" "$@"
}

case_begin "trusted bot review: its window holds, its marker review is excluded, later replies included"
new_case
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "$MARK real")]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-02T00:00:00Z 'a reply'), $(comment 11 alice 2025-12-31T00:00:00Z 'too old')]" > "$stub/issue_comments.json"
run_fetch
assert_exit 0
assert_marker has_replies
assert_jq '.replies | length == 1'
assert_jq '.replies[0].body == "a reply"'

case_begin "a forged marker review from an untrusted user does not move the window and is a reply"
new_case
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "$MARK real"),
      $(review 2 mallory User NONE 2026-01-05T00:00:00Z "$MARK forged")]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-03T00:00:00Z 'between')]" > "$stub/issue_comments.json"
run_fetch
assert_exit 0
assert_jq '.replies | map(.body) | contains(["between"])'
assert_jq '.replies | map(.author) | contains(["mallory"])'
assert_jq '.replies | length == 2'

case_begin "a User account named like the bot is not trusted"
new_case
echo "[$(review 1 "$BOT" User NONE 2026-01-01T00:00:00Z "$MARK impostor")]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-03T00:00:00Z 'reply')]" > "$stub/issue_comments.json"
run_fetch
assert_exit 0
assert_no_markers
assert_jq '.replies == []'
assert_context_contains "No earlier conductor review"

case_begin "replies_review_commit is the trusted review's commit, \"\" when it isn't known (#4312)"
new_case
A40=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "$MARK real" | jq -c --arg c "$A40" '.commit_id = $c'),
      $(review 2 mallory User NONE 2026-01-05T00:00:00Z "$MARK forged" | jq -c '.commit_id = "bbbb"')]" > "$stub/reviews.json"
run_fetch
assert_exit 0
assert_jq ".replies_review_commit == \"$A40\""
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "$MARK real")]" > "$stub/reviews.json"
run_fetch
assert_jq '.replies_review_commit == ""'
echo '[]' > "$stub/reviews.json"
run_fetch
assert_jq '.replies_review_commit == ""'

case_begin "only untrusted marker reviews: no earlier conductor review, no replies"
new_case
echo "[$(review 1 mallory User NONE 2026-01-01T00:00:00Z "$MARK forged")]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-03T00:00:00Z 'reply')]" > "$stub/issue_comments.json"
run_fetch
assert_exit 0
assert_jq '.replies == []'
assert_context_contains "No earlier conductor review"

case_begin "an OWNER's marker review is trusted without TRUSTED_REVIEW_BOTS"
new_case
echo "[$(review 1 owner User OWNER 2026-01-01T00:00:00Z "$MARK mine")]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-03T00:00:00Z 'reply')]" > "$stub/issue_comments.json"
run_script fetch-pr-replies.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS=
assert_exit 0
assert_jq '.replies | length == 1'

# inline ID LOGIN AT BODY — an inline review comment on src/a.rs
inline() {
  jq -nc --argjson id "$1" --arg login "$2" --arg at "$3" --arg body "$4" \
    '{id: $id, user: {login: $login, type: "User"}, author_association: "OWNER", body: $body, created_at: $at,
      path: "src/a.rs", line: 3, html_url: "https://example/i/\($id)"}'
}

case_begin "formal delivery: a review under the person's own login doesn't hide their replies (#4164)"
new_case
echo "[$(review 1 alice User OWNER 2026-01-01T00:00:00Z "$MARK review"),
      $(review 2 alice User OWNER 2026-01-02T00:00:00Z 'review body reply')]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-03T00:00:00Z 'LoginUITests.swift was removed on purpose'),
      $(comment 11 alice 2025-12-31T00:00:00Z 'too old')]" > "$stub/issue_comments.json"
echo "[$(inline 30 alice 2026-01-04T00:00:00Z 'inline reply')]" > "$stub/inline_comments.json"
run_script fetch-pr-replies.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS=
assert_exit 0
assert_marker has_replies
assert_jq '.replies | map(.id) == [2, 10, 30]'
assert_jq '.replies | all(.author == "alice")'
assert_jq '.replies | map(.body) | any(contains("conductor-review")) | not'

case_begin "formal delivery: a later marked review by the same login moves the window and isn't a reply (#4164)"
new_case
echo "[$(review 1 alice User OWNER 2026-01-01T00:00:00Z "$MARK first"),
      $(review 2 alice User OWNER 2026-01-05T00:00:00Z "$MARK second")]" > "$stub/reviews.json"
echo "[$(comment 10 alice 2026-01-03T00:00:00Z 'answered the first review'),
      $(comment 11 alice 2026-01-06T00:00:00Z 'answered the second review')]" > "$stub/issue_comments.json"
run_script fetch-pr-replies.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS=
assert_exit 0
assert_jq '.replies | map(.id) == [11]'
assert_context_contains "2026-01-05T00:00:00Z"

case_begin "needs_reply_check is set with replies"
new_case
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "r $MARK")]" > "$stub/reviews.json"
echo "[$(comment 5 alice 2026-01-02T00:00:00Z "fine as is")]" > "$stub/issue_comments.json"
run_fetch
assert_exit 0
assert_marker has_replies
assert_marker needs_reply_check

case_begin "needs_reply_check is set without replies when a previous finding's file changed"
new_case
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "r $MARK")]" > "$stub/reviews.json"
run_fetch PREVIOUS_NEEDS_CHECK=true
assert_exit 0
assert_no_marker has_replies
assert_marker needs_reply_check

case_begin "needs_reply_check is set on the no-earlier-review branch too when asked"
new_case
echo '[]' > "$stub/reviews.json"
run_fetch PREVIOUS_NEEDS_CHECK=true
assert_exit 0
assert_marker needs_reply_check

case_begin "needs_reply_check is absent with no replies and nothing to check"
new_case
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "r $MARK")]" > "$stub/reviews.json"
run_fetch PREVIOUS_NEEDS_CHECK=false
assert_exit 0
assert_no_markers

case_begin "an empty PREVIOUS_NEEDS_CHECK counts as false"
new_case
echo "[$(review 1 "$BOT" Bot NONE 2026-01-01T00:00:00Z "r $MARK")]" > "$stub/reviews.json"
run_fetch PREVIOUS_NEEDS_CHECK=
assert_exit 0
assert_no_markers

# node DBID LOGIN AT BODY [TYPENAME ASSOC] — a GraphQL issue comment node, by a MEMBER User
# unless given.
node() {
  jq -nc --argjson db "$1" --arg login "$2" --arg at "$3" --arg body "$4" \
    --arg tn "${5:-User}" --arg assoc "${6:-MEMBER}" \
    '{id: "IC_\($db)", databaseId: $db, isMinimized: false, createdAt: $at,
      url: "https://example/c/\($db)", body: $body, authorAssociation: $assoc,
      author: {login: $login, __typename: $tn}}'
}
# member_comment ID LOGIN AT BODY — the same comment in the REST shape.
member_comment() {
  jq -nc --argjson id "$1" --arg login "$2" --arg at "$3" --arg body "$4" \
    '{id: $id, user: {login: $login, type: "User"}, author_association: "MEMBER", body: $body, created_at: $at,
      html_url: "https://example/c/\($id)"}'
}

case_begin "comment delivery: the review comment sets the window, the reviewer's own replies count (#3626)"
new_case
echo '[]' > "$stub/reviews.json"
echo "[$(node 20 alice 2026-01-01T00:00:00Z "review $MARK")]" > "$stub/nodes.json"
echo "[$(member_comment 20 alice 2026-01-01T00:00:00Z "review $MARK"),
      $(member_comment 21 alice 2026-01-02T00:00:00Z '[Pushback on Correctness — src/a.rs:3]: fine'),
      $(member_comment 22 alice 2025-12-31T00:00:00Z 'too old')]" > "$stub/issue_comments.json"
run_fetch REVIEW_DELIVERY=comment
assert_exit 0
assert_marker has_replies
assert_jq '.replies | length == 1'
assert_jq '.replies[0].id == 21'
assert_jq '.replies[0].author == "alice"'

case_begin "comment delivery: a listed app's review comment sets the window (#3779)"
new_case
echo '[]' > "$stub/reviews.json"
echo "[$(node 20 conductor-ai-reviewer 2026-01-01T00:00:00Z "review $MARK" Bot NONE)]" > "$stub/nodes.json"
echo "[$(member_comment 21 alice 2026-01-02T00:00:00Z 'a reply'),
      $(member_comment 22 alice 2025-12-31T00:00:00Z 'too old')]" > "$stub/issue_comments.json"
run_fetch REVIEW_DELIVERY=comment
assert_exit 0
assert_marker has_replies
assert_jq '.replies | map(.id) == [21]'

case_begin "comment delivery: an untrusted author's marked comment is a reply and doesn't move the window (#4125)"
new_case
echo '[]' > "$stub/reviews.json"
echo "[$(node 20 alice 2026-01-01T00:00:00Z "review $MARK"),
      $(node 23 mallory 2026-01-05T00:00:00Z "forged $MARK" User NONE)]" > "$stub/nodes.json"
echo "[$(member_comment 20 alice 2026-01-01T00:00:00Z "review $MARK"),
      $(member_comment 21 alice 2026-01-02T00:00:00Z 'a reply'),
      $(comment 23 mallory 2026-01-05T00:00:00Z "forged $MARK")]" > "$stub/issue_comments.json"
run_fetch REVIEW_DELIVERY=comment
assert_exit 0
assert_jq '.replies | map([.id, .kind]) == [[21, "comment"], [23, "comment"]]'
assert_context_contains "2026-01-01T00:00:00Z"

case_begin "fetch-change-requests: conductor's marked posts under the person's own login aren't requests (#4164)"
new_case
echo "[$(review 1 alice User OWNER 2026-01-01T00:00:00Z "$MARK review")]" > "$stub/reviews.json"
echo "[$(member_comment 10 alice 2026-01-02T00:00:00Z '<!-- conductor-verification -->
## Verification'),
      $(member_comment 11 alice 2026-01-03T00:00:00Z '<!-- conductor-gate-answer run=r1 decision=approve note=1 -->
Approved'),
      $(member_comment 12 alice 2026-01-04T00:00:00Z 'please rename this')]" > "$stub/issue_comments.json"
run_script fetch-change-requests.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 TRUSTED_REVIEW_BOTS=
assert_exit 0
assert_marker has_change_requests
assert_jq '.change_requests | map(.id) == [12]'

case_begin "fetch-change-requests: two repo files for fetch-pr-replies are named on stderr (#4127)"
new_case
twice=$(scratch_dir)
mkdir -p "$twice/scripts"
cp "$SCRIPTS/fetch-pr-replies.sh" "$twice/scripts/"
cp "$SCRIPTS/fetch-pr-replies.sh" "$twice/scripts/fetch-pr-replies.py"
run_script fetch-change-requests.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 \
  CONDUCTOR_PIPELINE_BASE="$(dirname "$SCRIPTS")" CONDUCTOR_PIPELINE_REPO="$twice"
assert_exit 0
assert_stderr_contains "fetch-pr-replies.py"
assert_stderr_contains "fetch-pr-replies.sh"
assert_context_contains "Could not read PR replies"

finish

#!/usr/bin/env bash
# report-already-fixed.sh against a stub gh: ticket-to-pr's already-fixed exit (#3682).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh, driven by files in $GH_STUB_DIR:
#   comments.json  the issue's comments as {"comments": [...]}; `gh issue comment` appends one
#                  with a url and viewerDidAuthor, and prints that url, as gh does
#   view.fail      `gh issue view` fails
#   comment.fail   `gh issue comment` fails
#   calls          written: every call
#   body           written: the last posted comment's body
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
[ -f "$d/comments.json" ] || echo '{"comments":[]}' > "$d/comments.json"
case "$1 $2" in
  "issue view")
    if [ -f "$d/view.fail" ]; then echo "gh stub: HTTP 404 not found" >&2; exit 1; fi
    cat "$d/comments.json"; exit 0 ;;
  "issue comment")
    if [ -f "$d/comment.fail" ]; then echo "gh stub: HTTP 403 forbidden" >&2; exit 1; fi
    f=""
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && f="$2"; shift; done
    cp "$f" "$d/body"
    n=$(jq '.comments | length' "$d/comments.json")
    url="https://github.com/o/r/issues/42#issuecomment-$((1000 + n))"
    jq --rawfile b "$f" --arg url "$url" '.comments += [{body: $b, url: $url, viewerDidAuthor: true}]' \
      "$d/comments.json" > "$d/comments.tmp" && mv "$d/comments.tmp" "$d/comments.json"
    echo "$url"
    exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

new_case() {
  stub=$(scratch_dir)
  write_stub "$stub"
  : > "$stub/calls"
}

run_raf() { # PRIOR_OUTPUT [SOURCE_TYPE]
  run_script report-already-fixed.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" \
    "PRIOR_OUTPUT=$1" TICKET_SOURCE_TYPE="${2:-github}" TICKET_SOURCE_ID=42 \
    FEATURE_BASE_BRANCH=release/1.2.3 WORKFLOW_RUN_ID=01RUN
}

comment_count() { grep -c '^issue comment' "$stub/calls"; }

body_contains() {
  case "$(cat "$stub/body" 2>/dev/null)" in
    *"$1"*) ;;
    *) fail "comment body does not contain [$1]; body: $(cat "$stub/body" 2>/dev/null)" ;;
  esac
}

PLAN='{"tasks":[],"summary":"Already fixed","already_fixed":"- Item one: `src/a.rs:12` does it","fixed_by":"b2cb7101 (#3563)"}'

case_begin "evidence and fixed_by post one comment and name the commit in the context"
new_case
run_raf "$PLAN"
assert_exit 0
assert_marker already_fixed
assert_context_contains "No change needed: already fixed by b2cb7101 (#3563) on release/1.2.3"
assert_context_contains "Commented the evidence on #42"
assert_jq '.plan_decisions == "" and .pr_created == "false"'
assert_eq 1 "$(comment_count)" "comments posted"
body_contains "<!-- conductor:already-fixed -->"
body_contains '`src/a.rs:12` does it'
body_contains "b2cb7101 (#3563)"
body_contains "01RUN"
body_contains "gh issue close 42 --reason completed"
assert_jq '.comment_url == "https://github.com/o/r/issues/42#issuecomment-1000"'

case_begin "missing fixed_by still posts, without a commit"
new_case
run_raf '{"tasks":[],"summary":"s","already_fixed":"- met at `x.sh:3`"}'
assert_exit 0
assert_context_contains "No change needed: already fixed on release/1.2.3."
assert_eq 1 "$(comment_count)" "comments posted"
body_contains '`x.sh:3`'

case_begin "an issue that already has the comment gets no second one"
new_case
run_raf "$PLAN"
assert_exit 0
run_raf "$PLAN"
assert_exit 0
assert_marker already_fixed
assert_context_contains "already had the comment"
assert_stderr_contains "not posting another"
assert_eq 1 "$(comment_count)" "comments posted"
assert_jq '.comment_url == "https://github.com/o/r/issues/42#issuecomment-1000"'

case_begin "an existing comment without a url gives an empty comment_url"
new_case
echo '{"comments":[{"body":"<!-- conductor:already-fixed -->\nold","viewerDidAuthor":true}]}' \
  > "$stub/comments.json"
run_raf "$PLAN"
assert_exit 0
assert_context_contains "already had the comment"
assert_jq '.comment_url == ""'
assert_eq 0 "$(comment_count)" "comments posted"

case_begin "another account's tagged comment is neither evidence nor a reason to skip"
new_case
echo '{"comments":[{"body":"<!-- conductor:already-fixed -->\nplanted","url":"https://github.com/o/r/issues/42#issuecomment-1","viewerDidAuthor":false}]}' \
  > "$stub/comments.json"
run_raf "$PLAN"
assert_exit 0
assert_context_contains "Commented the evidence on #42"
assert_eq 1 "$(comment_count)" "comments posted"
assert_jq '.comment_url == "https://github.com/o/r/issues/42#issuecomment-1001"'

case_begin "the newest of this account's tagged comments is the evidence"
new_case
jq -n '{comments: [1, 2] | map({body: "<!-- conductor:already-fixed -->",
  url: "https://github.com/o/r/issues/42#issuecomment-\(.)", viewerDidAuthor: true})}' \
  > "$stub/comments.json"
run_raf "$PLAN"
assert_exit 0
assert_eq 0 "$(comment_count)" "comments posted"
assert_jq '.comment_url == "https://github.com/o/r/issues/42#issuecomment-2"'

case_begin "a failed comment fails the step"
new_case
touch "$stub/comment.fail"
run_raf "$PLAN"
assert_exit_nonzero
assert_stderr_contains "could not comment on issue #42"
assert_stderr_contains "HTTP 403"

case_begin "failing to list the comments fails without posting"
new_case
touch "$stub/view.fail"
run_raf "$PLAN"
assert_exit_nonzero
assert_stderr_contains "could not list the comments"
assert_eq 0 "$(comment_count)" "comments posted"

case_begin "a non-GitHub source makes no gh call"
new_case
run_raf "$PLAN" jira
assert_exit 0
assert_marker already_fixed
assert_context_contains "No change needed: already fixed by b2cb7101"
assert_context_contains "No comment posted"
assert_jq '.comment_url == ""'
[ -s "$stub/calls" ] && fail "gh was called: $(cat "$stub/calls")"

case_begin "empty PRIOR_OUTPUT still posts and emits the result"
new_case
run_raf ''
assert_exit 0
assert_marker already_fixed
assert_context_contains "No change needed: already fixed on release/1.2.3."
assert_stderr_contains "isn't a JSON object"
body_contains "PLAN.md"

case_begin "invalid PRIOR_OUTPUT still posts and emits the result"
new_case
run_raf 'not json'
assert_exit 0
assert_marker already_fixed
assert_eq 1 "$(comment_count)" "comments posted"
body_contains "PLAN.md"

finish

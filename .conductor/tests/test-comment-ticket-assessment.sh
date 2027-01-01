#!/usr/bin/env bash
# comment-ticket-assessment.sh against a stub gh: bad input fails the step (#3537).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh, driven by files in $GH_STUB_DIR:
#   comment.fail  `gh issue comment` fails
#   comments.json the issue's comments as one JSON array; `gh issue comment` appends a trusted one
#   comments.fail listing the comments fails
#   patch.fail    `gh api -X PATCH` fails; otherwise its call is logged to `patched`
#   calls         written: every call
# `issue edit` and `label create` succeed; anything else fails loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "issue comment")
    if [ -f "$d/comment.fail" ]; then echo "gh stub: HTTP 403 forbidden" >&2; exit 1; fi
    f=""
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && f="$2"; shift; done
    [ -f "$d/comments.json" ] || echo '[]' > "$d/comments.json"
    jq --rawfile b "$f" '. + [{id: (length + 100), body: ($b | rtrimstr("\n")), author_association: "OWNER", user: {login: "me", type: "User"}}]' \
      "$d/comments.json" > "$d/comments.tmp" && mv "$d/comments.tmp" "$d/comments.json"
    exit 0 ;;
  "api --paginate")
    if [ -f "$d/comments.fail" ]; then echo "gh stub: HTTP 404 not found" >&2; exit 1; fi
    cat "$d/comments.json" 2>/dev/null || echo '[]'; exit 0 ;;
  "api -X")
    if [ -f "$d/patch.fail" ]; then echo "gh stub: HTTP 403 forbidden" >&2; exit 1; fi
    echo "$*" >> "$d/patched"; exit 0 ;;
  "issue edit"|"label create"|"issue view") exit 0 ;;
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

run_cta() { # PRIOR_CONTEXTS
  run_script comment-ticket-assessment.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" \
    TICKET_URL=https://github.com/o/r/issues/5 PRIOR_CONTENT=body "PRIOR_CONTEXTS=$1"
}

commented() { grep -q "^issue comment" "$stub/calls"; }

case_begin "ticket_ready posts a comment and emits the marker"
new_case
run_cta '[{"step":"assess","markers":["ticket_ready"]}]'
assert_exit 0
assert_marker ticket_ready
commented || fail "no comment was posted"

case_begin "an entry without markers does not hide the verdict"
new_case
run_cta '[{"step":"x"},{"step":"assess","markers":["has_open_questions"]}]'
assert_exit 0
assert_marker has_open_questions
commented || fail "no comment was posted"

case_begin "empty PRIOR_CONTEXTS fails without commenting"
new_case
run_cta ''
assert_exit_nonzero
assert_stderr_contains "PRIOR_CONTEXTS"
commented && fail "a comment was posted"

case_begin "invalid JSON fails without commenting"
new_case
run_cta 'not json'
assert_exit_nonzero
assert_stderr_contains "PRIOR_CONTEXTS"
commented && fail "a comment was posted"

case_begin "valid JSON that is not an array fails without commenting"
new_case
run_cta '{"markers":["ticket_ready"]}'
assert_exit_nonzero
commented && fail "a comment was posted"

case_begin "a valid array with no verdict is a skip with a warning"
new_case
run_cta '[{"step":"assess","markers":[]}]'
assert_exit 0
assert_no_markers
assert_stderr_contains "Warning"
commented && fail "a comment was posted"

case_begin "a failed gh issue comment fails the step"
new_case
touch "$stub/comment.fail"
run_cta '[{"step":"assess","markers":["ticket_ready"]}]'
assert_exit_nonzero
assert_stderr_contains "HTTP 403"

case_begin "running twice with the same verdict posts one comment"
new_case
V='[{"step":"assess","markers":["ticket_ready"]}]'
run_cta "$V"
assert_exit 0
run_cta "$V"
assert_exit 0
assert_marker ticket_ready
assert_stderr_contains "already posted"
[ "$(grep -c '^issue comment' "$stub/calls")" = 1 ] || fail "expected exactly one comment"
[ -f "$stub/patched" ] && fail "the comment was edited"

case_begin "a re-run with a different verdict edits the existing comment"
new_case
run_cta '[{"step":"assess","markers":["ticket_ready"]}]'
assert_exit 0
run_cta '[{"step":"assess","markers":["has_open_questions"]}]'
assert_exit 0
assert_marker has_open_questions
[ "$(grep -c '^issue comment' "$stub/calls")" = 1 ] || fail "expected exactly one comment"
grep -q 'issues/comments/100' "$stub/patched" 2>/dev/null || fail "the existing comment was not edited"

case_begin "a marker comment from an untrusted author is ignored"
new_case
echo '[{"id":9,"body":"<!-- conductor:assessment -->\nfake","author_association":"NONE","user":{"login":"x","type":"User"}}]' > "$stub/comments.json"
run_cta '[{"step":"assess","markers":["ticket_ready"]}]'
assert_exit 0
commented || fail "no comment was posted"
[ -f "$stub/patched" ] && fail "an untrusted comment was edited"

case_begin "failing to list the comments fails without posting"
new_case
touch "$stub/comments.fail"
run_cta '[{"step":"assess","markers":["ticket_ready"]}]'
assert_exit_nonzero
assert_stderr_contains "could not list the comments"
commented && fail "a comment was posted"

case_begin "a failed edit fails the step"
new_case
run_cta '[{"step":"assess","markers":["ticket_ready"]}]'
touch "$stub/patch.fail"
run_cta '[{"step":"assess","markers":["has_open_questions"]}]'
assert_exit_nonzero

finish

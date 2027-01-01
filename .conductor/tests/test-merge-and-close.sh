#!/usr/bin/env bash
# merge-and-close.sh against a stub gh: failures must fail the step with gh's error (#3537).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh, driven by files in $GH_STUB_DIR:
#   state          the PR state `gh pr view` prints (default OPEN); a successful `gh pr merge` sets MERGED
#   pr_view.fail   `gh pr view` fails
#   merge.fail     `gh pr merge` fails with a refusal and leaves the state alone
#   close.fail     `gh issue close` fails
#   comment.fail   `gh issue comment` fails
#   issue_state    the issue state `gh issue view` prints (default OPEN); `gh issue close` sets CLOSED
#   issue_state_after_close_fail  the state a failed `gh issue close` leaves behind
#   comments.json  the issue's comments as one JSON array; `gh issue comment` appends to it
#   comments.fail  listing the comments fails
#   calls          written: every call
# Any call it doesn't know fails loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "pr view")
    if [ -f "$d/pr_view.fail" ]; then echo "gh stub: HTTP 401 bad credentials" >&2; exit 1; fi
    case "$*" in
      *number*) echo 7 ;;
      *) cat "$d/state" 2>/dev/null || echo OPEN ;;
    esac
    exit 0 ;;
  "pr merge")
    if [ -f "$d/merge.fail" ]; then echo "gh stub: merge refused: required checks failing" >&2; exit 1; fi
    echo MERGED > "$d/state"; exit 0 ;;
  "issue close")
    if [ -f "$d/close.fail" ]; then
      [ -f "$d/issue_state_after_close_fail" ] && cp "$d/issue_state_after_close_fail" "$d/issue_state"
      echo "gh stub: HTTP 403 forbidden" >&2; exit 1
    fi
    echo CLOSED > "$d/issue_state"; exit 0 ;;
  "issue comment")
    if [ -f "$d/comment.fail" ]; then echo "gh stub: HTTP 403 forbidden" >&2; exit 1; fi
    body=""
    while [ $# -gt 0 ]; do [ "$1" = "--body" ] && body="$2"; shift; done
    [ -f "$d/comments.json" ] || echo '[]' > "$d/comments.json"
    jq --arg b "$body" '. + [{body: $b}]' "$d/comments.json" > "$d/comments.tmp" && mv "$d/comments.tmp" "$d/comments.json"
    exit 0 ;;
  "repo view") echo o/r; exit 0 ;;
  "api --paginate")
    if [ -f "$d/comments.fail" ]; then echo "gh stub: HTTP 404 not found" >&2; exit 1; fi
    cat "$d/comments.json" 2>/dev/null || echo '[]'; exit 0 ;;
  "issue view") cat "$d/issue_state" 2>/dev/null || echo OPEN; exit 0 ;;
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

run_mac() { # [ENV=VAL...]
  run_script merge-and-close.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" "$@"
}

calls_has() { grep -q -- "$1" "$stub/calls"; }

case_begin "open PR merges and the issue is closed"
new_case
run_mac TICKET_NUMBER=42
assert_exit 0
assert_stdout_contains "Closed issue #42"

case_begin "already merged skips the merge and closes the issue"
new_case
echo MERGED > "$stub/state"
run_mac TICKET_NUMBER=42
assert_exit 0
calls_has "pr merge" && fail "gh pr merge was called for a merged PR"

case_begin "a refused merge fails with gh's reason"
new_case
touch "$stub/merge.fail"
run_mac TICKET_NUMBER=42
assert_exit_nonzero
assert_stderr_contains "was not merged"
assert_stderr_contains "required checks failing"
assert_stdout_not_contains "Closed issue"

case_begin "gh issue close failing fails the step"
new_case
touch "$stub/close.fail"
run_mac TICKET_NUMBER=42
assert_exit_nonzero
assert_stderr_contains "merged, but could not close issue #42"
assert_stderr_contains "HTTP 403"
assert_stdout_not_contains "Closed issue"

case_begin "an issue that is closed after a failed gh issue close counts as closed"
new_case
touch "$stub/close.fail"
echo CLOSED > "$stub/issue_state_after_close_fail"
run_mac TICKET_NUMBER=42
assert_exit 0
assert_stdout_contains "Closed issue #42"

case_begin "an already closed issue skips the close and still comments"
new_case
echo CLOSED > "$stub/issue_state"
run_mac TICKET_NUMBER=42
assert_exit 0
assert_stdout_contains "Closed issue #42"
calls_has "issue close" && fail "gh issue close was called for a closed issue"
calls_has "issue comment" || fail "no comment was posted"

case_begin "running the script twice posts one comment and closes once"
new_case
run_mac TICKET_NUMBER=42
assert_exit 0
run_mac TICKET_NUMBER=42
assert_exit 0
assert_stderr_contains "already has the closed-by comment"
[ "$(grep -c '^issue comment' "$stub/calls")" = 1 ] || fail "expected exactly one comment"
[ "$(grep -c '^issue close' "$stub/calls")" = 1 ] || fail "expected exactly one close"

case_begin "a legacy comment without the marker counts as posted"
new_case
echo '[{"body":"Closed by #7 (merged)."}]' > "$stub/comments.json"
run_mac TICKET_NUMBER=42
assert_exit 0
assert_stdout_contains "Closed issue #42"
calls_has "issue comment" && fail "a duplicate comment was posted"

case_begin "a closed-by comment for another PR does not count"
new_case
echo '[{"body":"Closed by #8 (merged).\n\n<!-- conductor:closed-by:8 -->"}]' > "$stub/comments.json"
run_mac TICKET_NUMBER=42
assert_exit 0
calls_has "issue comment" || fail "no comment was posted"

case_begin "failing to list the comments fails the step"
new_case
touch "$stub/comments.fail"
run_mac TICKET_NUMBER=42
assert_exit_nonzero
assert_stderr_contains "could not list the comments of issue #42"
assert_stderr_contains "HTTP 404"
calls_has "issue comment" && fail "a comment was posted after a failed listing"

case_begin "gh issue comment failing fails the step"
new_case
touch "$stub/comment.fail"
run_mac TICKET_NUMBER=42
assert_exit_nonzero
assert_stderr_contains "could not comment on issue #42"
assert_stdout_not_contains "Closed issue"

case_begin "a failed PR lookup fails before any merge"
new_case
touch "$stub/pr_view.fail"
run_mac TICKET_NUMBER=42
assert_exit_nonzero
assert_stderr_contains "bad credentials"
calls_has "pr merge" && fail "gh pr merge was called after a failed lookup"

case_begin "an invalid ticket number skips the close"
new_case
run_mac TICKET_NUMBER=abc
assert_exit 0
assert_stdout_contains "skipping issue close"
calls_has "issue close" && fail "gh issue close was called"

finish

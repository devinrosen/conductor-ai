#!/usr/bin/env bash
# merge-and-close.sh against a stub gh: failures must fail the step with gh's error (#3537).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The stub gh, driven by files in $GH_STUB_DIR:
#   state          the PR state `gh pr view` prints (default OPEN); a successful `gh pr merge` sets MERGED
#   pr_view.fail   `gh pr view` fails
#   merge.fail     `gh pr merge` fails with a refusal and leaves the state alone
#   close.fail     `gh issue close` fails
#   comment.fail   `gh issue comment` fails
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
    if [ -f "$d/close.fail" ]; then echo "gh stub: HTTP 403 forbidden" >&2; exit 1; fi
    exit 0 ;;
  "issue comment")
    if [ -f "$d/comment.fail" ]; then echo "gh stub: HTTP 403 forbidden" >&2; exit 1; fi
    exit 0 ;;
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

case_begin "an issue that is already closed counts as closed even when gh issue close fails"
new_case
touch "$stub/close.fail"
echo CLOSED > "$stub/issue_state"
run_mac TICKET_NUMBER=42
assert_exit 0
assert_stdout_contains "Closed issue #42"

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

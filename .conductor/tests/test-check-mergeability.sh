#!/usr/bin/env bash
# check-mergeability.sh against a stub gh: a failed lookup fails the step (#3537).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh, driven by files in $GH_STUB_DIR:
#   out.N     stdout of the Nth `gh pr view` call (the last file repeats)
#   fail.N    the Nth call fails with an HTTP 401 error (the last number repeats if `fail.all` exists)
#   fail.all  every call fails
#   calls     written: one line per call
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
if [ "$1 $2" != "pr view" ]; then echo "gh stub: unexpected call: $*" >&2; exit 1; fi
echo "$*" >> "$d/calls"
n=$(wc -l < "$d/calls" | tr -d ' ')
if [ -f "$d/fail.all" ] || [ -f "$d/fail.$n" ]; then
  echo "gh stub: HTTP 401 bad credentials" >&2; exit 1
fi
f="$d/out.$n"
[ -f "$f" ] || f="$d/out.last"
cat "$f"
STUB
  chmod +x "$1/bin/gh"
}

new_case() {
  stub=$(scratch_dir)
  write_stub "$stub"
  : > "$stub/calls"
}

run_cm() {
  run_script check-mergeability.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" \
    GH_RETRY_DELAYS=0 CHECK_MERGEABILITY_DELAY=0
}

call_count() { wc -l < "$stub/calls" | tr -d ' '; }

case_begin "CONFLICTING gives has_conflicts"
new_case
echo '{"mergeable":"CONFLICTING","mergeStateStatus":"DIRTY"}' > "$stub/out.last"
run_cm
assert_exit 0
assert_marker has_conflicts

case_begin "MERGEABLE gives no markers"
new_case
echo '{"mergeable":"MERGEABLE","mergeStateStatus":"CLEAN"}' > "$stub/out.last"
run_cm
assert_exit 0
assert_no_markers

case_begin "UNKNOWN then MERGEABLE uses the second lookup"
new_case
echo '{"mergeable":"UNKNOWN","mergeStateStatus":"UNKNOWN"}' > "$stub/out.1"
echo '{"mergeable":"CONFLICTING","mergeStateStatus":"DIRTY"}' > "$stub/out.last"
run_cm
assert_exit 0
assert_marker has_conflicts
assert_eq 2 "$(call_count)" "lookups"

case_begin "UNKNOWN every time is a commented skip that says so"
new_case
echo '{"mergeable":"UNKNOWN","mergeStateStatus":"UNKNOWN"}' > "$stub/out.last"
run_cm
assert_exit 0
assert_no_markers
assert_context_contains "UNKNOWN"
assert_eq 3 "$(call_count)" "lookups"

case_begin "a failing gh fails the step with gh's error"
new_case
touch "$stub/fail.all"
run_cm
assert_exit_nonzero
assert_stderr_contains "bad credentials"
assert_stdout_not_contains "FLOW_OUTPUT"

case_begin "non-JSON output from gh fails the step"
new_case
echo 'not json' > "$stub/out.last"
run_cm
assert_exit_nonzero
assert_stdout_not_contains "FLOW_OUTPUT"

finish

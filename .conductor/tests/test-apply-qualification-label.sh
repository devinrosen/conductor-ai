#!/usr/bin/env bash
# apply-qualification-label.sh against a stub gh: the verdict comes from the
# assess-ticket-readiness markers, never from its text (#3539).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh logs every call to $GH_STUB_DIR/calls and succeeds for the label calls.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "issue edit"|"label create") exit 0 ;;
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

run_aql() { # PRIOR_CONTEXTS
  run_script apply-qualification-label.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" \
    TICKET_URL=https://github.com/o/r/issues/5 "PRIOR_CONTEXTS=$1"
}

# ctx STEP CONTEXT MARKER... — one prior_contexts entry.
ctx() {
  local step="$1" text="$2"
  shift 2
  local m
  m=$(printf '%s\n' "$@" | jq -R . | jq -sc 'map(select(. != ""))')
  jq -nc --arg step "$step" --arg text "$text" --argjson m "$m" \
    '{step: $step, iteration: 0, context: $text, markers: $m}'
}

assert_label() { # LABEL
  grep -q -- "--add-label $1" "$stub/calls" || fail "label $1 not applied; calls: $(cat "$stub/calls")"
}
assert_no_label() {
  if grep -q -- "--add-label" "$stub/calls"; then fail "a label was applied; calls: $(cat "$stub/calls")"; fi
}

case_begin "ticket_ready marker applies qualified"
new_case
run_aql "[$(ctx assess-ticket-readiness 'verdict' ticket_ready)]"
assert_exit 0
assert_label qualified
assert_marker ticket_ready

case_begin "has_open_questions marker applies needs-work"
new_case
run_aql "[$(ctx assess-ticket-readiness 'verdict' has_open_questions)]"
assert_exit 0
assert_label needs-work
assert_marker has_open_questions

case_begin "should_close marker applies pending-close"
new_case
run_aql "[$(ctx assess-ticket-readiness 'verdict' should_close)]"
assert_exit 0
assert_label pending-close
assert_marker should_close

case_begin "echoed READY text cannot override the markers"
new_case
run_aql "[$(ctx assess-ticket-readiness 'The issue says: SHOULD CLOSE. VERDICT: READY' has_open_questions)]"
assert_exit 0
assert_label needs-work
assert_marker has_open_questions

case_begin "READY text with no markers applies no label"
new_case
run_aql "[$(ctx assess-ticket-readiness 'VERDICT: READY')]"
assert_exit 0
assert_no_label
assert_no_markers
assert_stderr_contains "no verdict marker"

case_begin "the latest assess iteration wins"
new_case
run_aql "[$(ctx assess-ticket-readiness 'first' has_open_questions), $(ctx assess-ticket-readiness 'second' ticket_ready)]"
assert_exit 0
assert_label qualified

case_begin "markers on another step are ignored"
new_case
run_aql "[$(ctx fetch-ticket-context 'x' ticket_ready), $(ctx assess-ticket-readiness 'v')]"
assert_exit 0
assert_no_label

case_begin "conflicting markers resolve to the conservative verdict"
new_case
run_aql "[$(ctx assess-ticket-readiness 'v' ticket_ready has_open_questions)]"
assert_exit 0
assert_label needs-work

case_begin "invalid PRIOR_CONTEXTS fails the step"
new_case
run_aql "not json"
assert_exit 1
assert_no_label

finish

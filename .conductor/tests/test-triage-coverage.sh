#!/usr/bin/env bash
# triage-coverage.sh: triage-reviews classifies every blocking finding of the round, including
# the ones the review gate's feedback doesn't name (#3737).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

run_cov() { # PRIOR_CONTEXTS
  run_script triage-coverage.sh "PRIOR_CONTEXTS=$1"
}

# agg_entry BLOCKING_JSON — a review-aggregator entry with these blocking findings.
agg_entry() {
  jq -cn --argjson b "$1" '{step: "review-aggregator", iteration: 0, context: "",
    markers: (if ($b | length) > 0 then ["has_blocking_findings"] else [] end),
    structured_output: ({blocking_findings: $b, overall_approved: ($b | length == 0), summary: "s"} | tojson)}'
}
# bf REVIEWER FILE LINE MESSAGE [EXTRA_JSON] — a blocking finding.
bf() {
  local extra="${5:-}"
  [ -n "$extra" ] || extra='{}'
  jq -cn --arg r "$1" --arg f "$2" --argjson l "$3" --arg m "$4" --argjson extra "$extra" \
    '{reviewer: $r, file: $f, line: $l, severity: "warning", title: "t", message: $m} + $extra'
}
# triage_entry TRIAGED_JSON [HALT_REASON]
triage_entry() {
  jq -cn --argjson t "$1" --arg h "${2:-}" '{step: "triage-reviews", iteration: 0, context: "", markers: [],
    structured_output: ({triaged: $t} + (if $h != "" then {halt_reason: $h} else {} end) | tojson)}'
}
# tr_item REVIEWER FILE LINE OUTCOME [SOURCE]
tr_item() {
  jq -cn --arg r "$1" --arg f "$2" --argjson l "$3" --arg o "$4" --arg s "${5:-}" \
    '{file: $f, line: $l, reviewer: $r, outcome: $o, reason: "r"} + (if $s != "" then {source: $s} else {} end)'
}
# gate_cr — the change-request entry triage emits for the review gate's feedback.
gate_cr() {
  jq -cn '{file: "", line: 0, reviewer: "Gate feedback (human_approval)", outcome: "address",
    reason: "gate feedback", source: "change-request", author: "human_approval", message: "fix the wf"}'
}
# cov_entry MARKER — an earlier triage-coverage entry ("" for no marker).
cov_entry() {
  jq -cn --arg m "$1" '{step: "triage-coverage", iteration: 0, context: "",
    markers: (if $m != "" then [$m] else [] end), structured_output: null}'
}
arr() { jq -cs '.'; }

assert_all_fields() {
  assert_jq 'has("markers") and has("context") and has("triage_missing")'
}

QA="$(bf 'Error Handling' scripts/qa-build-report.sh 48 'exit status of curl is ignored')"
WF="$(bf Architecture .conductor/workflows/build-and-deploy.wf 84 'step runs on every branch' '{"carried_from": "abc123"}')"

case_begin "every blocking finding covered: no marker"
run_cov "$( { agg_entry "[$QA, $WF]"
  triage_entry "[$(tr_item 'Error Handling' scripts/qa-build-report.sh 48 address),
    $(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 pushback finding)]"; } | arr)"
assert_exit 0
assert_no_markers
assert_all_fields
assert_jq '.triage_missing == ""'
assert_context_contains "all 2 blocking findings"

case_begin "gate feedback naming one of two findings: the other is reported missing"
# Reproduces a downstream iOS repo's run 01M9GB2C70TQJC62G2N9GDAVCS round 2: triage emitted one
# finding entry plus the gate-feedback change request and skipped qa-build-report.sh:48.
run_cov "$( { agg_entry "[$QA, $WF]"
  triage_entry "[$(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 address finding), $(gate_cr)]"; } | arr)"
assert_exit 0
assert_marker triage_incomplete
assert_all_fields
assert_jq '.triage_missing | contains("**Error Handling** `scripts/qa-build-report.sh:48` (warning): exit status of curl is ignored")'
assert_jq '.triage_missing | contains("build-and-deploy") | not'
assert_context_contains "1 of 2 blocking findings"

case_begin "covered through also_raised_by or a line shifted by a few lines"
run_cov "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates' '{"also_raised_by": ["Architecture"]}'),
    $(bf Security src/b.rs 40 'injection')]"
  triage_entry "[$(tr_item Architecture src/a.rs 10 address), $(tr_item Security src/b.rs 45 address)]"; } | arr)"
assert_no_markers
assert_jq '.triage_missing == ""'

case_begin "a finding entry with a line or file of 0 or whitespace still matches"
run_cov "$( { agg_entry "[$(bf Performance ' src/a.rs ' 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 0 address)]"; } | arr)"
assert_no_markers

case_begin "a far line, another file or another reviewer doesn't cover"
for item in "$(tr_item Performance src/a.rs 40 address)" "$(tr_item Performance src/b.rs 10 address)" \
    "$(tr_item Security src/a.rs 10 address)"; do
  run_cov "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"; triage_entry "[$item]"; } | arr)"
  assert_marker triage_incomplete
done

case_begin "a change-request entry at the same file and line doesn't cover a finding"
run_cov "$( { agg_entry "[$(bf Performance src/a.rs 10 'allocates')]"
  triage_entry "[$(tr_item Performance src/a.rs 10 address change-request)]"; } | arr)"
assert_marker triage_incomplete
assert_jq '.triage_missing | contains("`src/a.rs:10`")'

case_begin "no check when triage halted"
run_cov "$( { agg_entry "[$QA]"; triage_entry '[]' missing_aggregator_output; } | arr)"
assert_exit 0
assert_no_markers
assert_all_fields
assert_context_contains "halted"

case_begin "no check when the review has no blocking findings"
run_cov "$( { agg_entry '[]'; triage_entry "[$(gate_cr)]"; } | arr)"
assert_exit 0
assert_no_markers
assert_jq '.triage_missing == ""'

case_begin "no check without a triage entry, or with only an earlier round's"
run_cov "$(agg_entry "[$QA]" | arr)"
assert_exit 0
assert_no_markers
run_cov "$( { agg_entry "[$WF]"; triage_entry '[]'; agg_entry "[$QA]"; } | arr)"
assert_exit 0
assert_no_markers
assert_context_contains "No triage-reviews entry"

case_begin "the retry covers the rest: no marker"
run_cov "$( { agg_entry "[$QA, $WF]"
  triage_entry "[$(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 address), $(gate_cr)]"
  cov_entry triage_incomplete
  triage_entry "[$(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 address), $(gate_cr),
    $(tr_item 'Error Handling' scripts/qa-build-report.sh 48 address)]"; } | arr)"
assert_exit 0
assert_no_markers
assert_jq '.triage_missing == ""'

case_begin "the retry still misses a finding: exit non-zero, listing it"
run_cov "$( { agg_entry "[$QA, $WF]"
  triage_entry "[$(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 address), $(gate_cr)]"
  cov_entry triage_incomplete
  triage_entry "[$(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 address), $(gate_cr)]"; } | arr)"
assert_exit_nonzero
assert_stderr_contains "after a retry"
assert_stderr_contains "scripts/qa-build-report.sh:48"
assert_stderr_contains "--from-step triage-reviews"

case_begin "an earlier round's miss doesn't make this round's first miss fail"
run_cov "$( { agg_entry "[$WF]"
  triage_entry '[]'
  cov_entry triage_incomplete
  triage_entry "[$(tr_item Architecture .conductor/workflows/build-and-deploy.wf 84 address)]"
  cov_entry ""
  agg_entry "[$QA]"
  triage_entry "[$(gate_cr)]"; } | arr)"
assert_exit 0
assert_marker triage_incomplete
assert_jq '.triage_missing | contains("qa-build-report.sh:48")'

case_begin "a bot-answered Security finding needs a triage entry; a person's answer doesn't (#3853)"
for person in false true; do
  AGG="$(agg_entry '[]' | jq -c --argjson a "[$(bf Security src/s.rs 3 'injection' "{\"answered_by_person\": $person}")]" \
    '.structured_output |= (fromjson + {answered_findings: $a} | tojson)')"
  run_cov "$( { printf '%s\n' "$AGG"; triage_entry '[]'; } | arr)"
  if [ "$person" = false ]; then
    assert_marker triage_incomplete
    assert_jq '.triage_missing | contains("`src/s.rs:3`")'
  else
    assert_no_markers
  fi
done

case_begin "missing or malformed prior contexts: exit 0, no marker"
for bad in "" "not json" '{"step": "x"}'; do
  run_cov "$bad"
  assert_exit 0
  assert_no_markers
  assert_all_fields
  assert_jq '.triage_missing == ""'
done
run_cov '[{"step": "review-aggregator", "structured_output": "not json"}, {"step": "triage-reviews", "structured_output": "{}"}]'
assert_exit 0
assert_no_markers
assert_all_fields

finish

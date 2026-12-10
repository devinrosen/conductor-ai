#!/usr/bin/env bash
# stop-gate-rejected.sh — record that iterate-pr's review-stop gate (human_approval) was
# rejected, which with `on_reject = continue` means "another round" (#3724).
#
# A rejected gate's marker lives in the engine's step results, not in prior_contexts, so
# needs-triage.sh can't see it. iterate-pr runs this step under `if human_approval.rejected`,
# and needs-triage.sh reads this step's entry: present after this cycle's review-stop entry
# means the gate was rejected. The step decides nothing itself.
set -uo pipefail
printf '<<<FLOW_OUTPUT>>>\n'
printf '%s\n' '{"markers":["stop_gate_rejected"],"context":"Rejected at the review gate: another round."}'
printf '<<<END_FLOW_OUTPUT>>>\n'

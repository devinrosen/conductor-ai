#!/usr/bin/env bash
# check-measurements.sh — ticket-to-pr, after verify and before the push: has every measurement the
# plan lists been taken (#4522)?
#
# The plan lists each acceptance criterion that asks for a number, an output or a table in the PR,
# with its command (`measurements`, schemas/task-plan.yaml). implement takes them after its last
# code change and returns them in its change-report. This compares the two lists
# (lib-measurements.sh: the last plan's list with the last list any later step returned, matched
# by the criterion's text with case and spacing ignored). When one is missing, ticket-to-pr gives
# the take-measurements agent one more try with the names. pr-body.sh then writes the PR's
# `## Measurements` section, with a line naming each planned criterion that is still missing; the
# PR opens and the run goes on either way.
#
# Emits:
#   markers               measurements_missing when a planned criterion has no measurement
#   missing_measurements  those criteria, numbered, one a line; empty when none. Always emitted,
#                         so the take-measurements brief never sees the bare template variable
# Never fails the run: a history it can't read warns on stderr and emits no marker.
#
# Env: PRIOR_CONTEXTS (the engine's {{prior_contexts}}, or PRIOR_CONTEXTS_FILE, read through
# env_value), DRY_RUN.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)" || exit 1
# shellcheck source=lib-measurements.sh
source "$(lib_path lib-measurements.sh)" || exit 1

# emit MARKERS(JSON) CONTEXT MISSING_TEXT
emit() {
  local out
  out=$(jq -n --argjson markers "$1" --arg ctx "$2" --arg missing "$3" \
    '{markers: $markers, context: $ctx, missing_measurements: $missing}') || {
    echo "check-measurements: could not write the result" >&2
    out='{"markers":[],"context":"The measurements could not be compared.","missing_measurements":""}'
  }
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${out}"
  exit 0
}

[ "${DRY_RUN:-}" != "true" ] \
  || emit '[]' "dry run: would compare the plan's measurements with the ones taken" ""

if ! PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS); then
  echo "WARNING: check-measurements: the step history could not be read; the measurements weren't compared" >&2
  emit '[]' "The step history could not be read, so the measurements weren't compared." ""
fi
if ! planned=$(measurements_planned <<< "${PRIOR_CONTEXTS}") \
  || ! taken=$(measurements_taken <<< "${PRIOR_CONTEXTS}"); then
  echo "WARNING: check-measurements: PRIOR_CONTEXTS is not a JSON array; the measurements weren't compared" >&2
  emit '[]' "The step history could not be read, so the measurements weren't compared." ""
fi

count=$(jq 'length' <<< "${planned}")
[ "${count}" -gt 0 ] || emit '[]' "No measurement planned." ""

if ! missing=$(measurements_missing "${planned}" "${taken}"); then
  echo "WARNING: check-measurements: the planned and taken measurements could not be compared" >&2
  emit '[]' "The planned measurements could not be compared with the ones taken." ""
fi
if [ "$(jq 'length' <<< "${missing}")" -eq 0 ]; then
  emit '[]' "All ${count} planned measurements are in the change report." ""
fi

text=$(jq -r 'to_entries | map("\(.key + 1). \(.value)") | join("\n")' <<< "${missing}")
emit '["measurements_missing"]' \
  "Missing $(jq 'length' <<< "${missing}") of ${count} planned measurements: $(jq -r 'join("; ")' <<< "${missing}")" \
  "${text}"

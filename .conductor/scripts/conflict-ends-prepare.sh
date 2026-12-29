#!/usr/bin/env bash
# conflict-ends-prepare.sh — prepare-merge, after a wait-for-pr-checks step that reported
# base_conflict (#4628): the PR started to conflict with its base during the preparation, and
# GitHub starts no checks for it, so the preparation can't finish. This step emits base_conflict
# again under one name, which the `unless conflict-ends-prepare.base_conflict` wraps of the rest
# of prepare-merge read: the run skips everything left, record-prepared included, and completes
# without asking anyone. merge-prepared's read-prepared then finds no record for the PR head and
# sends it back with the reason conflict (or the queue's base check does), and the next
# preparation resolves it in resolve-base-conflict.
#
# Env vars: PRIOR_OUTPUT (the wait's FLOW_OUTPUT JSON; its context is passed on). Pure: no gh or
# git. An unreadable or unfilled one still emits the marker, with a context of its own.
set -uo pipefail

PRIOR="${PRIOR_OUTPUT:-}"
case "${PRIOR}" in *"{{"*) PRIOR="" ;; esac
WHY=$(jq -r '.context // "" | strings' <<< "${PRIOR}" 2>/dev/null) || WHY=""
[ -n "${WHY}" ] || WHY="the PR conflicts with its base, and GitHub starts no checks until that is resolved"

jq -n --arg c "${WHY}; prepare-merge ends without recording it as prepared, and the PR is prepared again" \
  '{markers: ["base_conflict"], context: $c}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

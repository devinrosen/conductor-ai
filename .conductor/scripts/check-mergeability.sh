#!/usr/bin/env bash
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"

max_attempts=3
delay="${CHECK_MERGEABILITY_DELAY:-5}"
attempt=0
mergeable=UNKNOWN
merge_state=UNKNOWN

while [ $attempt -lt $max_attempts ]; do
  # A failed lookup (auth, network, no PR) fails the step with gh's own error.
  # It must not read as an empty, mergeable PR (#3537).
  json=$(gh_retry gh pr view --json mergeable,mergeStateStatus)
  mergeable=$(echo "$json" | jq -r '.mergeable // "UNKNOWN"')
  merge_state=$(echo "$json" | jq -r '.mergeStateStatus // "UNKNOWN"')

  if [ "$mergeable" != "UNKNOWN" ]; then
    break
  fi

  attempt=$((attempt + 1))
  if [ $attempt -lt $max_attempts ]; then
    sleep "$delay"
  fi
done

if [ "$mergeable" = "CONFLICTING" ]; then
  context="PR is CONFLICTING (mergeStateStatus: $merge_state) — rebase needed"
  markers='["has_conflicts"]'
elif [ "$mergeable" = "UNKNOWN" ]; then
  # Deliberate skip: every lookup succeeded, but GitHub was still computing
  # mergeability. Failing here would break rebase-worktree for a transient
  # state, so report no rebase needed and say the result is unconfirmed.
  context="mergeability UNKNOWN after $max_attempts lookups (mergeStateStatus: $merge_state) — treating as no rebase needed"
  markers='[]'
else
  context="PR is mergeable (mergeStateStatus: $merge_state) — no rebase needed"
  markers='[]'
fi

output=$(jq -n --argjson markers "$markers" --arg context "$context" \
  '{"markers": $markers, "context": $context}')
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
exit 0

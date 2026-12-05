#!/usr/bin/env bash
set -uo pipefail

BASE="${FEATURE_BASE_BRANCH:-main}"

emit() {
  local markers="$1" context="$2" output
  output=$(jq -n --argjson markers "$markers" --arg context "$context" \
    '{"markers": $markers, "context": $context}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

# A failed fetch must not fall back to comparing against a stale origin/<base> (#3537).
if ! git fetch origin; then
  echo "ERROR: git fetch origin failed; not comparing against a stale origin/${BASE}" >&2
  exit 1
fi

if ! git rev-parse --verify --quiet "origin/${BASE}^{commit}" >/dev/null; then
  echo "ERROR: origin/${BASE} does not exist" >&2
  exit 1
fi

if ! behind=$(git rev-list --count "HEAD..origin/${BASE}"); then
  echo "ERROR: could not count commits behind origin/${BASE}" >&2
  exit 1
fi

if [ "$behind" -eq 0 ]; then
  emit '["is_up_to_date"]' "Branch is already up to date with origin/${BASE}"
  exit 0
fi

rebase_exit=0
git rebase "origin/${BASE}" || rebase_exit=$?

if [ $rebase_exit -eq 0 ]; then
  emit '[]' "Rebased onto origin/${BASE}"
  exit 0
fi

conflict_files=$(git diff --name-only --diff-filter=U | tr '\n' ' ' | sed 's/ $//')

if [ -z "$conflict_files" ]; then
  # Not a conflict (dirty tree, a rebase already in progress, ...): say so
  # instead of reporting has_conflicts with nothing listed.
  echo "ERROR: git rebase onto origin/${BASE} failed without conflicts (exit ${rebase_exit})" >&2
  if [ -d "$(git rev-parse --git-path rebase-merge)" ] || [ -d "$(git rev-parse --git-path rebase-apply)" ]; then
    git rebase --abort || true
  fi
  exit "$rebase_exit"
fi

if ! git rebase --abort; then
  echo "ERROR: git rebase --abort failed; the worktree may be stuck mid-rebase" >&2
  exit 1
fi

emit '["has_conflicts"]' "Rebase conflicted on: $conflict_files"
exit 0

#!/usr/bin/env bash
set -uo pipefail

# Regenerates docs/diagrams/database-schema.mmd when the branch changes a
# migration (#3516).
#
# CI's "Schema Diagram Count" and "Schema Diagram Sync" checks fail unless the
# diagram was regenerated with `cargo run --bin gen-schema-diagram`, and no step
# did that, so every ticket that added a migration opened a PR that failed CI.
#
# Runs after the final fmt-fix before a push (ticket-to-pr, iterate-pr's
# address-reviews path, quick-fix-pr). The tree is clean by then, so the diff
# against the merge base with the feature base branch covers committed changes
# only. With no migration change it does nothing: no cargo, no commit. Otherwise
# it commits only the diagram, and only when the generator changed it.
#
# Also runs from conductor-ai's hook-after-rebase, after rebase-worktree takes in
# the base and before its push (#4547). The merge base is then the base's tip, so
# the diff holds exactly the migrations the branch has and the base doesn't,
# including one the rebase renumbered.
#
# The generator applies the migrations to an in-memory database, so it never
# opens a conductor home.
#
# FEATURE_BASE_BRANCH: the branch the PR targets (default main).

base="${FEATURE_BASE_BRANCH:-main}"
MIGRATIONS=conductor-base/src/db_base/migrations/
DIAGRAM=docs/diagrams/database-schema.mmd

# Keep the engine's variables away from the build, as verify.sh does.
while IFS= read -r var; do
  unset "${var}"
done < <(compgen -e | grep -E '^(CONDUCTOR|FLOW)_' | grep -vxE 'CONDUCTOR_(HOME|DB_PATH)')

emit() { # CONTEXT [MARKER]
  local markers='[]'
  if [ -n "${2:-}" ]; then
    markers=$(jq -cn --arg m "$2" '[$m]')
  fi
  local output
  output=$(jq -cn --argjson markers "$markers" --arg context "$1" '{markers: $markers, context: $context}')
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$output"
}

changed=""
if merge_base=$(git merge-base HEAD "origin/${base}" 2>/dev/null || git merge-base HEAD "${base}" 2>/dev/null) \
  && changed=$(git diff --name-only "$merge_base" HEAD -- "$MIGRATIONS" 2>/dev/null); then
  if [ -z "$changed" ]; then
    emit "No migration changes against ${base}; schema diagram not regenerated"
    exit 0
  fi
else
  echo "schema-diagram: warning: could not diff against ${base}; regenerating the diagram anyway" >&2
  changed=""
fi

if ! cargo run --quiet --bin gen-schema-diagram >&2; then
  echo "schema-diagram: gen-schema-diagram failed; run: cargo run --bin gen-schema-diagram" >&2
  exit 1
fi

if [ -z "$(git status --porcelain -- "$DIAGRAM")" ]; then
  emit "Schema diagram already up to date"
  exit 0
fi

git add -- "$DIAGRAM" >&2
git commit -q -m "docs: regenerate database schema diagram" -- "$DIAGRAM" >&2 || {
  echo "schema-diagram: commit of ${DIAGRAM} failed" >&2
  exit 1
}
emit "Regenerated ${DIAGRAM}${changed:+ for: $(printf '%s' "$changed" | tr '\n' ' ')}" diagram_updated

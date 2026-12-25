#!/usr/bin/env bash
# lint-fix-progress.sh — stop lint-fix when a fix round changes nothing (#3667).
#
# lint-fix.wf loops lint-fix-impl → reanalyze-lint. When lint fails for a reason
# the agent can't fix (a config error, say), every round leaves the tree as it
# was, reanalyze-lint fails the same way, and the loop used to end on an opaque
# "reached max_iterations". This script takes a fingerprint of the worktree
# before each lint-fix-impl and compares it after reanalyze-lint, so the loop
# stops at the first round that changed nothing, with the agent's explanation
# and the lint failure in the step error.
#
# The fingerprint covers HEAD, the uncommitted changes to tracked files
# (`git diff HEAD --binary`) and the untracked, non-ignored files with their
# content hashes, so an edit the agent forgot to commit still counts as a change
# (analyze-lint reads the working tree).
#
# LINT_FIX_MODE=snapshot (the `lint-fix-snapshot` step, just before
#   lint-fix-impl): emits no markers and passes the latest analyze-lint /
#   reanalyze-lint context through verbatim, because this step's context becomes
#   lint-fix-impl's {{prior_context}}, which must still be the lint failure. The
#   fingerprint and HEAD ride along as extra FLOW_OUTPUT fields. Always exits 0.
# LINT_FIX_MODE=check (the `lint-fix-progress` step, after reanalyze-lint when
#   lint still fails): compares the current fingerprint with the latest
#   lint-fix-snapshot's. Changed → no markers, exit 0, and the `while` goes on
#   (in its third and last round, it then fails on max_iterations).
#   Unchanged → the explanation on stderr (the step error, as in fail-verify.sh)
#   and exit 1, which fails the lint-fix child and so the caller's step. A
#   missing snapshot (a run resumed from before this change) or malformed input
#   never fails the run in a new way: exit 0.
# LINT_FIX_MODE=done (the `lint-fix-done` step, after the loop): emits the marker
#   lint_fixed, which a caller reads as lint-fix.lint_fixed (a call's markers are
#   those of the child's last step). verify.wf runs the formatter on it (#4113).
#   Needs no PRIOR_CONTEXTS. Always exits 0.
#
# After a stop, fix the cause (commit any change you make to tracked files in the worktree)
# and resume the root run with --from-step set to its own step that was running when it
# stopped, which is the outermost call that led to the stop:
# workflow:verify for ticket-to-pr's own verify, workflow:iterate-pr when the stop was inside
# iterate-pr. That step starts fresh, even when the worktree didn't change. A run of lint-fix
# itself has no such call: --from-step analyze-lint, its first step (a run of verify itself:
# workflow:lint-fix). Under verify-and-merge, push the fix and start a new run instead.
#
# Env: LINT_FIX_MODE (snapshot | check | done), PRIOR_CONTEXTS (JSON array of
# {step, iteration, context, structured_output, ...}; or PRIOR_CONTEXTS_FILE, a file holding it,
# when it is too large for the environment, #4413).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# A file that can't be read fails the step: the history is there but unknown.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || {
  echo "lint-fix-progress: PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the earlier lint fixes aren't known, so progress can't be judged" >&2
  exit 1
}

emit() {
  # $1 = markers JSON, $2 = context, $3 = extra fields JSON object
  local extra="${3:-}"
  [ -n "${extra}" ] || extra='{}'
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --argjson markers "$1" --arg ctx "$2" --argjson extra "${extra}" \
    '{markers: $markers, context: $ctx} + $extra'
  echo "<<<END_FLOW_OUTPUT>>>"
}

# The worktree fingerprint, or nothing outside a git work tree.
fingerprint() {
  git rev-parse --is-inside-work-tree >/dev/null 2>&1 || return 0
  {
    echo "HEAD $(git rev-parse HEAD 2>/dev/null || echo none)"
    git diff HEAD --binary 2>/dev/null
    git ls-files --others --exclude-standard -z 2>/dev/null |
      while IFS= read -r -d '' f; do
        printf '%s %s\n' "$(git hash-object -- "$f" 2>/dev/null)" "$f"
      done
  } | git hash-object --stdin
}

# prior_field JQ — evaluate JQ over PRIOR_CONTEXTS, printing "" on any error.
prior_field() {
  printf '%s' "${PRIOR_CONTEXTS}" | jq -r "
    def so: (.structured_output | if type == \"string\" then (try fromjson catch null) else . end);
    def entries(\$s): [.[]? | select(type == \"object\" and .step == \$s)];
    $1 // \"\"" 2>/dev/null || true
}

lint_context() {
  prior_field '([.[]? | select(type == "object" and (.step == "analyze-lint" or .step == "reanalyze-lint"))] | last | .context)'
}

mode="${LINT_FIX_MODE:-}"

if [ "${mode}" = "done" ]; then
  emit '["lint_fixed"]' "lint-fix fixed the lint errors; lint passes."
  exit 0
fi

current=$(fingerprint)

case "${mode}" in
  snapshot)
    head=$(git rev-parse HEAD 2>/dev/null || true)
    extra=$(jq -cn --arg fp "${current}" --arg head "${head}" '{fingerprint: $fp, head: $head}')
    emit '[]' "$(lint_context)" "${extra}"
    exit 0
    ;;
  check)
    ;;
  *)
    echo "lint-fix-progress.sh: LINT_FIX_MODE must be snapshot, check or done, got [${mode}]" >&2
    exit 1
    ;;
esac

relint=$(prior_field '(entries("reanalyze-lint") | last | .context)')
previous=$(prior_field '(entries("lint-fix-snapshot") | last | so | .fingerprint? // "")')

if [ -z "${previous}" ] || [ -z "${current}" ]; then
  emit '[]' "No lint-fix snapshot to compare with; continuing.
${relint}"
  exit 0
fi

if [ "${previous}" != "${current}" ]; then
  emit '[]' "lint-fix-impl changed the tree; lint still fails, next round.
${relint}"
  exit 0
fi

iteration=$(prior_field '(entries("lint-fix-impl") | last | .iteration | if type == "number" then . + 1 else null end)')
said=$(prior_field '(entries("lint-fix-impl") | last | .context)')

echo "lint-fix stopped: lint-fix-impl made no change in round ${iteration:-?} while lint still fails, so another round would retry the same tree." >&2
echo "lint-fix-impl said: ${said:-(no context)}" >&2
echo "Lint failure: ${relint:-(reanalyze-lint gave no context)}" >&2
echo "To continue: fix the cause (in the worktree or the repo's verify config; commit any change you make to tracked files in the worktree), then resume the root run (conductor_resume_run, from_step) with --from-step set to its own step that was running when it stopped: the outermost call that led here." >&2
echo "  for example: --from-step workflow:verify (ticket-to-pr's own verify), --from-step workflow:iterate-pr (inside iterate-pr)" >&2
echo "  a run of lint-fix itself: --from-step analyze-lint; of verify itself: --from-step workflow:lint-fix" >&2
echo "  Under verify-and-merge, push the fix and start a new run instead." >&2
exit 1

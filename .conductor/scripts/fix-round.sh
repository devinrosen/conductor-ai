#!/usr/bin/env bash
# fix-round.sh — prepare-merge, after the review of a head that changed (#4655): does the workflow's
# one iterate-pr call run? It goes by check-pr-ready's last marker in PRIOR_CONTEXTS:
#   base_merged                     iterate-pr reviews the merge itself, and fixes what it finds
#   needs_rereview, base_conflicts  the review has run: iterate-pr runs when it has a finding to fix
#   none of them                    the head is as it was reviewed; nothing to do, and gh isn't called
#
# A finding to fix: the standing review is on the PR's head, isn't All Clear, lists blocking findings
# that nobody accepted, and the merge gate won't ask a person about them. The merge check's own facts
# and rules say so (lib-pr-facts.sh, lib-pr-ready.sh), so the gate's rule has no copy here: with
# ASK_SIGN_OFF it asks about removed or flipped tests (#4301) and about accepted findings whose code
# changed (#4520), and an agent must not rewrite what a person decides about.
#
# Emits:
#   new_head        the marker for the wait and the recheck
#   fix_round       the marker for iterate-pr
#   post_conflict   "true" after base_conflicts, else "false": the recheck's POST_CONFLICT
# When the PR, the facts or the decision can't be read it warns and emits no fix_round: the recheck
# still refuses a review that blocks. Never sign_off_findings: merge-gate and record-prepared read the
# last step that has it, which must be a check-pr-ready.
#
# Env: PRIOR_CONTEXTS (the engine's JSON array of earlier step results), PR_NUMBER, ASK_SIGN_OFF,
# WORKFLOW_RUN_ID, TICKET_SOURCE_ID, TRUSTED_REVIEW_BOTS, DRY_RUN, as check-pr-ready.sh has them.
# Exit 0 on any input. Bash 3.2 compatible.
# shellcheck disable=SC2034 # the step's inputs are read by lib-pr-facts.sh
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)"
# shellcheck source=lib-review-pipeline.sh
source "$(lib_path lib-review-pipeline.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-pr-facts.sh
source "$(lib_path lib-pr-facts.sh)"
# shellcheck source=lib-pr-ready.sh
source "$(lib_path lib-pr-ready.sh)"

POST_CONFLICT=false

finish() { # MARKERS(JSON) CONTEXT
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --arg c "$2" --arg p "${POST_CONFLICT}" '{markers: $m, context: $c, post_conflict: $p}')"
  exit 0
}
# lib-pr-ready.sh ends with this when it can't decide.
fail() {
  echo "Warning: fix-round: $(printf '%s' "$*" | tr '\r\n' '  '); no fix round" >&2
  finish '["new_head"]' "Whether the review has a finding to fix could not be read; no fix round (the recheck still refuses a review that blocks)."
}

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=UNREADABLE
if [ "${PRIOR_CONTEXTS}" = UNREADABLE ] || ! MARKER=$(jq -r '
    [.[] | select(.step == "check-pr-ready")] | last | .markers // []
    | map(select(. == "base_merged" or . == "needs_rereview" or . == "base_conflicts")) | first // ""' \
    <<<"${PRIOR_CONTEXTS:-[]}" 2>/dev/null); then
  # There may have been a conflict, and then no earlier sign-off counts.
  POST_CONFLICT=true
  fail "PRIOR_CONTEXTS could not be read"
fi

case "${MARKER}" in
  base_merged) finish '["new_head","fix_round"]' "The base was merged in: iterate-pr reviews the merge and fixes what it finds." ;;
  base_conflicts) POST_CONFLICT=true ;;
  needs_rereview) ;;
  *) finish '[]' "The head is the one check-pr-ready read; no review and no fix round." ;;
esac

# As the recheck asks: nothing is started again, and a base that moved is merge-prepared's.
CONFIRM=false SIGNED_OFF=false SIGNED_OFF_SHA="" AFTER_GATE=false
AUTO_REREVIEW=false WAIT_FOR_CHECKS=false DEFER_BASE=true
ASK_SIGN_OFF="${ASK_SIGN_OFF:-false}"
DRY_RUN="${DRY_RUN:-false}"
RECIPE_PATH="${RECIPE_PATH:-.conductor/verify-recipe.md}"

[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "PR_NUMBER is not a number: '${PR_NUMBER:-}'"
facts_start || fail "could not create a temporary directory"
gather_facts "${PR_NUMBER}"
held_ok pr || fail "could not read PR #${PR_NUMBER}: $(held_error pr)"
decide
for f in pr review acceptance; do
  why=$(unread "${f}")
  [ -z "${why}" ] || fail "${why}"
done

if [ "$(fact '.acceptance == null and .review.covers_head.kind == "exact" and .review.overall_approved == false
    and (.review.blocking_findings | length) > 0')" != true ]; then
  finish '["new_head"]' "The review of the new head has no finding to fix."
fi
if [ "$(decided '[.ask[]? | select(.kind == "removed_test" or .kind == "accepted_finding")] | length')" -gt 0 ]; then
  finish '["new_head"]' "The review of the new head is blocked only by findings the merge gate asks a person about; no fix round."
fi
finish '["new_head","fix_round"]' "The review of the new head has $(fact '.review.blocking_findings | length') blocking finding(s): one iterate-pr round fixes them."

#!/usr/bin/env bash
# select-reviewers.sh — which reviewers a review-pr run (or a reviewer hook) runs (#3720).
#
# review-pr's `select-reviewers` step (CARRY=true), and a hook-reviewers workflow's own
# selection step (CARRY unset). Never name the hook's step select-reviewers: the aggregator
# reads the last select-reviewers entry for the carried reviewers. Never name either review-*:
# aggregate-reviews.sh counts every review-* step as a reviewer.
#
# Env:
#   ONLY_REVIEWERS       review-pr's only_reviewers input (or the hook's): reviewer step names,
#                        comma- or space-separated. Empty, or an unfilled {{…}}: full mode.
#   REVIEWERS            the reviewer steps the calling workflow owns, space-separated, each
#                        `step` (always runs) or `step:detect-step.marker` (runs when the latest
#                        detect-step entry in PRIOR_CONTEXTS has that marker).
#   PRIOR_CONTEXTS       the engine's prior_contexts JSON array (for the detect markers).
#   CARRY                "true" in review-pr: carry the other reviewers from the latest
#                        conductor review, after checking it can be carried (below).
#   PR_NUMBER, TRUSTED_REVIEW_BOTS  (CARRY only) which PR, and the bot logins whose reviews
#                        are trusted (lib-trusted-review.sh).
#
# Full mode (no ONLY_REVIEWERS, or the carry check fails): marker run_<step> (each "-" as
# "_") for every REVIEWERS entry whose gate holds; no subset or skip_* marker, so review-pr
# runs its reviewers as it always has. Exports selected_reviewers "" and carried_reviewers [].
#
# The carry check (CARRY=true): the latest conductor review on the PR (formal review or review
# comment, lib-review-delivery.sh) is not dismissed, is from a trusted author, is on HEAD
# (commit_id == git rev-parse HEAD: carried results count only on the commit they reviewed),
# has a readable conductor-review-data payload and is not incomplete. Any failure, including a
# failed gh call, gives full mode with a context naming the reason. Never fails the step.
#
# Subset mode: selected = ONLY_REVIEWERS plus every reviewer still blocking in that review's
# payload (blocking_findings' reviewer and also_raised_by), so a carried reviewer is always an
# approval. A blocking reviewer that isn't a reviewer step gives full mode. Carried = the
# payload's reviewed_by names whose step isn't selected. Markers: subset; run_<step> for each
# selected REVIEWERS entry and skip_<step> for each other one (the selected ones run whatever
# the detect steps say: they ran on this same commit in the disputed review); skip_hooks when
# every selected step is in REVIEWERS (no hook reviewer is wanted). Exports selected_reviewers
# (comma-separated, for the hook's only_reviewers), carried_reviewers (display names),
# carried_review_id and carried_head (8 characters).
#
# Hook mode (CARRY not "true"): no GitHub check, nothing carried; with ONLY_REVIEWERS the
# markers are subset, run_<step> for the selected REVIEWERS entries and skip_<step> for the rest.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-reviewers.sh
source "$(lib_path lib-reviewers.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413). A file that
# can't be read counts as no history, as unreadable JSON does; the helper says why on stderr.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || PRIOR_CONTEXTS=""
if [ -z "${PRIOR_CONTEXTS}" ] || ! jq -e 'type == "array"' >/dev/null 2>&1 <<< "${PRIOR_CONTEXTS}"; then
  PRIOR_CONTEXTS="[]"
fi

# REVIEWERS as a JSON array of {step, gate_step, marker}.
# shellcheck disable=SC2086  # word splitting of the space-separated list is intended
REVIEWER_TABLE=$(printf '%s\n' ${REVIEWERS:-} | jq -R -s -c '
  [ split("\n")[] | select(. != "")
    | (split(":")) as $p
    | {step: $p[0],
       gate_step: (($p[1] // "") | split(".")[0] // ""),
       marker: (($p[1] // "") | split(".")[1:] | join("."))} ]')

marker_name() { printf '%s' "$1" | tr '-' '_'; }

# emit_full CONTEXT — full mode: run_<step> for each entry whose gate holds.
emit_full() {
  # PRIOR_CONTEXTS on stdin: it can be too large for an argument.
  jq -c --argjson table "${REVIEWER_TABLE}" --arg context "$1" '
    . as $all
    | def gate_holds($e):
      if $e.gate_step == "" then true
      else ([ $all[] | select(.step == $e.gate_step) ] | last // null
            | if . == null then false else ((.markers // []) | index($e.marker) != null) end)
      end;
    {markers: [ $table[] | select(gate_holds(.)) | "run_" + (.step | gsub("-"; "_")) ],
     context: $context, selected_reviewers: "", carried_reviewers: [],
     carried_review_id: "", carried_head: ""}' <<< "${PRIOR_CONTEXTS}" \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

# emit_subset SELECTED_JSON CARRIED_JSON REVIEW_ID HEAD8 CONTEXT
emit_subset() {
  jq -cn --argjson table "${REVIEWER_TABLE}" --argjson sel "$1" --argjson carried "$2" \
    --arg id "$3" --arg head "$4" --arg context "$5" '
    ([ $table[].step ]) as $own
    | {markers: (["subset"]
        + [ $table[] | .step as $s
            | (if ($sel | index($s)) != null then "run_" else "skip_" end) + ($s | gsub("-"; "_")) ]
        + (if all($sel[]; . as $x | ($own | index($x)) != null) then ["skip_hooks"] else [] end)),
       context: $context, selected_reviewers: ($sel | join(",")), carried_reviewers: $carried,
       carried_review_id: $id, carried_head: $head}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 0
}

ONLY="${ONLY_REVIEWERS:-}"
if [ -z "${ONLY//[[:space:],]/}" ] || [[ "${ONLY}" == *"{{"* ]]; then
  emit_full "No reviewer subset requested; running every reviewer."
fi

# The requested steps as a JSON array; any entry that isn't a reviewer step gives full mode.
REQUESTED=$(printf '%s' "${ONLY}" | jq -R -s -c "$(reviewers_jq)"'
  [ splits("[,\\s]+") | select(. != "") ] | unique
  | {steps: ., bad: [ .[] | select(is_reviewer_step | not) ]}')
BAD=$(jq -r '.bad | join(", ")' <<< "${REQUESTED}")
if [ -n "${BAD}" ]; then
  emit_full "only_reviewers names ${BAD}, which is not a reviewer step; running every reviewer."
fi
REQUESTED_STEPS=$(jq -c '.steps' <<< "${REQUESTED}")

if [ "${CARRY:-}" != "true" ]; then
  emit_subset "${REQUESTED_STEPS}" "[]" "" "" "Running only the selected reviewers: $(jq -r 'join(", ")' <<< "${REQUESTED_STEPS}")."
fi

# --- the carry check ---------------------------------------------------------
# pr_number is injected only when the branch has a PR; not a declared input (#3454).
if [ -z "${PR_NUMBER:-}" ] || [[ "${PR_NUMBER}" == *"{{"* ]]; then
  PR_NUMBER=$(gh pr view --json number -q .number 2>/dev/null || true)
fi
if ! [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]]; then
  emit_full "No PR number, so the disputed review can't be carried; running the full review."
fi
OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner 2>/dev/null || true)
if [ -z "${OWNER_REPO}" ] || ! REVIEWS=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}" 2>/dev/null); then
  emit_full "Could not read the PR's reviews, so the disputed review can't be carried; running the full review."
fi
LATEST=$(jq -c '[.[] | select((.body // "") | contains("<!-- conductor-review -->"))]
  | sort_by(.submitted_at) | last // empty' <<< "${REVIEWS}" 2>/dev/null || true)
if [ -z "${LATEST}" ]; then
  emit_full "No earlier conductor review on PR #${PR_NUMBER} to carry; running the full review."
fi
REVIEW_ID=$(jq -r '.id // "" | tostring' <<< "${LATEST}")
REVIEW_SHA=$(jq -r '.commit_id // ""' <<< "${LATEST}")
if [ "$(jq -r '.state // ""' <<< "${LATEST}")" = "DISMISSED" ]; then
  emit_full "The disputed review (${REVIEW_SHA:0:8}) was dismissed; running the full review."
fi
if ! jq -e --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq) trusted_author(\$bots)" >/dev/null <<< "${LATEST}"; then
  emit_full "The disputed review (${REVIEW_SHA:0:8}) is not from a trusted author; running the full review."
fi
HEAD_SHA=$(git rev-parse HEAD 2>/dev/null || true)
if [ -z "${HEAD_SHA}" ] || [ "${REVIEW_SHA}" != "${HEAD_SHA}" ]; then
  emit_full "HEAD moved since the disputed review (${REVIEW_SHA:0:8} → ${HEAD_SHA:0:8}); running the full review."
fi
PAYLOAD=$(jq -c "$(review_payload_jq)" <<< "${LATEST}" 2>/dev/null || true)
if [ -z "${PAYLOAD}" ]; then
  emit_full "The disputed review (${REVIEW_SHA:0:8}) has no readable review data; running the full review."
fi
if [ "$(jq -r '.incomplete // false' <<< "${PAYLOAD}")" = "true" ]; then
  emit_full "The disputed review (${REVIEW_SHA:0:8}) was incomplete; running the full review."
fi

# Selected: the requested steps plus every reviewer still blocking; carried: the rest of
# reviewed_by.
SELECTION=$(jq -c --argjson req "${REQUESTED_STEPS}" "$(reviewers_jq)"'
  . as $p
  | [ ($p.blocking_findings // [])[]? | objects | (.reviewer // empty), ((.also_raised_by // [])[]?)
    | strings | select(. != "") ] | unique as $blocking
  | [ $blocking[] | {name: ., step: reviewer_step} ] as $bsteps
  | ($req + [ $bsteps[].step | select(. != "") ] | unique) as $sel
  | [ (($p.reviewed_by // "") | tostring | split(","))[] | gsub("^\\s+|\\s+$"; "") | select(. != "")
      | {name: ., step: reviewer_step} | .step as $s | select($s != "" and ($sel | index($s)) == null) | .name ]
    | unique as $carried
  | {selected: $sel, carried: $carried,
     forced: ([ $bsteps[].step | . as $s | select($s != "" and ($req | index($s)) == null) ] | unique),
     unmapped: [ $bsteps[] | select(.step == "") | .name ]}' <<< "${PAYLOAD}" 2>/dev/null || true)
if [ -z "${SELECTION}" ]; then
  emit_full "Could not read the disputed review's reviewers; running the full review."
fi
UNMAPPED=$(jq -r '.unmapped | join(", ")' <<< "${SELECTION}")
if [ -n "${UNMAPPED}" ]; then
  emit_full "The disputed review has blocking findings from ${UNMAPPED}, which is no reviewer step; running the full review."
fi
SELECTED=$(jq -c '.selected' <<< "${SELECTION}")
CARRIED=$(jq -c '.carried' <<< "${SELECTION}")
FORCED=$(jq -r '.forced | join(", ")' <<< "${SELECTION}")
CONTEXT="Re-reviewing only $(jq -r 'join(", ")' <<< "${SELECTED}") on ${HEAD_SHA:0:8}"
[ -n "${FORCED}" ] && CONTEXT="${CONTEXT} (${FORCED} still blocking)"
CONTEXT="${CONTEXT}; carrying $(jq -r 'if length == 0 then "no reviewer" else join(", ") end' <<< "${CARRIED}") from review ${REVIEW_ID}."
emit_subset "${SELECTED}" "${CARRIED}" "${REVIEW_ID}" "${HEAD_SHA:0:8}" "${CONTEXT}"

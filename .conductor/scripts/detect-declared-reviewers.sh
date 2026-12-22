#!/usr/bin/env bash
# detect-declared-reviewers.sh — which reviewers declared in `[[review.reviewers]]` of
# .conductor/pipeline.toml a review runs (#3899).
#
# A repo's hook-reviewers workflow runs it once, as the step detect-declared-reviewers, and
# guards each declared reviewer's call with its marker:
#   call review-x { retries = 1  if = "detect-declared-reviewers.run_review_x" }
# inside its `parallel` block. A `call` outside one takes no `if` key; guard it with a block:
#   if detect-declared-reviewers.run_review_x { call review-x { retries = 1 } }
# Never name the step review-*: aggregate-reviews.sh counts every review-* step as a reviewer.
#
# Env:
#   BASE_BRANCH, SCOPE, SINCE  the reviewed range (lib-diff-range.sh): the commits since the last
#                              review in an incremental review, else the whole PR.
#   SCOPE_PATHS                optional: the files an incremental review is limited to, a JSON
#                              array (lib-diff-range.sh, #4211). Empty or unfilled: no limit.
#   ONLY_REVIEWERS             hook-reviewers' only_reviewers input: the reviewer steps selected in
#                              a disputed-only re-review (#3720), comma- or space-separated.
#                              Empty, or an unfilled {{…}}: decide from the changed files.
#
# Emits one marker, run_<agent> (each "-" as "_"), for each reviewer to run:
#   - with ONLY_REVIEWERS: the declared reviewers it names, whether or not their paths match, as
#     select-reviewers.sh does. A name that isn't a reviewer step: decide from the changed files.
#   - otherwise: the reviewers with a changed file matching their paths, which `conductor pipeline
#     changed --reviewers` decides (conductor 0.35.0 or later).
#   - when the changed files can't be listed: every declared reviewer, as [[test_when]] runs every
#     suite then.
# Without declarations it emits no marker and succeeds. When the declarations can't be read (an
# invalid pipeline.toml, an older conductor) the step fails: skipping reviewers nobody can name
# would pass the review without them.
# Bash 3.2 compatible.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-diff-range.sh
source "$(lib_path lib-diff-range.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-reviewers.sh
source "$(lib_path lib-reviewers.sh)"

# The directory whose pipeline.toml applies: the worktree, or the repo when the worktree has no
# .conductor/ (conductor's own layer rule; CONDUCTOR_PIPELINE_REPO is <repo>/.conductor).
REPO_DIR="."
if [ ! -d .conductor ] && [ -n "${CONDUCTOR_PIPELINE_REPO:-}" ]; then
  REPO_DIR=$(dirname "${CONDUCTOR_PIPELINE_REPO}")
fi

tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/detect-declared.XXXXXX")
trap 'rm -rf "$tmp_dir"' EXIT

# match_reviewers FILE — set MATCHED to the `reviewers` array of `pipeline changed --reviewers`
# for the changed paths in FILE, one per line. Ends the script when it can't be had. It takes a
# file, not stdin: pipeline_conductor may run a second binary, which would find stdin consumed.
match_reviewers() {
  if ! pipeline_conductor pipeline changed --reviewers --repo "${REPO_DIR}" --paths "$1"; then
    if pipeline_conductor_unavailable; then
      echo "ERROR: \`${PC_CMD_TEXT}\` has no \`pipeline changed\` (conductor older than 0.35.0; run ./install-cli.sh): ${PC_ERR}" >&2
    else
      echo "ERROR: could not read the declared reviewers (\`${PC_CMD_TEXT} pipeline changed\` exit ${PC_RC}): ${PC_ERR}" >&2
    fi
    exit 1
  fi
  if ! MATCHED=$(jq -ce '.reviewers | arrays' <<< "${PC_OUT}"); then
    echo "ERROR: \`${PC_CMD_TEXT} pipeline changed --reviewers\` printed no reviewer list: ${PC_OUT}" >&2
    exit 1
  fi
}

# emit REVIEWERS_JSON CONTEXT — the markers of those reviewers.
emit() {
  echo "<<<FLOW_OUTPUT>>>"
  jq -c --arg ctx "$2" '{markers: map(.marker), context: $ctx}' <<< "$1"
  echo "<<<END_FLOW_OUTPUT>>>"
}

names() { jq -r 'map(.agent) | join(", ")' <<< "$1"; }

# The declarations first, against no paths: without any, nothing below can matter, so a repo that
# declares none never fails or warns about its diff.
: > "${tmp_dir}/none"
match_reviewers "${tmp_dir}/none"
DECLARED="${MATCHED}"
if [ "${DECLARED}" = "[]" ]; then
  emit '[]' "No reviewers are declared in [[review.reviewers]]."
  exit 0
fi

ONLY="${ONLY_REVIEWERS:-}"
if [ -n "${ONLY//[[:space:],]/}" ] && [[ "${ONLY}" != *"{{"* ]]; then
  REQUESTED=$(printf '%s' "${ONLY}" | jq -R -s -c "$(reviewers_jq)"'
    [ splits("[,\\s]+") | select(. != "") ]
    | {steps: ., bad: [ .[] | select(is_reviewer_step | not) ]}')
  BAD=$(jq -r '.bad | join(", ")' <<< "${REQUESTED}")
  if [ -z "${BAD}" ]; then
    SELECTED=$(jq -c --argjson req "${REQUESTED}" \
      'map(select(.agent as $a | $req.steps | index($a) != null))' <<< "${DECLARED}")
    if [ "${SELECTED}" = "[]" ]; then
      emit '[]' "None of the declared reviewers is selected for this re-review."
    else
      emit "${SELECTED}" "Running only the selected declared reviewers: $(names "${SELECTED}")."
    fi
    exit 0
  fi
  echo "only_reviewers names ${BAD}, which is not a reviewer step; deciding from the changed files." >&2
fi

# --no-renames: a file moved out of a declared path must list its old path too.
# Both calls stay in the condition: set -e would end the script on a failed diff.
if ! { resolve_diff_range && changed_files_to "${tmp_dir}/changed.z" --no-renames; }; then
  echo "WARNING: could not list the changed files; running every declared reviewer." >&2
  emit "${DECLARED}" "Could not list the changed files, so every declared reviewer runs: $(names "${DECLARED}")."
  exit 0
fi
tr '\0' '\n' < "${tmp_dir}/changed.z" > "${tmp_dir}/changed"

match_reviewers "${tmp_dir}/changed"
RUN=$(jq -c 'map(select(.matched))' <<< "${MATCHED}")
if [ "${RUN}" = "[]" ]; then
  emit '[]' "No declared reviewer's paths match ${DIFF_DESC}."
else
  DETAIL=$(jq -r 'map(.agent + " (" + (.files | join(", ")) + ")") | join("; ")' <<< "${RUN}")
  emit "${RUN}" "Declared reviewers triggered by ${DIFF_DESC}: ${DETAIL}"
fi

#!/usr/bin/env bash
# release-done.sh — the `release` workflow's last step (#3842): says what was merged and prints
# the steps left to do by hand, so the run's final context is the checklist.
#
# The steps are the `[release] after_merge` lines (check-release-ready's release_after_merge,
# `{version}` already replaced) and each `release_manual_step` a hook exported, in that order.
# With neither, the generic step: close the milestone if it is still open. The worktree the
# run used is always last, since the run itself is still in it.
#
# First, unless it is a dry run, it runs `conductor tickets sync <REPO_SLUG>` (#4574): the
# hook-release-after-merge has run, which is where a repo closes its milestone, and the sync also
# asks the API server to sync the milestones, so the apps stop showing it as ready to release. A
# failed sync, or no conductor on PATH, prints a warning and the release still succeeds. Without
# REPO_SLUG (an older caller) there is no sync.
#
# Env: REPO_SLUG (conductor's slug of the repo), VERSION, PR_NUMBER, PR_URL, MERGE_COMMIT, DEFAULT_BRANCH, MILESTONE (resolved, "" for
#      none), AFTER_MERGE (newline-separated), PRIOR_CONTEXTS, DRY_RUN.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
VERSION=$(clean VERSION)
PR_NUMBER=$(clean PR_NUMBER)
PR_URL=$(clean PR_URL)
MERGE_COMMIT=$(clean MERGE_COMMIT)
DEFAULT_BRANCH=$(clean DEFAULT_BRANCH)
MILESTONE=$(clean MILESTONE)
AFTER_MERGE=$(clean AFTER_MERGE)
DRY_RUN=$(clean DRY_RUN)
REPO_SLUG=$(clean REPO_SLUG)
# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || { echo "release: PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read" >&2; exit 1; }

# stdout stays the checklist and the FLOW_OUTPUT: the sync writes to stderr.
if [ -n "${REPO_SLUG}" ]; then
  if [ "${DRY_RUN}" = "true" ]; then
    echo "[dry run] would run: conductor tickets sync ${REPO_SLUG}" >&2
  elif ! conductor tickets sync "${REPO_SLUG}" >&2; then
    echo "warning: conductor tickets sync ${REPO_SLUG} failed; the apps may show the milestone as open for up to 5 minutes" >&2
  fi
fi

STEPS=""
add() { [[ "$1" =~ [^[:space:]] ]] && STEPS="${STEPS:+${STEPS}
}$(release_flat "$1")"; return 0; }
while IFS= read -r line; do add "${line}"; done <<< "${AFTER_MERGE}"
while IFS= read -r line; do add "${line}"; done < <(release_manual_steps "${PRIOR_CONTEXTS:-[]}")
if [ -z "${STEPS}" ] && [ -n "${MILESTONE}" ]; then
  add "Close the milestone ${MILESTONE} if it is still open."
fi
add "Remove this run's worktree: conductor worktree delete (or conductor worktree cleanup)."

if [ "${DRY_RUN}" = "true" ]; then
  HEAD_LINE="[dry run] Release ${VERSION:-?} was not merged."
else
  HEAD_LINE="Release ${VERSION} is merged into ${DEFAULT_BRANCH:-the default branch}: PR #${PR_NUMBER}${PR_URL:+ (${PR_URL})}${MERGE_COMMIT:+, merge commit ${MERGE_COMMIT:0:7}}."
fi
LIST=$(awk '{ printf "%d. %s\n", NR, $0 }' <<< "${STEPS}")
echo "${HEAD_LINE}"
echo
echo "Left to do by hand:"
printf '%s\n' "${LIST}"

jq -n --arg c "${HEAD_LINE}
Left to do by hand:
${LIST}" --arg s "${STEPS}" '{markers: [], context: $c, release_steps_left: $s}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

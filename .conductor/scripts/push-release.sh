#!/usr/bin/env bash
# push-release.sh — the `release` workflow's push (#3842): puts the tested tree, with the version
# commit a hook made, on the release branch.
#
# The worktree's own branch is never pushed: HEAD goes to refs/heads/<release branch> as a
# fast-forward, with --force-with-lease on START_SHA, the origin tip check-release-ready tested.
#   - origin/<release> is HEAD already: nothing to push (a resume, or no version commit).
#   - origin/<release> is START_SHA: push HEAD (refused by git if anyone pushed meanwhile).
#   - anything else refuses: the tests ran on a tree that is no longer the branch.
# HEAD must descend from START_SHA and the tracked files must be committed.
#
# Env: RELEASE_BRANCH, START_SHA (check-release-ready's), DRY_RUN ("true" prints the push).
# Emits release_head_sha (HEAD), the head the release PR must have.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"

refuse() { printf 'FLOW_STOP: release not pushed: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
RELEASE=$(clean RELEASE_BRANCH)
START_SHA=$(clean START_SHA)
DRY_RUN=$(clean DRY_RUN)
[[ "${RELEASE}" == release/* ]] || fail "no valid release branch (got '${RELEASE}')"
[[ "${START_SHA}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid start SHA (got '${START_SHA}')"

[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || refuse "the worktree has uncommitted changes after the version step; a version hook must commit what it changes: $(dirty_files --untracked-files=no)"
HEAD_SHA=$(git rev-parse HEAD)
git merge-base --is-ancestor "${START_SHA}" HEAD \
  || refuse "HEAD (${HEAD_SHA:0:7}) doesn't contain the tested commit ${START_SHA:0:7}"
git fetch --quiet origin "${RELEASE}" || fail "could not fetch ${RELEASE} from origin"
ORIGIN_SHA=$(git rev-parse "origin/${RELEASE}") || fail "no origin/${RELEASE}"

emit() { # CONTEXT
  jq -n --arg c "$1" --arg h "${HEAD_SHA}" '{markers: [], context: $c, release_head_sha: $h}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if [ "${ORIGIN_SHA}" = "${HEAD_SHA}" ]; then
  emit "${RELEASE} is already at ${HEAD_SHA:0:7}; nothing to push."
  exit 0
fi
[ "${ORIGIN_SHA}" = "${START_SHA}" ] \
  || refuse "origin/${RELEASE} moved from the tested ${START_SHA:0:7} to ${ORIGIN_SHA:0:7} during the run; run the release again"

COUNT=$(git rev-list --count "${START_SHA}..HEAD")
if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would run: git push --force-with-lease=${RELEASE}:${START_SHA} origin HEAD:refs/heads/${RELEASE}" >&2
  emit "[dry run] would push ${COUNT} commit(s) to ${RELEASE} (${HEAD_SHA:0:7}); nothing pushed."
  exit 0
fi
git push --quiet --force-with-lease="${RELEASE}:${START_SHA}" origin "HEAD:refs/heads/${RELEASE}" \
  || refuse "git push to ${RELEASE} failed; someone may have pushed to it during the run"
emit "Pushed ${COUNT} commit(s) to ${RELEASE}: now at ${HEAD_SHA:0:7}."

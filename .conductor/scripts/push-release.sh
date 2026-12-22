#!/usr/bin/env bash
# push-release.sh — the `release` workflow's push (#3842): puts the tested tree, with the version
# commit a hook made, on the release branch.
#
# The worktree's own branch is never pushed: HEAD goes to refs/heads/<release branch> as a
# fast-forward, with --force-with-lease on the origin tip the tests ran on: TESTED_SHA, which
# record-release-tested records after the tests (#4258), so a resume after a fix merged into the
# branch leases on the tip that was tested. Without it (a run whose record step never ran), the
# lease falls back to START_SHA, the tip check-release-ready read at the start.
#   - origin/<release> is HEAD already: nothing to push (a resume, or no version commit).
#   - origin/<release> is the lease: push HEAD (refused by git if anyone pushed meanwhile).
#   - anything else refuses: the branch moved after the tests, and a resume can't test it.
# HEAD must descend from the lease and the tracked files must be committed.
#
# Env: RELEASE_BRANCH, TESTED_SHA (record-release-tested's), START_SHA (check-release-ready's, the
# fallback), DRY_RUN ("true" prints the push).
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
TESTED_SHA=$(clean TESTED_SHA)
DRY_RUN=$(clean DRY_RUN)
[[ "${RELEASE}" == release/* ]] || fail "no valid release branch (got '${RELEASE}')"
LEASE_SHA="${TESTED_SHA:-${START_SHA}}"
if [ -n "${TESTED_SHA}" ]; then
  [[ "${LEASE_SHA}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid tested SHA (got '${LEASE_SHA}')"
else
  [[ "${LEASE_SHA}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid start SHA (got '${LEASE_SHA}')"
fi

[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || refuse "the worktree has uncommitted changes after the version step; a version hook must commit what it changes: $(dirty_files --untracked-files=no)"
HEAD_SHA=$(git rev-parse HEAD)
git merge-base --is-ancestor "${LEASE_SHA}" HEAD \
  || refuse "HEAD (${HEAD_SHA:0:7}) doesn't contain the tested commit ${LEASE_SHA:0:7}"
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
[ "${ORIGIN_SHA}" = "${LEASE_SHA}" ] \
  || refuse "origin/${RELEASE} moved from the tested ${LEASE_SHA:0:7} to ${ORIGIN_SHA:0:7} after the tests ran; a resume can't test the new tip, run the release again"

COUNT=$(git rev-list --count "${LEASE_SHA}..HEAD")
if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would run: git push --force-with-lease=${RELEASE}:${LEASE_SHA} origin HEAD:refs/heads/${RELEASE}" >&2
  emit "[dry run] would push ${COUNT} commit(s) to ${RELEASE} (${HEAD_SHA:0:7}); nothing pushed."
  exit 0
fi
git push --quiet --force-with-lease="${RELEASE}:${LEASE_SHA}" origin "HEAD:refs/heads/${RELEASE}" \
  || refuse "git push to ${RELEASE} failed; someone may have pushed to it during the run"
emit "Pushed ${COUNT} commit(s) to ${RELEASE}: now at ${HEAD_SHA:0:7}."

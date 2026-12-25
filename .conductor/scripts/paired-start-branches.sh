#!/usr/bin/env bash
# paired-start-branches.sh — `paired-start`'s second step (#4389): the two release branches, and
# this worktree on the host's.
#
#   1. release/<library version> in the library's repo and release/<host version> in the host's
#      are created from main, through the GitHub API, when they don't exist. One that exists is
#      left as it is.
#   2. The worktree's recorded base becomes release/<host version>
#      (`conductor worktree set-base-branch`), and its branch is brought up to it with a
#      fast-forward. It refuses uncommitted changes, and commits of its own that the release
#      branch lacks, unless the branch already contains the release branch (a resume).
# A dry run creates nothing; the workflow skips this step in one anyway. Not in the pipeline base.
#
# Env: LIBRARY_REPO, LIBRARY_VERSION, HOST_REPO, HOST_VERSION (from paired-start-check),
#      REPO_NAME (the host's conductor slug), WORKTREE_SLUG (default: the worktree's folder name),
#      DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY_REPO=$(paired_clean LIBRARY_REPO)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
HOST_REPO=$(paired_clean HOST_REPO)
HOST_VERSION=$(paired_clean HOST_VERSION)
REPO_NAME=$(paired_clean REPO_NAME)
WORKTREE_SLUG=$(paired_clean WORKTREE_SLUG)
MAIN=main

if paired_dry_run; then
  paired_emit "[dry run] no branch was created, and the worktree's base is unchanged."
  exit 0
fi
for v in LIBRARY_REPO LIBRARY_VERSION HOST_REPO HOST_VERSION REPO_NAME; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-start-check exports it"
done

ERR=$(mktemp "${TMPDIR:-/tmp}/paired_start_branches.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -f "${ERR}"' EXIT
why() { paired_flat "$(sed '/^[[:space:]]*$/d' "${ERR}" | tail -n 1)"; }

created=""
existed=""
# ensure_branch REPO BRANCH
ensure_branch() {
  local sha
  if gh_retry gh api "repos/$1/git/ref/heads/$2" --jq .object.sha < /dev/null > /dev/null 2>"${ERR}"; then
    existed+="$1 $2"$'\n'
    return 0
  fi
  grep -E 'HTTP 404|Not Found' "${ERR}" >/dev/null \
    || paired_fail "could not read the branch $2 of $1: $(why)"
  sha=$(gh_retry gh api "repos/$1/commits/${MAIN}" --jq .sha < /dev/null 2>"${ERR}") \
    || paired_fail "could not read $1's ${MAIN}: $(why)"
  [[ "${sha}" =~ ^[0-9a-f]{40}$ ]] || paired_fail "$1's ${MAIN} is not a commit ('${sha}')"
  gh_retry gh api -X POST "repos/$1/git/refs" -f "ref=refs/heads/$2" -f "sha=${sha}" \
    < /dev/null > /dev/null 2>"${ERR}" \
    || paired_fail "could not create $2 in $1 from ${MAIN} (${sha:0:12}): $(why)"
  created+="$1 $2 from ${MAIN} at ${sha:0:12}"$'\n'
}
ensure_branch "${LIBRARY_REPO}" "release/${LIBRARY_VERSION}"
ensure_branch "${HOST_REPO}" "release/${HOST_VERSION}"

# The worktree.
HOST_BRANCH="release/${HOST_VERSION}"
ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
[ -n "${WORKTREE_SLUG}" ] || WORKTREE_SLUG=$(basename "${ROOT}")
OUT=$(_paired_conductor worktree set-base-branch "${REPO_NAME}" "${WORKTREE_SLUG}" "${HOST_BRANCH}" < /dev/null 2>&1) \
  || paired_fail "conductor worktree set-base-branch ${REPO_NAME} ${WORKTREE_SLUG} ${HOST_BRANCH} failed: $(paired_flat "$(tail -n 3 <<< "${OUT}")")"
[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || paired_refuse "${ROOT} has uncommitted changes; commit or discard them and resume"
git fetch --quiet origin "${HOST_BRANCH}" 2>"${ERR}" \
  || paired_fail "could not fetch ${HOST_BRANCH} from origin: $(why)"
if git merge-base --is-ancestor "origin/${HOST_BRANCH}" HEAD; then
  UP="already contains ${HOST_BRANCH}"
elif git merge --quiet --ff-only "origin/${HOST_BRANCH}" >&2; then
  UP="was fast-forwarded to ${HOST_BRANCH}"
else
  paired_refuse "the worktree's branch has commits of its own that ${HOST_BRANCH} lacks; start paired-start in a worktree cut --from ${MAIN}, or reset this one (git reset --hard origin/${HOST_BRANCH}) and resume"
fi

CONTEXT=""
[ -z "${created}" ] || CONTEXT+="Created: $(paired_join ', ' "${created}"). "
[ -z "${existed}" ] || CONTEXT+="Already there, left as they are: $(paired_join ', ' "${existed}"). "
CONTEXT+="The worktree's base is ${HOST_BRANCH}, and its branch ${UP}."
paired_emit "${CONTEXT}"

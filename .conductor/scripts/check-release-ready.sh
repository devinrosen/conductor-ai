#!/usr/bin/env bash
# check-release-ready.sh — first step of the `release` workflow (#3842): refuses a release branch
# that isn't ready, with every reason it finds, and exports what the later steps need.
#
# The run's worktree is cut from the release branch (`conductor worktree create <repo>
# chore-release-X.Y.Z --from release/X.Y.Z`), so BASE_BRANCH ({{feature_base_branch}}) is the
# release branch. The checks, in order:
#   1. BASE_BRANCH is release/<version>; VERSION, when given, equals that suffix. A version is
#      X.Y, X.Y.Z or X.Y.Z-<pre-release> (0.24.0-alpha, 1.2.3-rc.1; no +build metadata), as
#      lib-version.sh's release_version_valid checks (#4294). The suffix is kept everywhere.
#   2. The milestone queue has no item of this repo (REPO_SLUG) on the release branch in any
#      state but merged, closed or cancelled: one not merged yet would be left out of the
#      release, and one in flight would race the release commit. Items of other repos and other
#      bases don't stop it; the run takes places for its agent steps like any run started outside
#      the queue (docs/queue.md, "Agent steps only") and waits for one rather than refusing. An
#      item without a base_branch (an older status) counts as on the release branch, and an empty
#      REPO_SLUG (an older caller) matches every repo, so either only refuses more, never less.
#      An unreadable queue status refuses, blank output included. Only its stdout is parsed: its
#      stderr is quoted in that refusal and ignored otherwise, so a warning stops nothing (#4379).
#   3. The milestone (`[release] milestone`, `{version}` replaced; skipped when "") exists and
#      has no open issues; up to 10 are listed.
#   4. No open PR has the release branch as its base.
#   5. origin/<release> contains origin/<default branch>.
#   6. CI on the release branch's head: a failing check refuses, running checks are waited for
#      up to CI_WAIT_TIMEOUT seconds, and no checks at all is a note.
#   7. The worktree has no uncommitted changes to tracked files, and HEAD is fast-forwarded to
#      origin/<release>. A HEAD with commits of its own on top of it (a version commit a resumed
#      or repeated run already made) is kept; one that diverged refuses.
# The settings come from `[release]` on the release branch (lib-release-config.sh).
#
# Env: BASE_BRANCH, VERSION (the workflow's version input, "" for the branch's), DRY_RUN,
#      REPO_SLUG (the conductor repo slug the queue names items by, {{repo_name}}),
#      CI_WAIT_TIMEOUT (seconds, default 600), POLL_INTERVAL (seconds, default 30).
# Emits: release_version, release_branch, release_default_branch, release_repo,
#   release_start_sha (the origin tip the tests run on), release_milestone (resolved, "" when
#   skipped), release_merge_method, release_check_before_merge, release_after_merge (lines),
#   release_pr_number and release_pr_url (the open release PR, "" when none),
#   release_deletes_branch ([release] deletes_branch, true or false), and the marker
#   release_pr_open when that PR exists already (a resumed or repeated run reuses it).
# Refuses with a `FLOW_STOP:` last stderr line, so the run ends stopped with the reasons.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"
# shellcheck source=lib-version.sh
source "$(lib_path lib-version.sh)"

refuse() { printf 'FLOW_STOP: release not ready: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

BASE_BRANCH=${BASE_BRANCH:-}
VERSION=${VERSION:-}
DRY_RUN=${DRY_RUN:-}
REPO_SLUG=${REPO_SLUG:-}
number_or_default() { # NAME DEFAULT
  local v; v=${!1:-}
  [ -n "${v}" ] || v="$2"
  [[ "${v}" =~ ^[0-9]+$ ]] || fail "$1 must be a number of seconds, got '${v}'"
  printf '%s' "${v}"
}
CI_WAIT_TIMEOUT=$(number_or_default CI_WAIT_TIMEOUT 600)
POLL_INTERVAL=$(number_or_default POLL_INTERVAL 30)

REASONS=""
reason() { REASONS="${REASONS:+${REASONS}; }$*"; }

# 1. The branch and the version.
case "${BASE_BRANCH}" in
  release/*) BRANCH_VERSION="${BASE_BRANCH#release/}" ;;
  *) refuse "the run's base branch is '${BASE_BRANCH:-unknown}', not a release/<version> branch; run it in a worktree made with --from release/<version>" ;;
esac
release_version_valid "${BRANCH_VERSION}" \
  || refuse "the release branch '${BASE_BRANCH}' doesn't end in a version (X.Y, X.Y.Z or X.Y.Z-<pre-release>)"
if [ -n "${VERSION}" ] && [ "${VERSION}" != "${BRANCH_VERSION}" ]; then
  refuse "the version input ${VERSION} doesn't match the release branch ${BASE_BRANCH}"
fi
VERSION="${BRANCH_VERSION}"
RELEASE="${BASE_BRANCH}"

# 2. The milestone queue.
QUEUE_ERR_FILE=$(mktemp "${TMPDIR:-/tmp}/release_queue_err.XXXXXX") || fail "could not make a temp file"
trap 'rm -f "${QUEUE_ERR_FILE}"' EXIT
if QUEUE=$(conductor queue status --json 2>"${QUEUE_ERR_FILE}"); then
  QUEUE_ERR=$(cat "${QUEUE_ERR_FILE}")
  # jq accepts blank input, which would make an unread queue look empty.
  if [[ "${QUEUE}" != *[![:space:]]* ]]; then
    reason "could not read the milestone queue (conductor queue status --json gave no output on stdout${QUEUE_ERR:+; its stderr: ${QUEUE_ERR}})"
  elif SAME=$(jq -r '[ (.items // [])[]
                     | select((.state // "") as $s | ["merged", "closed", "cancelled"] | index($s) | not)
                     | select(.base_branch == null or .base_branch == $base)
                     | select($repo == "" or .repo == $repo)
                     | "\(.repo)#\(.ticket) (\(.state))" ] | join(", ")' \
                --arg repo "${REPO_SLUG}" --arg base "${RELEASE}" <<< "${QUEUE}" 2>&1); then
    if [ -n "${SAME}" ]; then
      reason "the milestone queue still has ${SAME} on ${RELEASE}${REPO_SLUG:+ of ${REPO_SLUG}}; let them merge (or remove them with conductor queue remove) and rerun"
    fi
  else
    reason "could not read the milestone queue (conductor queue status --json gave output jq could not parse: ${SAME}${QUEUE_ERR:+; its stderr: ${QUEUE_ERR}})"
  fi
else
  QUEUE_ERR=$(cat "${QUEUE_ERR_FILE}")
  QUEUE_ERR="${QUEUE_ERR:-${QUEUE}}"
  reason "could not read the milestone queue (conductor queue status --json: ${QUEUE_ERR:-no output}); fix that, or stop the queue and rerun"
fi

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || fail "could not resolve the repository"
DEFAULT_BRANCH=$(gh_retry gh repo view "${OWNER_REPO}" --json defaultBranchRef -q .defaultBranchRef.name) \
  || fail "could not read the default branch of ${OWNER_REPO}"
[ -n "${DEFAULT_BRANCH}" ] || fail "could not read the default branch of ${OWNER_REPO}"

git fetch --quiet origin "${RELEASE}" "${DEFAULT_BRANCH}" \
  || fail "could not fetch ${RELEASE} and ${DEFAULT_BRANCH} from origin"
START_SHA=$(git rev-parse "origin/${RELEASE}") || fail "no origin/${RELEASE}"

release_config_load "${RELEASE}" || refuse "${RC_ERROR}"
MILESTONE="${RC_MILESTONE//\{version\}/${VERSION}}"
AFTER_MERGE="${RC_AFTER_MERGE//\{version\}/${VERSION}}"
CHECK_FIRST="${RC_CHECK_BEFORE_MERGE//\{version\}/${VERSION}}"

# 3. The milestone.
if [ -n "${MILESTONE}" ]; then
  MILESTONES=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/milestones?state=all&per_page=100") \
    || fail "could not list the milestones of ${OWNER_REPO}"
  FOUND=$(jq -rs --arg t "${MILESTONE}" '[ add // [] | .[] | select(.title == $t) ] | length' <<< "${MILESTONES}") \
    || fail "could not read the milestones of ${OWNER_REPO}"
  if [ "${FOUND}" -eq 0 ]; then
    reason "there is no milestone titled '${MILESTONE}' (set [release] milestone in .conductor/pipeline.toml, or \"\" to skip this check)"
  else
    OPEN=$(gh_retry gh issue list --repo "${OWNER_REPO}" --milestone "${MILESTONE}" --state open --limit 100 --json number,title) \
      || fail "could not list the open issues of milestone ${MILESTONE}"
    COUNT=$(jq 'length' <<< "${OPEN}")
    if [ "${COUNT}" -gt 0 ]; then
      LIST=$(jq -r '[ .[:10][] | "#\(.number) \(.title)" ] | join(", ")' <<< "${OPEN}")
      [ "${COUNT}" -le 10 ] || LIST="${LIST}, and $((COUNT - 10)) more"
      reason "milestone ${MILESTONE} has ${COUNT} open issue(s): ${LIST}"
    fi
  fi
fi

# 4. PRs open against the release branch.
AGAINST=$(gh_retry gh pr list --repo "${OWNER_REPO}" --base "${RELEASE}" --state open --limit 100 --json number,title) \
  || fail "could not list the PRs open against ${RELEASE}"
if [ "$(jq 'length' <<< "${AGAINST}")" -gt 0 ]; then
  reason "PRs are open against ${RELEASE}: $(jq -r '[ .[] | "#\(.number) \(.title)" ] | join(", ")' <<< "${AGAINST}"); merge or retarget them first"
fi

# The release PR itself (release → default), when a run already opened it.
RELEASE_PR=$(gh_retry gh pr list --repo "${OWNER_REPO}" --head "${RELEASE}" --base "${DEFAULT_BRANCH}" --state open --limit 5 --json number,url) \
  || fail "could not look for an open release PR"
PR_NUMBER=$(jq -r '.[0].number // ""' <<< "${RELEASE_PR}")
PR_URL=$(jq -r '.[0].url // ""' <<< "${RELEASE_PR}")

# 5. The default branch is in the release branch.
if ! git merge-base --is-ancestor "origin/${DEFAULT_BRANCH}" "origin/${RELEASE}"; then
  BEHIND=$(git rev-list --count "origin/${RELEASE}..origin/${DEFAULT_BRANCH}" 2>/dev/null || echo "some")
  reason "${RELEASE} lacks ${BEHIND} commit(s) of ${DEFAULT_BRANCH}; merge ${DEFAULT_BRANCH} into it first"
fi

# 6. CI on the release branch's head. Waited for only when nothing else refuses already.
CI_NOTE="no checks reported on ${RELEASE}"
read_branch_checks() {
  local raw
  raw=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/commits/${START_SHA}/check-runs?per_page=100") || return 1
  BRANCH_CHECKS=$(jq -cs '[ .[] | (.check_runs // [])[] | {name, status, conclusion} ]' <<< "${raw}") || return 1
}
CI_START=$(date +%s)
while :; do
  read_branch_checks || fail "could not read the checks on ${RELEASE} (${START_SHA:0:7})"
  FAILING=$(jq -r '[ .[] | select(.status == "completed" and (.conclusion as $c | ["failure", "cancelled", "timed_out", "action_required", "startup_failure"] | index($c))) | .name ] | unique | join(", ")' <<< "${BRANCH_CHECKS}")
  PENDING=$(jq -r '[ .[] | select(.status != "completed") | .name ] | unique | join(", ")' <<< "${BRANCH_CHECKS}")
  if [ -n "${FAILING}" ]; then
    reason "checks failing on ${RELEASE} (${START_SHA:0:7}): ${FAILING}"
    break
  fi
  if [ -z "${PENDING}" ]; then
    [ "$(jq 'length' <<< "${BRANCH_CHECKS}")" -eq 0 ] || CI_NOTE="checks passed on ${RELEASE} (${START_SHA:0:7})"
    break
  fi
  ELAPSED=$(( $(date +%s) - CI_START ))
  if [ -n "${REASONS}" ] || [ "${ELAPSED}" -ge "${CI_WAIT_TIMEOUT}" ]; then
    reason "checks still running on ${RELEASE} (${START_SHA:0:7}): ${PENDING}"
    break
  fi
  sleep "${POLL_INTERVAL}"
done

# 7. The worktree.
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  reason "the worktree has uncommitted changes; commit or discard them: $(dirty_files --untracked-files=no)"
else
  HEAD_SHA=$(git rev-parse HEAD)
  if [ "${HEAD_SHA}" = "${START_SHA}" ]; then
    :
  elif git merge-base --is-ancestor HEAD "origin/${RELEASE}"; then
    git merge --quiet --ff-only "origin/${RELEASE}" >/dev/null || fail "could not fast-forward the worktree to origin/${RELEASE}"
  elif git merge-base --is-ancestor "origin/${RELEASE}" HEAD; then
    echo "Note: HEAD has $(git rev-list --count "origin/${RELEASE}..HEAD") commit(s) of its own on top of origin/${RELEASE}; keeping them (a version commit not pushed yet)." >&2
  else
    reason "the worktree's HEAD (${HEAD_SHA:0:7}) and origin/${RELEASE} (${START_SHA:0:7}) have diverged; reset the worktree to origin/${RELEASE}"
  fi
fi

[ -z "${REASONS}" ] || refuse "${REASONS}"

MARKERS='[]'
[ -z "${PR_NUMBER}" ] || MARKERS='["release_pr_open"]'
CONTEXT="Release ${VERSION} is ready: ${RELEASE} at ${START_SHA:0:7}"
[ -z "${MILESTONE}" ] || CONTEXT="${CONTEXT}, milestone ${MILESTONE} has no open issues"
CONTEXT="${CONTEXT}, ${CI_NOTE}."
[ -z "${PR_NUMBER}" ] || CONTEXT="${CONTEXT} The release PR #${PR_NUMBER} is already open; it is reused."
[ "${DRY_RUN}" != "true" ] || CONTEXT="[dry run] ${CONTEXT}"
echo "Settings from ${RC_SOURCE}: merge_method ${RC_MERGE_METHOD}, milestone '${MILESTONE}'." >&2

jq -n --argjson markers "${MARKERS}" --arg c "${CONTEXT}" --arg v "${VERSION}" --arg b "${RELEASE}" \
  --arg d "${DEFAULT_BRANCH}" --arg r "${OWNER_REPO}" --arg s "${START_SHA}" --arg m "${MILESTONE}" \
  --arg mm "${RC_MERGE_METHOD}" --arg cf "${CHECK_FIRST}" --arg am "${AFTER_MERGE}" \
  --arg pn "${PR_NUMBER}" --arg pu "${PR_URL}" --arg db "${RC_DELETES_BRANCH}" '
  { markers: $markers, context: $c, release_version: $v, release_branch: $b,
    release_default_branch: $d, release_repo: $r, release_start_sha: $s, release_milestone: $m,
    release_merge_method: $mm, release_check_before_merge: $cf, release_after_merge: $am,
    release_pr_number: $pn, release_pr_url: $pu, release_deletes_branch: $db }' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

#!/usr/bin/env bash
# paired-library-release.sh — `paired-release`'s library-release step (#4288): runs the library's
# own `release` workflow and waits for it, through its gate, where a person reads the release notes
# and approves the publish.
#
#   1. The library's GitHub release <library>-flow-v<version> is already published: nothing to do.
#      A resume, or a library released by hand, goes on from here.
#   2. A `release` run this step started before for the same library commit is picked up by its
#      state: completed goes on, an active one is waited for, a cancelled one is started again, and
#      a failed or stopped one refuses with the command that resumes it. It never starts a second
#      run there: once the library's release PR has merged, only a resume can finish the first.
#   3. Otherwise the library's release branch must still release the commit integration tested.
#      Then, in the library's worktree chore-release-<version> (made when missing), it writes the
#      ALLOW_UNVALIDATED issue numbers to `release-allow-unvalidated` in the git directory, the file
#      the library's hook-release-check reads, since a `release` run can't pass its hooks an input.
#      With an empty list it removes the file, so an old exception never carries over. Only then
#      does the run start.
#
# The run's ID and library commit are kept in paired-library-release in this worktree's git
# directory. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, LIBRARY_REPO, LIBRARY_PATH, LIBRARY_SHA (the commit integration
#      tested), ALLOW_UNVALIDATED (issue numbers), DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run),
#      PAIRED_POLL_SECONDS (default 15: the pause before it waits again on a stall).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
LIBRARY_REPO=$(paired_clean LIBRARY_REPO)
LIBRARY_PATH=$(paired_clean LIBRARY_PATH)
LIBRARY_SHA=$(paired_clean LIBRARY_SHA)
POLL_SECONDS=$(paired_clean PAIRED_POLL_SECONDS)
[[ "${POLL_SECONDS}" =~ ^[0-9]+$ ]] || POLL_SECONDS=15
if paired_dry_run; then
  paired_emit "[dry run] ${LIBRARY} ${LIBRARY_VERSION} was not released."
  exit 0
fi
for v in LIBRARY LIBRARY_VERSION LIBRARY_REPO LIBRARY_PATH LIBRARY_SHA; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-check and paired-integration export it"
done
ALLOWED=$(paired_issue_numbers "$(paired_clean ALLOW_UNVALIDATED)" 2>&1) \
  || paired_fail "could not read ALLOW_UNVALIDATED: ${ALLOWED}"

TAG="${LIBRARY}-flow-v${LIBRARY_VERSION}"
WT_NAME="chore-release-${LIBRARY_VERSION}"
RECORD="$(git rev-parse --absolute-git-dir)/paired-library-release" || paired_fail "not in a git worktree"

# published — succeeds when the GitHub release exists and isn't a draft: the library's release.yml
# creates it after the crates are on crates.io.
published() {
  local out
  if out=$(gh_retry gh release view "${TAG}" --repo "${LIBRARY_REPO}" --json isDraft --jq .isDraft 2>&1); then
    [ "$(tail -n 1 <<< "${out}")" = "false" ]
    return
  fi
  grep -qi 'not found' <<< "${out}" && return 1
  paired_fail "could not read the GitHub release ${TAG} of ${LIBRARY_REPO}: $(tail -n 1 <<< "${out}")"
}

if published; then
  paired_emit "${LIBRARY} ${LIBRARY_VERSION} is already published (${TAG}); nothing to release."
  exit 0
fi

resume_first() { # RUN_ID STATUS
  paired_refuse "${LIBRARY}'s release run $1 ended ${2}; read why (conductor workflow run-show $1), fix it, resume it with \`conductor workflow resume $1\`, then resume this run once it has completed"
}

RUN_ID=""
if [ -f "${RECORD}" ]; then
  read -r OLD_ID OLD_SHA < "${RECORD}" || true
  if [ -n "${OLD_ID:-}" ]; then
    STATUS=$(paired_run_status "${OLD_ID}") || paired_fail "could not read run ${OLD_ID}'s status"
    STATE=$(paired_run_state "${STATUS}")
    if [ "${OLD_SHA:-}" = "${LIBRARY_SHA}" ]; then
      case "${STATE}" in
        active | completed) RUN_ID="${OLD_ID}" ;;
        stuck) resume_first "${OLD_ID}" "${STATUS}" ;;
      esac
    elif [ "${STATE}" = active ]; then
      paired_refuse "${LIBRARY}'s release run ${OLD_ID} for the earlier commit ${OLD_SHA:0:12} is still ${STATUS}; cancel it (conductor workflow cancel ${OLD_ID}) and resume"
    fi
  fi
fi

if [ -z "${RUN_ID}" ]; then
  git -C "${LIBRARY_PATH}" fetch --quiet origin "release/${LIBRARY_VERSION}" \
    || paired_fail "could not fetch release/${LIBRARY_VERSION} of ${LIBRARY}"
  NOW_SHA=$(paired_released_sha "${LIBRARY_PATH}" "origin/release/${LIBRARY_VERSION}" "${LIBRARY_VERSION}") \
    || paired_fail "could not find the commit ${LIBRARY} ${LIBRARY_VERSION} releases"
  [ "${NOW_SHA}" = "${LIBRARY_SHA}" ] \
    || paired_refuse "${LIBRARY}'s release/${LIBRARY_VERSION} moved from ${LIBRARY_SHA:0:12}, which integration tested, to ${NOW_SHA:0:12}; start a new paired-release run"

  WT=$(paired_ensure_worktree "${LIBRARY}" "${WT_NAME}" "release/${LIBRARY_VERSION}") \
    || paired_fail "no worktree to release ${LIBRARY} from"
  GIT_DIR_LIB=$(git -C "${WT}" rev-parse --absolute-git-dir) || paired_fail "${WT} is not a git worktree"
  ALLOW_FILE="${GIT_DIR_LIB}/release-allow-unvalidated"
  if [ -n "${ALLOWED}" ]; then
    printf '%s\n' "${ALLOWED}" > "${ALLOW_FILE}" || paired_fail "could not write ${ALLOW_FILE}"
  else
    rm -f "${ALLOW_FILE}" || paired_fail "could not remove ${ALLOW_FILE}"
  fi

  RUN_ID=$(paired_start_release "${LIBRARY}" "${WT_NAME}" "${LIBRARY_VERSION}") \
    || paired_fail "could not start ${LIBRARY}'s release workflow"
  printf '%s %s\n' "${RUN_ID}" "${LIBRARY_SHA}" > "${RECORD}" \
    || paired_fail "started ${LIBRARY}'s release run ${RUN_ID} but could not record it in ${RECORD}"
fi
echo "Waiting for ${LIBRARY}'s release run ${RUN_ID}; a person approves the publish at its gate." >&2

# `workflow wait` exits 3 on a stall and 2 on a timeout, which don't end the run, and 1 for a failed
# run or its own error, so the run's status in the database decides.
errors=0
while :; do
  rc=0
  conductor workflow wait "${RUN_ID}" --through-gates --json >&2 < /dev/null || rc=$?
  STATUS=$(paired_run_status "${RUN_ID}") || STATUS=unreadable
  if [ "${STATUS}" = unreadable ]; then
    errors=$((errors + 1))
  else
    case "$(paired_run_state "${STATUS}")" in
      completed) break ;;
      cancelled) paired_refuse "${LIBRARY}'s release run ${RUN_ID} was cancelled; resume this run to start it again" ;;
      stuck) resume_first "${RUN_ID}" "${STATUS}" ;;
    esac
    case "${rc}" in
      2 | 3) errors=0 ;;
      *) errors=$((errors + 1)) ;;
    esac
  fi
  [ "${errors}" -lt 5 ] \
    || paired_fail "conductor workflow wait ${RUN_ID} keeps failing (exit ${rc}, run ${STATUS}); resume to wait again"
  sleep "${POLL_SECONDS}"
done

published \
  || paired_refuse "${LIBRARY}'s release run ${RUN_ID} completed, but the GitHub release ${TAG} isn't published; finish it by hand, then resume"
paired_emit "Released ${LIBRARY} ${LIBRARY_VERSION} (${TAG}) with its own release workflow, run ${RUN_ID}."

#!/usr/bin/env bash
# paired-host-release.sh — the last step of `paired-release` (#4288): starts the host's own
# `release` workflow in the conductor worktree chore-release-<host version> and ends. That run has
# its own checks and its own gate; this one doesn't wait for it.
#
# The run's ID is kept in paired-host-release in this worktree's git directory, so that a resume
# never starts a second one: a run that is active or completed is only named again, a failed or
# stopped one refuses with the command that resumes it, and a cancelled one is started again. Not
# in the pipeline base.
#
# Env: HOST_SLUG (the host's conductor repo slug), HOST_VERSION, LOCAL_SUITE ("true" is passed on as
#      the release's local_suite), DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

HOST_SLUG=$(paired_clean HOST_SLUG)
HOST_VERSION=$(paired_clean HOST_VERSION)
if paired_dry_run; then
  paired_emit "[dry run] the release of ${HOST_VERSION} was not started."
  exit 0
fi
[ -n "${HOST_SLUG}" ] && [ -n "${HOST_VERSION}" ] || paired_fail "no host repo or version"
WT_NAME="chore-release-${HOST_VERSION}"
RECORD="$(git rev-parse --absolute-git-dir)/paired-host-release" || paired_fail "not in a git worktree"
WATCH="It stops at its own gate; watch it with"

if [ -f "${RECORD}" ]; then
  read -r RUN_ID < "${RECORD}" || true
  if [ -n "${RUN_ID:-}" ]; then
    STATUS=$(paired_run_status "${RUN_ID}") || paired_fail "could not read run ${RUN_ID}'s status"
    case "$(paired_run_state "${STATUS}")" in
      active)
        paired_emit "The release of ${HOST_VERSION} is already running (run ${RUN_ID}, ${STATUS}). ${WATCH} \`conductor workflow wait ${RUN_ID}\`."
        exit 0
        ;;
      completed)
        paired_emit "The release of ${HOST_VERSION} has completed (run ${RUN_ID})."
        exit 0
        ;;
      stuck)
        paired_refuse "the release run ${RUN_ID} of ${HOST_VERSION} ended ${STATUS}; fix the cause and resume it with \`conductor workflow resume ${RUN_ID}\`"
        ;;
    esac
  fi
fi

paired_ensure_worktree "${HOST_SLUG}" "${WT_NAME}" "release/${HOST_VERSION}" >/dev/null \
  || paired_fail "no worktree to release ${HOST_VERSION} from"
EXTRA=()
[ "$(paired_clean LOCAL_SUITE)" != "true" ] || EXTRA=(local_suite=true)
RUN_ID=$(paired_start_release "${HOST_SLUG}" "${WT_NAME}" "${HOST_VERSION}" ${EXTRA[@]+"${EXTRA[@]}"}) \
  || paired_fail "could not start the release workflow of ${HOST_VERSION}"
printf '%s\n' "${RUN_ID}" > "${RECORD}" \
  || paired_fail "started the release run ${RUN_ID} but could not record it in ${RECORD}"
paired_emit "Started the release of ${HOST_VERSION}: run ${RUN_ID} in ${WT_NAME}. ${WATCH} \`conductor workflow wait ${RUN_ID}\`."

#!/usr/bin/env bash
# device-on-base.sh — verify-and-merge: may this merge leave the device suites to the base
# branch? (#4492)
#
# With `[queue.branch_suites]` (#4491) the milestone queue runs verify's device stage on a base
# branch after every N of its merges into it, or the repo's release runs it
# (`runs_only_at_release`, #4594). prepare-merge runs this step before device-pending,
# after the steps that push before the checks, and merge-prepared after a base merge. When it emits the
# device_on_base marker they don't run the device stage around this merge: prepare-merge skips
# device-pending (and the verify-at-approval-review it would call) and merged-suites (PART=device);
# merge-prepared skips the device-stage [[test_when]] entries of merged-base-suites
# (DEVICE_ON_BASE), the device stage of verify (VERIFY_DEVICE_ON_BASE) and, with
# checks_after_review = "quick", merged-suites. Everything else runs as before.
#
# `conductor pipeline device-on-base` decides (conductor 0.47.0): yes only when the setting in the
# registered checkout matches the base, a full device run passed on the PR's own changes, every
# commit since then is a clean merge of the base or touches no path the device stage covers, and
# (prepare-merge only) the PR lists no proof test in a file the device stage covers. Its proof
# files come from the PR body's `## Proof of the criteria` (lib-criteria-proof.sh). merge-prepared
# passes PROOF_RULE=false (#4594): its proof tests were checked at the prepared head, so no proof
# file is read or passed; the fork check stays. verify asks again itself, so a stale marker can
# only run the stage, never skip it.
#
# Emits the marker device_on_base only when the answer is yes, and always the outputs
# device_on_base ("true" or "false"), device_on_base_note (the text the merge gate, both PR
# comments and verify's device note show: the suites run on the base branch every N merges, or
# at the repo's release, and last passed for this PR at <commit>; empty for "false"),
# device_passed_on (that commit, when known) and device_merges_between_runs (N, when the setting
# was read; empty when the suites run only at the release). The context is the note
# or the reason. Any doubt is "false", and the stage runs as before: a dry run, no PR number, a
# PR gh can't read, a PR from a fork (its author can edit the list of proof tests), a conductor
# without the subcommand (with a warning that it needs 0.47.0) and an answer that can't be read.
# Exit 0 on every answer.
#
# Env: BASE_BRANCH, PR_NUMBER, DRY_RUN, PROOF_RULE ("false" leaves the proof rule out; default
# "true"); VERIFY_CONFIG_CONDUCTOR (tests), VERIFY_CONFIG.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-criteria-proof.sh
source "$(lib_path lib-criteria-proof.sh)" || exit 1
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)" || exit 1

fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
unfilled() { case "${1:-}" in "" | *"{{"*) return 0 ;; esac; return 1; }

# emit ON(true|false) NOTE PASSED_ON N CONTEXT
emit() {
  local markers='[]' out
  [ "$1" != "true" ] || markers='["device_on_base"]'
  out=$(jq -n --argjson markers "${markers}" --arg ctx "$5" --arg on "$1" --arg note "$2" \
    --arg passed "$3" --arg n "$4" \
    '{markers: $markers, context: $ctx, device_on_base: $on, device_on_base_note: $note,
      device_passed_on: $passed, device_merges_between_runs: $n}') \
    || fail "could not write the result"
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${out}"
  exit 0
}
runs_here() { emit false "" "${2:-}" "${3:-}" "The device suites run at the merge: $1."; }

[ "${DRY_RUN:-}" != "true" ] || runs_here "dry run, nothing was decided"
BASE="${BASE_BRANCH:-}"
! unfilled "${BASE}" || runs_here "no base branch"
[[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || runs_here "no PR number, so its proof tests can't be read"

if ! view=$(gh_retry gh pr view "${PR_NUMBER}" --json body,isCrossRepository); then
  echo "WARNING: could not read PR #${PR_NUMBER}; the device suites run at the merge" >&2
  runs_here "PR #${PR_NUMBER} could not be read, so its proof tests are unknown"
fi
[ "$(jq -r '.isCrossRepository == false' <<< "${view}" 2>/dev/null)" = "true" ] \
  || runs_here "the PR is from a fork"

proof_args=()
if [ "${PROOF_RULE:-true}" != "false" ]; then
  files=$(mktemp "${TMPDIR:-/tmp}/device-on-base.XXXXXX") || fail "could not create a temp file"
  trap 'rm -f "${files}"' EXIT
  LIST=$(proof_from_body "$(jq -r '.body // ""' <<< "${view}")")
  if [ -n "${LIST}" ]; then
    jq -r '[.[].tests[]?.file | select(. != "")] | unique | .[]' <<< "${LIST}" > "${files}" \
      || runs_here "the PR's proof tests could not be read"
  fi
  proof_args=(--proof-files "${files}")
fi

if ! pipeline_conductor pipeline device-on-base --base "${BASE}" ${proof_args[@]+"${proof_args[@]}"}; then
  if pipeline_conductor_unavailable; then
    echo "WARNING: \`${PC_CMD_TEXT}\` has no \`pipeline device-on-base\` (conductor older than 0.47.0); the device suites run at the merge as before" >&2
    runs_here "conductor is older than 0.47.0"
  fi
  echo "WARNING: \`${PC_CMD_TEXT} pipeline device-on-base\` failed (exit ${PC_RC}): ${PC_ERR:0:500}" >&2
  runs_here "conductor could not decide (exit ${PC_RC})"
fi

if ! on=$(jq -er '.on_base | if type == "boolean" then tostring else error("no on_base") end' <<< "${PC_OUT}" 2>/dev/null); then
  echo "WARNING: \`${PC_CMD_TEXT} pipeline device-on-base\` gave an answer that can't be read: ${PC_OUT:0:500}" >&2
  runs_here "conductor's answer could not be read"
fi
field() { jq -r --arg k "$1" '.[$k] // "" | tostring' <<< "${PC_OUT}" 2>/dev/null; }
reason=$(field reason)
note=$(field note)
passed=$(field passed_on)
n=$(field merges_between_runs)

if [ "${on}" = "true" ] && [ -n "${note}" ]; then
  emit true "${note}" "${passed}" "${n}" "verify-device is left to the base branch: ${note}."
fi
runs_here "${reason:-no reason given}" "${passed}" "${n}"

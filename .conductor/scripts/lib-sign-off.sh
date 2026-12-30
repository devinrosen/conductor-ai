#!/usr/bin/env bash
# lib-sign-off.sh — how long a person's sign-off of a withheld review lasts (#3846, #4649).
#
# A PR that changes the review pipeline has a review that doesn't count as an approval, and
# prepare-merge's human_review gate asks a person to sign it off (merge-gate.sh). The answer is for
# the head the gate asked about, and for merges of the base on top of it, unless one of them changed
# a review-pipeline file by hand. Any other commit, or a head the signed commit isn't an ancestor of
# (a rebase), needs a new answer.
#
# sign_off_gap SHA HEAD BASE
#   Returns 0 when an answer given for SHA covers HEAD: they are the same, or every first-parent
#   commit after SHA is a merge of origin/BASE whose review-pipeline files nobody changed by hand.
#   Returns 1 with SIGN_OFF_GAP set to the reason when it doesn't, including when that can't be told
#   for a merge, and 2 with SIGN_OFF_GAP set to the error when git can't answer (a failed fetch,
#   commits that can't be listed). It fetches origin/BASE first.
#
# earlier_sign_off
#   For check-pr-ready.sh: an earlier prepare-merge run's sign-off of the PR's withheld review that
#   still covers the head (#4649). It runs only with REVIEW_WITHHELD and ASK_SIGN_OFF "true",
#   AFTER_GATE not "true", outside a dry run, and with a WORKFLOW_RUN_ID and a PR_NUMBER. It asks
#   `conductor pipeline review-acceptance --withheld-review`, which reads the newest answer at the
#   human_review gate of an earlier prepare-merge run of the PR from conductor's database (never a
#   comment on the PR). When that is an approval for a commit that sign_off_gap says covers
#   PR_HEAD, it sets EARLIER_SIGNED_OFF_SHA (the full SHA) and EARLIER_SIGNED_OFF_RUN (the run that
#   asked). Otherwise both stay empty and one `Note:` line on stderr says why: a rejection, no
#   earlier gate that asked, a commit the answer doesn't cover, an answer that can't be read, or a
#   conductor that doesn't know the option. It never refuses or fails: the gate then asks, as before.
#   Needs PR_HEAD, BASE_BRANCH, and lib-base-merge.sh, lib-review-pipeline.sh and
#   lib-pipeline-conductor.sh sourced.
#
# Source this file after lib-path.sh: source "$(lib_path lib-sign-off.sh)"
# Bash 3.2 compatible.

# shellcheck disable=SC2034  # read by the scripts that source this file
SIGN_OFF_GAP=""
# shellcheck disable=SC2034
EARLIER_SIGNED_OFF_SHA=""
# shellcheck disable=SC2034
EARLIER_SIGNED_OFF_RUN=""

sign_off_gap() {
  local sha="$1" head="$2" base="$3" rc=0 c files
  SIGN_OFF_GAP=""
  [ "${sha}" != "${head}" ] || return 0
  files=$(git fetch --quiet origin "${base}" 2>&1) || {
    SIGN_OFF_GAP="could not fetch origin/${base} to check the head against the sign-off: ${files}"
    return 2
  }
  base_merges_since "${sha}" "${head}" "${base}" || rc=$?
  case "${rc}" in
    0) ;;
    1 | 2)
      SIGN_OFF_GAP="the sign-off was given for ${sha:0:7}, and head ${head:0:7} has more than merges of ${base} since then"
      return 1
      ;;
    *)
      SIGN_OFF_GAP="could not list commits ${sha:0:7}..${head:0:7}: ${BASE_MERGE_ERROR}"
      return 2
      ;;
  esac
  for c in ${BASE_MERGES}; do
    hand_changed_files "${c}" || {
      SIGN_OFF_GAP="could not tell which files were changed by hand in the merge ${c:0:7} (${BASE_MERGE_ERROR}), so the sign-off for ${sha:0:7} may not cover it"
      return 1
    }
    files=$(printf '%s\n' "${HAND_CHANGED_FILES}" | review_pipeline_files_in_range "${c}^1" "${c}" | awk 'NR <= 5' | paste -sd, - | sed 's/,/, /g')
    [ -z "${files}" ] || {
      SIGN_OFF_GAP="the merge of ${base} (${c:0:7}) changed review-pipeline files by hand (${files}), which the sign-off for ${sha:0:7} doesn't cover"
      return 1
    }
  done
}

# sign_off_note TEXT: why no earlier sign-off counts, on stderr.
sign_off_note() {
  echo "Note: no earlier sign-off of the review-pipeline changes covers head ${PR_HEAD:0:7} ($(printf '%s' "$*" | tr '\r\n' '  ' | cut -c1-300)); the gate asks about them." >&2
}

earlier_sign_off() {
  local answer sha run
  EARLIER_SIGNED_OFF_SHA=""
  EARLIER_SIGNED_OFF_RUN=""
  [ "${REVIEW_WITHHELD:-}" = "true" ] && [ "${ASK_SIGN_OFF:-}" = "true" ] || return 0
  [ "${AFTER_GATE:-false}" != "true" ] && [ "${DRY_RUN:-}" != "true" ] || return 0
  [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] && [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || return 0
  if ! pipeline_conductor pipeline review-acceptance --withheld-review --for-run "${WORKFLOW_RUN_ID}" --pr "${PR_NUMBER}"; then
    sign_off_note "looking it up failed: $(printf '%s\n' "${PC_ERR}" | tail -n 1)"
    return 0
  fi
  answer=$(jq -ce 'select(type == "object" and (.accepted | type) == "boolean")' <<<"${PC_OUT}" 2>/dev/null) \
    || { sign_off_note "the answer is unreadable"; return 0; }
  if [ "$(jq -r '.accepted' <<<"${answer}")" != "true" ]; then
    sign_off_note "$(jq -r '.reason // "not signed off" | tostring' <<<"${answer}")"
    return 0
  fi
  sha=$(jq -r '.head_sha // "" | tostring' <<<"${answer}")
  run=$(jq -r '.run_id // "" | tostring' <<<"${answer}")
  [[ "${sha}" =~ ^[0-9a-f]{40}$ ]] && [[ "${run}" =~ ^[0-9A-Za-z_-]+$ ]] \
    || { sign_off_note "the answer names no commit or no run"; return 0; }
  sign_off_gap "${sha}" "${PR_HEAD}" "${BASE_BRANCH}" || { sign_off_note "${SIGN_OFF_GAP}"; return 0; }
  EARLIER_SIGNED_OFF_SHA="${sha}"
  EARLIER_SIGNED_OFF_RUN="${run}"
  echo "Note: the changes to the review pipeline were signed off at ${sha:0:7} in run ${run}, and that covers head ${PR_HEAD:0:7}; the gate doesn't ask about them again." >&2
}

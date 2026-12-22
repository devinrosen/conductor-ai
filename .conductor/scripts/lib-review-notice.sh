#!/usr/bin/env bash
# lib-review-notice.sh — the self-review notice and the pipeline.toml pin-change section a
# conductor review carries (#3293, #3596, #3641).
# A PR that changes the review pipeline was reviewed by its own changes: review-pr reads the
# briefs, scripts, schemas and workflow from the PR's worktree (#3145). The review says so,
# and it isn't counted as an approval, so auto-merge (pr_approval, merge-when-ready) waits
# for a person. The whole PR is checked, not just an incremental range. The check fails
# closed: if it can't run, the approval is withheld the same way.
#
# Used by review-notice.sh (review-pr's pipeline-notice step, which hands the result to any
# submit-review.sh, base or override, as REVIEW_NOTICE / REVIEW_NOTICE_WITHHOLD) and by the
# base submit-review.sh when it isn't given those values (an older review-pr.wf override).
# Source lib-gh-retry.sh, lib-review-pipeline.sh and lib-pin-change.sh first.
#
# check-pr-ready.sh matches "changes the review pipeline" and "Couldn't check whether this PR
# changes the review pipeline" in a posted review, so keep that wording.

# review_notice BASE_BRANCH — sets REVIEW_NOTICE (markdown starting with a `> [!WARNING]`
# block, or empty) and REVIEW_NOTICE_WITHHOLD ("true" or "false"). Warnings go to stderr.
# A changed .conductor/verify.toml is listed only when its [review] table changed, or when that
# couldn't be compared (review_pipeline_files_in_range in lib-review-pipeline.sh, #4082).
review_notice() {
  local base="${1:-}"
  local files="" unchecked="" pr_files err list
  local pin_section pin_fail pin_mb
  local vt_file vt_mb_err="" vt_result vt_reason vt_line=""
  REVIEW_NOTICE=""
  REVIEW_NOTICE_WITHHOLD="false"

  err="${TMPDIR:-/tmp}/conductor_self_review_diff.$$.err"
  if [ -z "${base}" ] || [[ "${base}" == *"{{"* ]]; then
    unchecked="the PR base branch could not be resolved"
  # --no-renames: a pipeline file moved out of the watched paths must show its old path too.
  elif ! pr_files=$(git diff --no-renames --name-only "origin/${base}...HEAD" 2>"${err}"); then
    unchecked="git diff against origin/${base} failed: $(head -c 300 "${err}" | tr '\n' ' ')"
  elif ! declare -F review_pipeline_files_in_range >/dev/null; then
    unchecked="the loaded lib-review-pipeline.sh has no review_pipeline_files_in_range"
  else
    if ! pin_mb=$(git merge-base "origin/${base}" HEAD 2>&1); then
      vt_mb_err="git merge-base failed: $(printf '%s' "${pin_mb}" | head -c 200 | tr '\n' ' ')"
      pin_mb=""
    fi
    # verify.toml counts only when its [review] table changed (#4082); a verify-only edit
    # doesn't. When the comparison can't run, it counts as changed and the notice says why.
    files=$(printf '%s\n' "${pr_files}" | review_pipeline_files_in_range "${pin_mb}" HEAD)
    vt_file="${REVIEW_VERIFY_TOML:-.conductor/verify.toml}"
    if grep -qxF "${vt_file}" <<< "${files}"; then
      files=$(grep -vxF "${vt_file}" <<< "${files}" || true)
      if [ -n "${vt_mb_err}" ]; then
        vt_result="unchecked: ${vt_mb_err}"
      else
        vt_result=$(verify_review_table_change "${pin_mb}" HEAD)
      fi
      if [ "${vt_result}" = "changed" ]; then
        vt_line="- \`${vt_file}\` (its \`[review]\` table)"
      else
        vt_reason="${vt_result#unchecked: }"
        echo "Warning: couldn't compare verify.toml's [review] table (${vt_reason}); counting it as changed." >&2
        vt_line="- \`${vt_file}\` (couldn't compare its \`[review]\` table: ${vt_reason}; counted as changed)"
      fi
    fi
  fi
  rm -f "${err}"

  if [ -n "${files}" ] || [ -n "${vt_line}" ]; then
    REVIEW_NOTICE_WITHHOLD="true"
    list=""
    [ -z "${files}" ] || list=$(printf '%s\n' "${files}" | sed 's/^/- `/; s/$/`/')
    if [ -n "${vt_line}" ]; then
      list="${list:+${list}
}${vt_line}"
    fi
    REVIEW_NOTICE="> [!WARNING]
> **This PR changes the review pipeline that reviewed it.** These files were read from the PR's own branch, so the changed reviewers produced this review. Check the changes to them by hand. This review is posted as a comment, not an approval, so it can't satisfy an approval gate on its own.

${list}"
    if grep -qx '\.conductor/pipeline\.toml' <<< "${files}"; then
      pin_section=""
      pin_fail=""
      if ! pin_mb=$(git merge-base "origin/${base}" HEAD 2>&1); then
        pin_fail="git merge-base failed: $(printf '%s' "${pin_mb}" | head -c 200 | tr '\n' ' ')"
      elif ! pin_section=$(pin_change_section "${pin_mb}" HEAD); then
        pin_fail="the pin could not be read at the merge base or at HEAD"
        pin_section=""
      fi
      if [ -n "${pin_fail}" ]; then
        echo "Warning: couldn't compute what changed in the base pin (${pin_fail})." >&2
        pin_section="### Pipeline base pin

Couldn't compute what changed in the base (${pin_fail}); check \`pipeline.toml\` by hand."
      fi
      if [ -n "${pin_section}" ]; then
        REVIEW_NOTICE="${REVIEW_NOTICE}

> A changed \`pipeline.toml\` pin means the reviewers came from the new base; what changed in it is below.

${pin_section}"
      fi
    fi
  elif [ -n "${unchecked}" ]; then
    REVIEW_NOTICE_WITHHOLD="true"
    echo "Warning: couldn't check whether this PR changes the review pipeline (${unchecked}); withholding approval." >&2
    REVIEW_NOTICE="> [!WARNING]
> **Couldn't check whether this PR changes the review pipeline** (${unchecked}). This review is posted as a comment, not an approval, until the check can run."
  fi
  return 0
}

#!/usr/bin/env bash
# review-notice.sh — review-pr's pipeline-notice step: the self-review notice and the
# pipeline.toml pin-change section for submit-review (#3641).
# Env vars: BASE_BRANCH (from resolve-pr-base), PR_NUMBER (only for a `gh pr view` fallback
# when BASE_BRANCH is empty or an unsubstituted placeholder).
#
# Emits a FLOW_OUTPUT block with:
#   pipeline_notice           markdown for the review body (a `> [!WARNING]` block, with the
#                             pin-change section on a pin bump), or empty
#   pipeline_notice_withhold  "true" when the PR changes the review pipeline or the check
#                             couldn't run, so the review must not approve; else "false"
# review-pr.wf passes them to submit-review as REVIEW_NOTICE and REVIEW_NOTICE_WITHHOLD, so a
# repo's own submit-review.sh gets them too. The logic is lib-review-notice.sh's.
#
# Always emits both fields, since exported variables persist across loop iterations
# (iterate-pr calls review-pr in a loop). Never fails the review: on an unexpected error it
# emits the "couldn't check" notice and withholds the approval (fails closed).
set -uo pipefail

UNCHECKED_NOTICE_PREFIX="> [!WARNING]
> **Couldn't check whether this PR changes the review pipeline**"

emit() {
  # $1 = context, $2 = notice, $3 = withhold
  jq -cn --arg context "$1" --arg notice "$2" --arg withhold "$3" \
    '{markers: [], context: $context, pipeline_notice: $notice, pipeline_notice_withhold: $withhold}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

fail_closed() {
  # $1 = reason
  echo "review-notice: $1; withholding approval." >&2
  emit "Couldn't check the review pipeline; approval withheld" \
    "${UNCHECKED_NOTICE_PREFIX} ($1). This review is posted as a comment, not an approval, until the check can run." \
    "true"
  exit 0
}

LIB_PATH_SH="$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-path.sh
source "${LIB_PATH_SH}" 2>/dev/null || fail_closed "lib-path.sh could not be loaded"
for lib in lib-gh-retry.sh lib-review-pipeline.sh lib-pin-change.sh lib-review-notice.sh; do
  lib_file=$(lib_path "${lib}" 2>/dev/null) || fail_closed "${lib} could not be found"
  # shellcheck disable=SC1090
  source "${lib_file}" || fail_closed "${lib} could not be loaded"
done

BASE_BRANCH="${BASE_BRANCH:-}"
if [ -z "${BASE_BRANCH}" ] || [[ "${BASE_BRANCH}" == *"{{"* ]]; then
  BASE_BRANCH=""
  if [ -n "${PR_NUMBER:-}" ] && [[ "${PR_NUMBER}" != *"{{"* ]]; then
    BASE_BRANCH=$(gh pr view "${PR_NUMBER}" --json baseRefName -q .baseRefName 2>/dev/null || true)
  fi
fi

REVIEW_NOTICE=""
REVIEW_NOTICE_WITHHOLD=""
review_notice "${BASE_BRANCH}" || fail_closed "the review-pipeline check failed"
case "${REVIEW_NOTICE_WITHHOLD}" in
  true | false) ;;
  *) fail_closed "the review-pipeline check returned no result" ;;
esac

if [ "${REVIEW_NOTICE_WITHHOLD}" = "false" ]; then
  CONTEXT="Review pipeline unchanged"
elif [[ "${REVIEW_NOTICE}" == "${UNCHECKED_NOTICE_PREFIX}"* ]]; then
  CONTEXT="Couldn't check the review pipeline; approval withheld"
else
  n=$(printf '%s\n' "${REVIEW_NOTICE%%$'\n\n> A changed'*}" | grep -c '^- `' || true)
  CONTEXT="Review pipeline changed: ${n} file(s); approval withheld"
fi

if ! OUT=$(emit "${CONTEXT}" "${REVIEW_NOTICE}" "${REVIEW_NOTICE_WITHHOLD}"); then
  # jq failed: emit a plain block without it, so the step still exports a closed result.
  echo "review-notice: could not build FLOW_OUTPUT with jq; withholding approval." >&2
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    '{"markers":[],"context":"Couldn'"'"'t check the review pipeline; approval withheld","pipeline_notice":"> [!WARNING]\n> **Couldn'"'"'t check whether this PR changes the review pipeline** (the notice could not be encoded). This review is posted as a comment, not an approval, until the check can run.","pipeline_notice_withhold":"true"}'
  exit 0
fi
printf '%s\n' "${OUT}"

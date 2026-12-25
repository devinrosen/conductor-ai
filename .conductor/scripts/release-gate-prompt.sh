#!/usr/bin/env bash
# release-gate-prompt.sh — writes the prompt of the `release` workflow's human_review gate (#3842),
# short enough to decide from on a phone: the version, the PR link, the head the answer is for,
# the PR's checks (#4105), each test result, what to check first, the breaking changes, the repo hooks' notes and what
# each answer does. Pure: it reads only the environment and PRIOR_CONTEXTS.
#
# Env: VERSION, PR_NUMBER, PR_URL, HEAD_SHA (open-release-pr's release_head_sha), DEFAULT_BRANCH,
#      MERGE_METHOD, CHECK_BEFORE_MERGE ("" for the default), PRIOR_CONTEXTS, DRY_RUN.
# Emits release_gate_prompt and release_approved_head (HEAD_SHA): the merge happens only at that
# head (check-release-head.sh, merge-release.sh, confirm-release-merged.sh).
# The checks come from the last wait-for-release-checks entry (release_check_lines).
# Breaking changes come from the last write-release-notes entry; when it didn't run (the PR was
# already open), the prompt says they weren't checked this time.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read"

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
VERSION=$(clean VERSION)
PR_NUMBER=$(clean PR_NUMBER)
PR_URL=$(clean PR_URL)
HEAD_SHA=$(clean HEAD_SHA)
DEFAULT_BRANCH=$(clean DEFAULT_BRANCH)
MERGE_METHOD=$(clean MERGE_METHOD)
CHECK_BEFORE_MERGE=$(clean CHECK_BEFORE_MERGE)
DRY_RUN=$(clean DRY_RUN)
[ -n "${MERGE_METHOD}" ] || MERGE_METHOD=rebase
[ -n "${VERSION}" ] || fail "no version"
if [ "${DRY_RUN}" != "true" ]; then
  [[ "${PR_NUMBER}" =~ ^[0-9]+$ ]] || fail "no valid release PR number"
  [[ "${HEAD_SHA}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
fi

CHECKS=$(release_check_lines "${PRIOR_CONTEXTS:-[]}")
TESTS=$(release_test_lines "${PRIOR_CONTEXTS:-[]}")
NOTES=$(release_gate_notes "${PRIOR_CONTEXTS:-[]}" | sed 's/^/- /')
BREAKING=$(jq -r '
  [ (if type == "array" then .[] else empty end) | objects | select(.step == "write-release-notes") ] | last
  | if . == null then "- Not checked in this run: the release PR was already open. Read its notes."
    else ((.structured_output // "") | if type == "string" then (try fromjson catch {}) else . end
          | (.breaking_changes // []) | map(strings | gsub("[\\r\\n\\t]+"; " ")))
         | if length == 0 then "- None found in the notes." else map("- " + .) | join("\n") end
    end
' <<< "${PRIOR_CONTEXTS:-[]}" 2>/dev/null) || BREAKING="- Could not read them; check the notes."

CHECK_FIRST="${CHECK_BEFORE_MERGE:-the release notes and the test results}"
PR_LINE="PR #${PR_NUMBER}${PR_URL:+: ${PR_URL}}"
[ -n "${PR_NUMBER}" ] || PR_LINE="[dry run] no PR was opened"

PROMPT=$(cat <<EOF
**Release ${VERSION}**, ${PR_LINE}
Head \`${HEAD_SHA:0:7}\`, to merge into \`${DEFAULT_BRANCH:-the default branch}\` by ${MERGE_METHOD}.

**Check first:** $(release_flat "${CHECK_FIRST}")

${CHECKS}

**Tests:**
${TESTS}

**Breaking changes:**
${BREAKING}
EOF
)
if [ -n "${NOTES}" ]; then
  PROMPT="${PROMPT}

**Notes:**
${NOTES}"
fi
PROMPT="${PROMPT}

**Approve** to merge the PR by ${MERGE_METHOD}, only at head \`${HEAD_SHA:0:7}\`: a push after this answer stops the merge. **Reject** to leave the PR open: your note is posted on it and the run stops."

jq -n --arg p "${PROMPT}" --arg h "${HEAD_SHA}" --arg v "${VERSION}" --arg n "${PR_NUMBER}" \
  '{markers: [], context: "Asking a person to approve release \($v) (PR #\($n), head \($h[0:7])).",
    release_gate_prompt: $p, release_approved_head: $h}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

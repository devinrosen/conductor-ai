#!/usr/bin/env bash
# open-release-pr.sh — opens the release PR, <release branch> into the default branch, or reuses
# the one already open (#3842).
#
# A reused PR is left as it is: a resumed or repeated run never opens a second PR or rewrites
# notes a person may have edited. A new PR is titled `release: <version>` and its body is the
# notes the write-release-notes agent wrote (NOTES_FILE), then a block between
# `<!-- release-pr-only -->` and `<!-- /release-pr-only -->` with the merge method and the test
# results, which `conductor pipeline bump` leaves out when it quotes the notes elsewhere.
# Either way the PR's head must be the worktree's HEAD, which push-release put on the branch.
# GitHub can show a push late, so another head is read again for a while before it is refused.
#
# Env: RELEASE_BRANCH, DEFAULT_BRANCH, VERSION, REPO (owner/name), MERGE_METHOD, NOTES_FILE (the
#      agent's notes_file; "" when it didn't run), PRIOR_CONTEXTS, DRY_RUN ("true" prints the
#      body and opens nothing).
#      HEAD_POLL_INTERVAL (seconds, default 5) and HEAD_POLL_LIMIT (default 12): how long to wait
#      for GitHub to show HEAD on the PR.
# Emits release_pr_number, release_pr_url and release_head_sha, and the marker
# release_pr_created when this step opened the PR. It also emits the PR as pr_number and pr_url,
# as every script step that opens a PR does, so the run's pull_request names it (#4794).
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

refuse() { printf 'FLOW_STOP: release PR: %s\n' "$(release_flat "$*")" >&2; exit 1; }
fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read"

RELEASE=${RELEASE_BRANCH:-}
DEFAULT_BRANCH=${DEFAULT_BRANCH:-}
VERSION=${VERSION:-}
REPO=${REPO:-}
MERGE_METHOD=${MERGE_METHOD:-}
NOTES_FILE=${NOTES_FILE:-}
DRY_RUN=${DRY_RUN:-}
INTERVAL=${HEAD_POLL_INTERVAL:-}; [[ "${INTERVAL}" =~ ^[0-9]+$ ]] || INTERVAL=5
LIMIT=${HEAD_POLL_LIMIT:-}; [[ "${LIMIT}" =~ ^[0-9]+$ ]] || LIMIT=12
[[ "${RELEASE}" == release/* ]] || fail "no valid release branch (got '${RELEASE}')"
[ -n "${DEFAULT_BRANCH}" ] || fail "no default branch"
[ -n "${VERSION}" ] || fail "no version"
[[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]] || fail "no valid repository (got '${REPO}')"
[ -n "${MERGE_METHOD}" ] || MERGE_METHOD=rebase
case "${MERGE_METHOD}" in
  rebase) METHOD_TEXT='"Rebase and merge"' ;;
  squash) METHOD_TEXT='"Squash and merge"' ;;
  merge) METHOD_TEXT='"Create a merge commit"' ;;
  *) fail "MERGE_METHOD must be rebase, squash or merge, got '${MERGE_METHOD}'" ;;
esac

HEAD_SHA=$(git rev-parse HEAD)

emit() { # MARKERS CONTEXT NUMBER URL
  jq -n --argjson m "$1" --arg c "$2" --arg n "$3" --arg u "$4" --arg h "${HEAD_SHA}" \
    '{markers: $m, context: $c, release_pr_number: $n, release_pr_url: $u, release_head_sha: $h,
      pr_number: $n, pr_url: $u}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# check_head JSON — the PR's head must be HEAD. GitHub can lag a push by a few seconds, so while
# the head differs, this reads the PR again up to LIMIT times, INTERVAL seconds apart. A read that
# doesn't list the PR keeps the last head seen.
check_head() {
  local number pr_head prs seen i=0
  number=$(jq -r '.number' <<< "$1")
  pr_head=$(jq -r '.headRefOid // ""' <<< "$1")
  while [ "${pr_head}" != "${HEAD_SHA}" ] && [ "${i}" -lt "${LIMIT}" ]; do
    i=$((i + 1))
    sleep "${INTERVAL}"
    prs=$(find_open) || fail "could not read PR #${number} again"
    seen=$(jq -r --argjson n "${number}" '.[] | select(.number == $n) | .headRefOid // ""' <<< "${prs}")
    [ -z "${seen}" ] || pr_head="${seen}"
  done
  [ "${pr_head}" = "${HEAD_SHA}" ] \
    || refuse "PR #${number}'s head is still ${pr_head:0:7} after about $((i * INTERVAL))s, not the tested and pushed ${HEAD_SHA:0:7}. If GitHub was only slow, resume from open-release-pr; if someone pushed to ${RELEASE}, run the release again"
}

find_open() {
  gh_retry gh pr list --repo "${REPO}" --head "${RELEASE}" --base "${DEFAULT_BRANCH}" --state open --limit 5 \
    --json number,url,headRefOid
}

EXISTING=$(find_open) || fail "could not look for an open release PR"
if [ "$(jq 'length' <<< "${EXISTING}")" -gt 0 ]; then
  PR=$(jq -c '.[0]' <<< "${EXISTING}")
  [ "${DRY_RUN}" = "true" ] || check_head "${PR}"
  NUMBER=$(jq -r '.number' <<< "${PR}")
  URL=$(jq -r '.url' <<< "${PR}")
  emit '[]' "Reusing the open release PR #${NUMBER}; its description is left as it is." "${NUMBER}" "${URL}"
  exit 0
fi

[ -n "${NOTES_FILE}" ] && [ -s "${NOTES_FILE}" ] \
  || fail "no release notes to open the PR with (write-release-notes gave '${NOTES_FILE}'); resume from write-release-notes"

BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/release_pr_body.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT
{
  # The notes without trailing blank lines.
  awk '{ l[NR] = $0 } END { n = NR; while (n > 0 && l[n] ~ /^[ \t]*$/) n--; for (i = 1; i <= n; i++) print l[i] }' "${NOTES_FILE}"
  echo
  echo "<!-- release-pr-only -->"
  echo "> **Merge with ${METHOD_TEXT}.** The \`release\` workflow merges it after a person approves at its gate, and only at the approved head."
  echo
  echo "Release checks:"
  echo
  release_test_lines "${PRIOR_CONTEXTS:-[]}"
  release_gate_notes "${PRIOR_CONTEXTS:-[]}" | sed 's/^/- /'
  echo "<!-- /release-pr-only -->"
} > "${BODY_FILE}" || fail "could not write the PR body"

TITLE="release: ${VERSION}"
if [ "${DRY_RUN}" = "true" ]; then
  echo "[dry run] would open ${RELEASE} -> ${DEFAULT_BRANCH} titled '${TITLE}' with this body:" >&2
  cat "${BODY_FILE}" >&2
  emit '[]' "[dry run] would open the release PR '${TITLE}'; nothing opened." "" ""
  exit 0
fi

{ printf '%s\n\n' "${TITLE}"; cat "${BODY_FILE}"; } > "${BODY_FILE}.check" \
  || fail "could not write the text to check"
check_text_before_post "${REPO}" "${BODY_FILE}.check" \
  || { rm -f "${BODY_FILE}.check"; fail "not opening the release PR: its notes name a private registered repo (${CHECK_TEXT_MATCHES}); reword them (docs/private-names.md) and resume from write-release-notes"; }
rm -f "${BODY_FILE}.check"

gh_retry gh pr create --repo "${REPO}" --base "${DEFAULT_BRANCH}" --head "${RELEASE}" \
  --title "${TITLE}" --body-file "${BODY_FILE}" >/dev/null \
  || fail "gh pr create failed for ${RELEASE} -> ${DEFAULT_BRANCH}"

# GitHub can take a moment to list a new PR.
PR=""
for delay in 0 2 5 10; do
  [ "${delay}" -eq 0 ] || sleep "${delay}"
  CREATED=$(find_open) || continue
  if [ "$(jq 'length' <<< "${CREATED}")" -gt 0 ]; then
    PR=$(jq -c '.[0]' <<< "${CREATED}")
    break
  fi
done
[ -n "${PR}" ] || fail "opened the release PR, but could not read it back; resume to reuse it"
check_head "${PR}"
NUMBER=$(jq -r '.number' <<< "${PR}")
URL=$(jq -r '.url' <<< "${PR}")
emit '["release_pr_created"]' "Opened the release PR #${NUMBER}: ${URL}" "${NUMBER}" "${URL}"

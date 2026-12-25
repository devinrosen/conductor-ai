#!/usr/bin/env bash
# fetch-release-changes.sh — gathers what the write-release-notes agent needs into one Markdown
# file, so the agent spends no tokens finding it (#3842).
#
# The digest holds:
#   - every PR merged into the release branch: number, title, its `## Summary` section (cut to
#     1500 characters) and the issues its body closes, with their titles;
#   - the previous release's notes, the format to follow: the latest GitHub release, else the
#     body of the last merged PR titled `release: …` into the default branch;
#   - the test results (the `release-test-*` steps) and the hooks' gate notes, from
#     PRIOR_CONTEXTS.
# It is written to the git dir, outside the working tree, and its path exported as
# release_changes_file; release_notes_file is where the agent writes the notes.
#
# Env: RELEASE_BRANCH, DEFAULT_BRANCH, VERSION, REPO (owner/name), PRIOR_CONTEXTS.
# Reads only, so a dry run behaves the same.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-release-config.sh
source "$(lib_path lib-release-config.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

fail() { printf 'release: %s\n' "$(release_flat "$*")" >&2; exit 1; }

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413).
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read"

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
RELEASE=$(clean RELEASE_BRANCH)
DEFAULT_BRANCH=$(clean DEFAULT_BRANCH)
VERSION=$(clean VERSION)
REPO=$(clean REPO)
[[ "${RELEASE}" == release/* ]] || fail "no valid release branch (got '${RELEASE}')"
[ -n "${DEFAULT_BRANCH}" ] || fail "no default branch"
[ -n "${VERSION}" ] || fail "no version"
[[ "${REPO}" =~ ^[^/[:space:]]+/[^/[:space:]]+$ ]] || fail "no valid repository (got '${REPO}')"

GIT_DIR_ABS=$(git rev-parse --absolute-git-dir) || fail "not in a git worktree"
OUT="${GIT_DIR_ABS}/release-changes-${VERSION}.md"
NOTES="${GIT_DIR_ABS}/release-notes-${VERSION}.md"

PRS=$(gh_retry gh pr list --repo "${REPO}" --base "${RELEASE}" --state merged --limit 300 \
  --json number,title,body,url,mergedAt) || fail "could not list the PRs merged into ${RELEASE}"
PR_COUNT=$(jq 'length' <<< "${PRS}")

# The issues each body closes: GitHub's closing keywords followed by #N.
closes_of() { # BODY
  grep -oiE '(close[sd]?|fix(e[sd])?|resolve[sd]?)[[:space:]]+#[0-9]+' <<< "$1" \
    | grep -oE '[0-9]+$' | awk '!seen[$0]++' || true
}

{
  echo "# Changes in ${VERSION}"
  echo
  echo "Release branch \`${RELEASE}\`, into \`${DEFAULT_BRANCH}\`. ${PR_COUNT} PR(s) merged into it."
  echo
  echo "## Merged PRs"
  echo
  if [ "${PR_COUNT}" -eq 0 ]; then
    echo "None."
    echo
  fi
  i=0
  while [ "${i}" -lt "${PR_COUNT}" ]; do
    pr=$(jq -c --argjson i "${i}" '.[$i]' <<< "${PRS}")
    num=$(jq -r '.number' <<< "${pr}")
    echo "### #${num}: $(jq -r '.title' <<< "${pr}")"
    echo
    body=$(jq -r '.body // ""' <<< "${pr}")
    summary=$(awk '/^## /{ if (on) exit; if ($0 ~ /^## Summary[[:space:]]*$/) { on = 1; next } } on' <<< "${body}")
    [ -n "${summary}" ] || summary=$(awk 'NF { p = 1 } p && !NF { exit } p' <<< "${body}")
    summary=$(printf '%s' "${summary}" | sed '/^<!--.*-->$/d')
    if [ "${#summary}" -gt 1500 ]; then
      summary="${summary:0:1500} …"
    fi
    printf '%s\n\n' "${summary:-"(no summary)"}"
    for n in $(closes_of "${body}"); do
      t=$(gh_retry gh issue view "${n}" --repo "${REPO}" --json title -q .title 2>/dev/null) || t="(title not readable)"
      echo "Closes #${n}: ${t}"
    done
    echo
    i=$((i + 1))
  done

  echo "## Previous release notes"
  echo
  prev=""
  if rel=$(gh_retry gh release view --repo "${REPO}" --json tagName,body 2>/dev/null); then
    prev=$(jq -r '"From the GitHub release \(.tagName):\n\n\(.body // "")"' <<< "${rel}")
  fi
  if [ -z "${prev}" ] && rp=$(gh_retry gh pr list --repo "${REPO}" --base "${DEFAULT_BRANCH}" --state merged \
       --search "release: in:title" --limit 10 --json number,title,body 2>/dev/null); then
    prev=$(jq -r '[ .[] | select(.title | startswith("release: ")) ] | first // empty
                  | "From the release PR #\(.number) (\(.title)):\n\n\(.body // "")"' <<< "${rp}")
  fi
  if [ -z "${prev}" ]; then
    echo "None found: this is the first release, or its notes aren't readable. Use a headline paragraph, sections by area, upgrade notes and the list of PRs."
  elif [ "${#prev}" -gt 8000 ]; then
    printf '%s …\n' "${prev:0:8000}"
  else
    printf '%s\n' "${prev}"
  fi
  echo

  echo "## Test results"
  echo
  release_test_lines "${PRIOR_CONTEXTS:-[]}"
  echo

  notes=$(release_gate_notes "${PRIOR_CONTEXTS:-[]}")
  if [ -n "${notes}" ]; then
    echo "## Notes from the repo's hooks"
    echo
    printf '%s\n' "${notes}" | sed 's/^/- /'
    echo
  fi
} > "${OUT}" || fail "could not write ${OUT}"

jq -n --arg f "${OUT}" --arg n "${NOTES}" --arg c "Gathered ${PR_COUNT} merged PR(s) for the ${VERSION} notes." \
  '{markers: [], context: $c, release_changes_file: $f, release_notes_file: $n}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

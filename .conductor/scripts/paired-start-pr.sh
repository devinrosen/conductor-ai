#!/usr/bin/env bash
# paired-start-pr.sh — `paired-start`'s eighth step (#4389): pushes the worktree's branch and opens
# its PR into release/<host version>, or reuses the one that is open. Each run (after an agent's CI
# fix too) rewrites the PR's description from what the run knows:
#   ## Summary        the pairing and the library commit Cargo.lock names
#   ## Checks         the lock (only the library's packages changed, and the packages added),
#                     clippy, and the database check of paired-start-database
#   ## Schema         each raised schema version
#   ## Agent changes  what the fix agents changed and why (paired-start-changes.md in the
#                     worktree's git directory), or none
#   ## Golden files   each snapshot or golden file the PR changes, or none
# The title is the subject of the PR's first commit, the switch. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, LIBRARY_REPO, LIBRARY_SHA, HOST_VERSION, HOST_REPO, LOCK_ADDED,
#      SCHEMA_RAISED, DB_RESULT, WORKFLOW_RUN_ID, DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run).
# Emits: paired_pr_number, paired_pr_url, paired_pr_head (the commit pushed), paired_agent_lines
#   (the lines the agents' commits added and removed) and paired_golden_files (", "-separated),
#   and the PR again as pr_number and pr_url, so the run's pull_request names it (#4794).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)" || exit 1
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
LIBRARY_REPO=$(paired_clean LIBRARY_REPO)
LIBRARY_SHA=$(paired_clean LIBRARY_SHA)
HOST_VERSION=$(paired_clean HOST_VERSION)
HOST_REPO=$(paired_clean HOST_REPO)
LOCK_ADDED=$(paired_clean LOCK_ADDED)
SCHEMA_RAISED=$(paired_clean SCHEMA_RAISED)
DB_RESULT=$(paired_clean DB_RESULT)
WORKFLOW_RUN_ID=$(paired_clean WORKFLOW_RUN_ID)

emit() { # CONTEXT NUMBER URL HEAD LINES GOLDEN
  paired_emit "$1" --arg paired_pr_number "$2" --arg paired_pr_url "$3" --arg paired_pr_head "$4" \
    --arg paired_agent_lines "$5" --arg paired_golden_files "$6" --arg pr_number "$2" --arg pr_url "$3"
}
if paired_dry_run; then
  emit "[dry run] nothing was pushed, and no PR was opened." "" "" "" 0 ""
  exit 0
fi
for v in LIBRARY LIBRARY_VERSION LIBRARY_REPO HOST_VERSION HOST_REPO; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-start-check exports it"
done

BASE="release/${HOST_VERSION}"
BASE_REF="origin/${BASE}"
SWITCH_SUBJECT="build: take ${LIBRARY} from its release/${LIBRARY_VERSION} branch"
DOCS_SUBJECT="docs: regenerate the API and CLI reference for ${LIBRARY}'s release/${LIBRARY_VERSION}"
ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
GIT_DIR_WT=$(git rev-parse --absolute-git-dir) || paired_fail "not in a git worktree"
CHANGES="${GIT_DIR_WT}/paired-start-changes.md"
BRANCH=$(git symbolic-ref --quiet --short HEAD) || paired_fail "the worktree is on a detached HEAD"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/paired_start_pr.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -rf "${SCRATCH}"' EXIT

[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || paired_refuse "${ROOT} has uncommitted changes; commit or discard them and resume"
git fetch --quiet origin "${BASE}" || paired_fail "could not fetch ${BASE} from origin"
TITLE=$(git log --reverse --format=%s "${BASE_REF}..HEAD" | head -n 1)
[ -n "${TITLE}" ] || paired_refuse "the worktree's branch has no commit that ${BASE} lacks; nothing to open a PR for"

# The agents' lines: every commit but the switch and the regenerated docs.
AGENT_LINES=$(git log --format='@@%s' --numstat "${BASE_REF}..HEAD" | awk -v sw="@@${SWITCH_SUBJECT}" -v docs="@@${DOCS_SUBJECT}" '
  /^@@/ { skip = ($0 == sw || $0 == docs); next }
  !skip && NF >= 3 && $1 ~ /^[0-9]+$/ && $2 ~ /^[0-9]+$/ { n += $1 + $2 }
  END { print n + 0 }')
GOLDEN=$(git diff --name-only "${BASE_REF}...HEAD" | awk '/\.snap$|(^|\/)snapshots\/|\.golden$/')

HEAD_SHA=$(git rev-parse HEAD)
PUSHED=$(git_push_retry origin "HEAD:refs/heads/${BRANCH}" 2>&1) \
  || paired_fail "could not push ${BRANCH}: $(paired_flat "$(tail -n 3 <<< "${PUSHED}")")"

BODY="${SCRATCH}/body.md"
{
  echo "## Summary"
  echo
  echo "conductor ${HOST_VERSION} is paired with ${LIBRARY} ${LIBRARY_VERSION}, so it builds on ${LIBRARY}'s \`release/${LIBRARY_VERSION}\` branch until that is published: \`[patch.crates-io]\` in the root \`Cargo.toml\`, and \`${LIBRARY}-test-support\` on the same branch.${LIBRARY_SHA:+ The library commit is ${LIBRARY_REPO}@${LIBRARY_SHA:0:12}.}"
  echo
  echo "## Checks"
  echo
  echo "- \`Cargo.lock\`: only ${LIBRARY}'s packages changed, edited by hand, not with \`cargo update\`, and \`cargo metadata --locked\` accepts it.$( [ -z "${LOCK_ADDED}" ] || echo " Added, because ${LIBRARY}'s branch needs them: ${LOCK_ADDED}.")"
  echo "- \`cargo clippy --workspace --all-targets --locked -- -D warnings\` passed, with a scratch \`CONDUCTOR_HOME\`."
  echo "- The database: ${DB_RESULT:-not checked.}"
  echo
  echo "## Schema"
  echo
  if [ -n "${SCHEMA_RAISED}" ]; then
    echo "Raised: ${SCHEMA_RAISED}. Upgrade all installed binaries together: an older one refuses the database once a build of this opens it."
  else
    echo "No schema version changes."
  fi
  echo
  echo "## Agent changes"
  echo
  if [ -s "${CHANGES}" ]; then
    cat "${CHANGES}"
  else
    echo "None: the switch compiled as it is."
  fi
  echo
  echo "## Golden files"
  echo
  if [ -n "${GOLDEN}" ]; then
    sed 's/.*/- `&`/' <<< "${GOLDEN}"
  else
    echo "None."
  fi
  echo
  echo "Opened by the \`paired-start\` workflow${WORKFLOW_RUN_ID:+ (run ${WORKFLOW_RUN_ID})}, which squash-merges it after CI and a person's approval."
} > "${BODY}"
{ printf '%s\n\n' "${TITLE}"; cat "${BODY}"; } > "${SCRATCH}/check.txt"
check_text_before_post "${HOST_REPO}" "${SCRATCH}/check.txt" \
  || paired_fail "not posting the PR's description: its text names a private registered repo (${CHECK_TEXT_MATCHES})"

find_pr() {
  gh_retry gh pr list --repo "${HOST_REPO}" --head "${BRANCH}" --base "${BASE}" --state open --limit 5 \
    --json number,url < /dev/null
}
OPEN=$(find_pr) || paired_fail "could not look for an open PR of ${BRANCH}"
NUMBER=$(jq -r '.[0].number // ""' <<< "${OPEN}")
URL=$(jq -r '.[0].url // ""' <<< "${OPEN}")
if [ -z "${NUMBER}" ]; then
  gh_retry gh pr create --repo "${HOST_REPO}" --base "${BASE}" --head "${BRANCH}" --title "${TITLE}" \
    --body-file "${BODY}" < /dev/null >&2 || paired_fail "gh pr create failed for ${BRANCH}; resume to try again"
  for delay in 0 2 5 10; do
    [ "${delay}" -eq 0 ] || sleep "${delay}"
    OPEN=$(find_pr) || continue
    NUMBER=$(jq -r '.[0].number // ""' <<< "${OPEN}")
    URL=$(jq -r '.[0].url // ""' <<< "${OPEN}")
    [ -z "${NUMBER}" ] || break
  done
  [ -n "${NUMBER}" ] || paired_fail "opened the PR of ${BRANCH} but could not read it back; resume to reuse it"
  DID="Opened"
else
  gh_retry gh pr edit "${NUMBER}" --repo "${HOST_REPO}" --body-file "${BODY}" < /dev/null >&2 \
    || paired_fail "could not update the description of PR #${NUMBER}"
  DID="Updated"
fi
emit "${DID} PR #${NUMBER} into ${BASE} at ${HEAD_SHA:0:12}." "${NUMBER}" "${URL}" "${HEAD_SHA}" "${AGENT_LINES}" \
  "$(paired_join ', ' "${GOLDEN}")"

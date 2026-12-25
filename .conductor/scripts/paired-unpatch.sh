#!/usr/bin/env bash
# paired-unpatch.sh — `paired-release`'s unpatch step (#4288): moves the host from the library's
# release branch to the crates just published, and opens the PR that paired-unpatch-merge merges.
#
# In the conductor worktree chore-<library>-<version>, cut from release/<host version>:
#   1. the root Cargo.toml loses `[patch.crates-io]` with the comment above it (refused when it
#      patches another crate too); every `<library>-*` requirement goes to the version; and
#      <library>-test-support, which isn't on crates.io, is pinned to the tag
#      <library>-flow-v<version>;
#   2. `cargo update` runs for the library's crates only, again after a pause while the crates.io
#      index doesn't show them yet;
#   3. Cargo.lock is checked against the release branch's: it refuses when another package's name,
#      version, source or checksum changed, and unless every `<library>-*` package comes from
#      crates.io at the version (<library>-test-support from its tag). A `<library>-*` crate that
#      <library>-test-support depends on by path also comes from the tag, as a second copy (#4422):
#      that copy is accepted only at the version, beside the crate's crates.io copy at the version;
#   4. the workspace build and clippy run (log: paired-unpatch.log in that worktree's git
#      directory), and the branch is pushed and its PR opened, with the checks in its description.
#      The PR's CI runs the tests, and paired-unpatch-merge waits for it (#4368).
# A resume reuses the worktree, its commit, a build and clippy that passed on it and its PR. A merged PR, or a
# release branch already on the published crates, leaves nothing to do. A refusal before the commit
# puts the files back. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, LIBRARY_REPO, HOST_VERSION, HOST_REPO, HOST_SLUG (the host's
#      conductor repo slug), LIBRARY_SHA, WORKFLOW_RUN_ID, DRY_RUN and CONDUCTOR_DRY_RUN
#      (paired_dry_run), PAIRED_INDEX_DELAYS (the pauses between cargo update tries, default
#      "15 30 60 120 240").
# Emits: paired_pr_number, paired_pr_head, paired_unpatch_path, and paired_pr_merged ("true" when
#   nothing is left to merge, else "false").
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
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
LIBRARY_REPO=$(paired_clean LIBRARY_REPO)
LIBRARY_SHA=$(paired_clean LIBRARY_SHA)
HOST_VERSION=$(paired_clean HOST_VERSION)
HOST_REPO=$(paired_clean HOST_REPO)
HOST_SLUG=$(paired_clean HOST_SLUG)
WORKFLOW_RUN_ID=$(paired_clean WORKFLOW_RUN_ID)
INDEX_DELAYS=$(paired_clean PAIRED_INDEX_DELAYS)
[ -n "${INDEX_DELAYS}" ] || INDEX_DELAYS="15 30 60 120 240"

emit() { # CONTEXT NUMBER HEAD PATH MERGED
  paired_emit "$1" --arg paired_pr_number "$2" --arg paired_pr_head "$3" \
    --arg paired_unpatch_path "$4" --arg paired_pr_merged "$5"
}
if paired_dry_run; then
  emit "[dry run] the host still builds on ${LIBRARY}'s release branch." "" "" "" true
  exit 0
fi
for v in LIBRARY LIBRARY_VERSION LIBRARY_REPO HOST_VERSION HOST_REPO HOST_SLUG; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-check exports it"
done
[[ "${LIBRARY}" =~ ^[A-Za-z0-9_-]+$ ]] || paired_fail "not a crate prefix: '${LIBRARY}'"

TAG="${LIBRARY}-flow-v${LIBRARY_VERSION}"
UNPUBLISHED="${LIBRARY}-test-support"
CRATES_IO="registry+https://github.com/rust-lang/crates.io-index"
BASE="release/${HOST_VERSION}"
BRANCH="chore/${LIBRARY}-${LIBRARY_VERSION}"
WT_NAME="chore-${LIBRARY}-${LIBRARY_VERSION}"
SUBJECT="build: take ${LIBRARY} ${LIBRARY_VERSION} from crates.io and drop the release-branch patch"

SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/paired_unpatch.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -rf "${SCRATCH}"' EXIT

find_pr() { # STATE
  gh_retry gh pr list --repo "${HOST_REPO}" --head "${BRANCH}" --base "${BASE}" --state "$1" --limit 5 \
    --json number,url,headRefOid
}

# from_tag SOURCE — whether a Cargo.lock source is the library's repo at exactly the release tag.
from_tag() {
  case "$1" in
    "git+https://github.com/${LIBRARY_REPO}?tag=${TAG}#"* | "git+https://github.com/${LIBRARY_REPO}.git?tag=${TAG}#"*) return 0 ;;
    *) return 1 ;;
  esac
}

# lock_problems BASE_LOCK NEW_LOCK — one line per reason the new lock can't be merged. Besides
# ${UNPUBLISHED}, a library package may come from the tag only at the version and beside its
# crates.io copy at the version: one that ${UNPUBLISHED} depends on by path.
lock_problems() {
  local moved name ver src
  paired_lock_packages "$1" | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) != 1' | LC_ALL=C sort > "${SCRATCH}/base.pkgs"
  paired_lock_packages "$2" | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) != 1' | LC_ALL=C sort > "${SCRATCH}/new.pkgs"
  moved=$(comm -3 "${SCRATCH}/base.pkgs" "${SCRATCH}/new.pkgs" | awk '{ print $1 }' | LC_ALL=C sort -u)
  [ -z "${moved}" ] \
    || echo "cargo update changed packages that aren't ${LIBRARY}'s in Cargo.lock: $(paired_join ', ' "${moved}")"
  paired_lock_packages "$2" | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) == 1' > "${SCRATCH}/library.pkgs"
  [ -s "${SCRATCH}/library.pkgs" ] || echo "Cargo.lock has no ${LIBRARY}-* package"
  awk -F '\t' -v s="${CRATES_IO}" -v v="${LIBRARY_VERSION}" '$3 == s && $2 == v { print $1 }' \
    "${SCRATCH}/library.pkgs" > "${SCRATCH}/published.names"
  while IFS=$'\t' read -r name ver src _; do
    if [ "${name}" = "${UNPUBLISHED}" ]; then
      from_tag "${src}" || echo "${name} comes from ${src}, not from the tag ${TAG}"
    elif [ "${src}" != "${CRATES_IO}" ]; then
      if ! { from_tag "${src}" && [ "${ver}" = "${LIBRARY_VERSION}" ] \
             && grep -qxF -- "${name}" "${SCRATCH}/published.names"; }; then
        echo "${name} comes from ${src}, not from crates.io"
      fi
    fi
    [ "${ver}" = "${LIBRARY_VERSION}" ] || echo "${name} is at ${ver}, not ${LIBRARY_VERSION}"
  done < "${SCRATCH}/library.pkgs"
}

# ---------------------------------------------------------------- nothing left to do?
git fetch --quiet origin "${BASE}" || paired_fail "could not fetch ${BASE} from origin"
BASE_REF="origin/${BASE}"
git show "${BASE_REF}:Cargo.lock" > "${SCRATCH}/base.lock" || paired_fail "no Cargo.lock on ${BASE_REF}"
git show "${BASE_REF}:Cargo.toml" > "${SCRATCH}/base.toml" || paired_fail "no Cargo.toml on ${BASE_REF}"
if ! grep -qE '^[[:space:]]*\[patch' "${SCRATCH}/base.toml" \
   && [ -z "$(lock_problems "${SCRATCH}/base.lock" "${SCRATCH}/base.lock")" ]; then
  MERGED=$(find_pr merged) || paired_fail "could not look for a merged PR of ${BRANCH}"
  NUMBER=$(jq -r '.[0].number // ""' <<< "${MERGED}")
  emit "${BASE} already takes ${LIBRARY} ${LIBRARY_VERSION} from crates.io${NUMBER:+ (PR #${NUMBER}, merged)}." \
    "${NUMBER}" "" "" true
  exit 0
fi

# ---------------------------------------------------------------- the worktree
WT=$(paired_ensure_worktree "${HOST_SLUG}" "${WT_NAME}" "${BASE}") || paired_fail "no worktree to unpatch in"
cd "${WT}" || paired_fail "could not enter ${WT}"
GIT_DIR_WT=$(git rev-parse --absolute-git-dir) || paired_fail "${WT} is not a git worktree"
[ -z "$(git status --porcelain --untracked-files=no)" ] \
  || paired_refuse "${WT} has uncommitted changes; commit or discard them (git -C ${WT} checkout -- .) and resume"
git fetch --quiet origin "${BASE}" || paired_fail "could not fetch ${BASE} from origin"

if git log --format=%s "${BASE_REF}..HEAD" | grep -xF -- "${SUBJECT}" >/dev/null; then
  if ! git merge-base --is-ancestor "${BASE_REF}" HEAD; then
    if ! git merge --quiet --no-edit "${BASE_REF}" >&2; then
      git merge --abort 2>/dev/null
      paired_refuse "${BASE} moved and conflicts with the unpatch commit in ${WT}; merge ${BASE_REF} there by hand and resume"
    fi
  fi
else
  git merge --quiet --ff-only "${BASE_REF}" >&2 \
    || paired_refuse "${WT} has commits of its own that ${BASE} lacks; reset it (git -C ${WT} reset --hard ${BASE_REF}) and resume"

  # -------------------------------------------------------------- the manifests
  # give_up MSG — put the files back, then refuse.
  give_up() { git checkout --quiet -- . ; paired_refuse "$1"; }

  OTHER=$(awk -v p="${LIBRARY}-" '
    /^[ \t]*\[/ { in_patch = ($0 ~ /^[ \t]*\[patch\.crates-io\][ \t]*(#.*)?$/)
                  if (!in_patch && $0 ~ /^[ \t]*\[patch/) print $0
                  next }
    in_patch && /^[ \t]*[A-Za-z0-9_"-]+[ \t]*=/ { n = $1; gsub(/"/, "", n); sub(/=.*/, "", n); if (index(n, p) != 1) print n }
  ' Cargo.toml)
  [ -z "${OTHER}" ] \
    || give_up "Cargo.toml patches more than ${LIBRARY}'s crates ($(paired_join ', ' "${OTHER}")); remove [patch.crates-io] by hand"

  # Drop the section and the comment block right above it, and leave no double blank line.
  awk '
    { line[NR] = $0 }
    END {
      for (i = 1; i <= NR; i++) {
        if (line[i] ~ /^[ \t]*\[patch\.crates-io\]/) {
          for (j = i - 1; j >= 1 && line[j] ~ /^[ \t]*#/; j--) drop[j] = 1
          drop[i] = 1
          for (j = i + 1; j <= NR && line[j] !~ /^[ \t]*\[/; j++) last = j
          # A comment block right above the next section belongs to that section.
          if (j <= NR) while (last > i && line[last] ~ /^[ \t]*#/) last--
          for (j = i + 1; j <= last; j++) drop[j] = 1
        }
      }
      n = 0
      for (i = 1; i <= NR; i++) {
        if (drop[i]) continue
        if (line[i] ~ /^[ \t]*$/) { blank = 1; continue }
        if (blank && n > 0) print ""
        blank = 0; n++
        print line[i]
      }
    }' Cargo.toml > "${SCRATCH}/Cargo.toml" && cat "${SCRATCH}/Cargo.toml" > Cargo.toml \
    || give_up "could not edit Cargo.toml"

  while IFS= read -r manifest; do
    [ -n "${manifest}" ] || continue
    sed -E \
      -e "/^${UNPUBLISHED}[[:space:]]*=/s/(branch|tag|rev)[[:space:]]*=[[:space:]]*\"[^\"]*\"/tag = \"${TAG}\"/" \
      -e "/^${UNPUBLISHED}[[:space:]]*=/b" \
      -e "s/^(${LIBRARY}-[A-Za-z0-9_-]+[[:space:]]*=[[:space:]]*)\"[^\"]*\"/\\1\"${LIBRARY_VERSION}\"/" \
      -e "/^${LIBRARY}-[A-Za-z0-9_-]+[[:space:]]*=[[:space:]]*\\{/s/version[[:space:]]*=[[:space:]]*\"[^\"]*\"/version = \"${LIBRARY_VERSION}\"/" \
      "${manifest}" > "${SCRATCH}/manifest" && cat "${SCRATCH}/manifest" > "${manifest}" \
      || give_up "could not edit ${manifest}"
  done <<< "$(git ls-files -- Cargo.toml '*/Cargo.toml')"

  # -------------------------------------------------------------- the lock
  SPECS=()
  while IFS= read -r name; do
    [ -z "${name}" ] || SPECS+=(-p "${name}")
  done <<< "$(paired_lock_packages "${SCRATCH}/base.lock" | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) == 1 && !seen[$1]++ { print $1 }')"
  [ "${#SPECS[@]}" -gt 0 ] || give_up "Cargo.lock on ${BASE} has no ${LIBRARY}-* package"
  UPDATED=""
  for delay in ${INDEX_DELAYS} ""; do
    if OUT=$(cargo update "${SPECS[@]}" 2>&1 < /dev/null); then
      UPDATED=1
      break
    fi
    printf '%s\n' "${OUT}" >&2
    git checkout --quiet -- Cargo.lock
    [ -n "${delay}" ] || break
    echo "cargo update failed; crates.io may not show ${LIBRARY} ${LIBRARY_VERSION} yet. Trying again in ${delay}s." >&2
    sleep "${delay}"
  done
  [ -n "${UPDATED}" ] \
    || give_up "cargo update of ${LIBRARY}'s crates failed: $(grep -m 1 '^error' <<< "${OUT}" || tail -n 1 <<< "${OUT}")"
  PROBLEMS=$(lock_problems "${SCRATCH}/base.lock" Cargo.lock)
  [ -z "${PROBLEMS}" ] || give_up "$(paired_join '; ' "${PROBLEMS}")"

  git add -u && git commit --quiet -m "${SUBJECT}" -m "${LIBRARY} ${LIBRARY_VERSION} is published. Remove [patch.crates-io], raise every ${LIBRARY}-* requirement to ${LIBRARY_VERSION} and pin ${UNPUBLISHED} to the ${TAG} tag. Cargo.lock changes only ${LIBRARY}'s crates." >&2 \
    || paired_fail "could not commit in ${WT}"
fi

# Checked for a reused commit too: nothing reaches the PR with another source.
PROBLEMS=$(lock_problems "${SCRATCH}/base.lock" Cargo.lock)
[ -z "${PROBLEMS}" ] || paired_refuse "the unpatch commit in ${WT} can't be merged: $(paired_join '; ' "${PROBLEMS}")"
if grep -qE '^[[:space:]]*\[patch' Cargo.toml; then
  paired_refuse "Cargo.toml in ${WT} still has a [patch] section"
fi
# The library's crates that are in the lock from the tag too, beside their crates.io copy.
TAG_COPIES=""
while IFS=$'\t' read -r name _ src _; do
  if [ -z "${name}" ] || [ "${name}" = "${UNPUBLISHED}" ] || [ "${src}" = "${CRATES_IO}" ] \
     || ! from_tag "${src}"; then
    continue
  fi
  case $'\n'"${TAG_COPIES}"$'\n' in *$'\n'"${name}"$'\n'*) continue ;; esac
  TAG_COPIES="${TAG_COPIES:+${TAG_COPIES}$'\n'}${name}"
done <<< "$(paired_lock_packages Cargo.lock | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) == 1')"

# ---------------------------------------------------------------- the build and clippy
HEAD_SHA=$(git rev-parse HEAD)
CHECKED="Build and clippy passed; this PR's CI runs the tests."
CHECKED_FILE="${GIT_DIR_WT}/paired-build-checked"
LOG="${GIT_DIR_WT}/paired-unpatch.log"
run_check() { # LABEL COMMAND…
  local label="$1"
  shift
  echo "== ${label}: $*" >> "${LOG}"
  if ! env -u DRY_RUN "$@" >> "${LOG}" 2>&1 < /dev/null; then
    tail -n 30 "${LOG}" >&2
    paired_fail "${label} failed with ${LIBRARY} ${LIBRARY_VERSION} from crates.io: \`$*\`; the log is ${LOG}"
  fi
}
CHECKED_SHA=""
[ ! -f "${CHECKED_FILE}" ] || read -r CHECKED_SHA < "${CHECKED_FILE}" || true
if [ "${CHECKED_SHA}" != "${HEAD_SHA}" ]; then
  : > "${LOG}" || paired_fail "could not write ${LOG}"
  run_check build cargo build --workspace
  run_check clippy cargo clippy --workspace --all-targets -- -D warnings
  printf '%s\n' "${HEAD_SHA}" > "${CHECKED_FILE}"
fi

# ---------------------------------------------------------------- the PR
PUSHED=$(git_push_retry origin "HEAD:refs/heads/${BRANCH}" 2>&1) \
  || paired_fail "could not push ${BRANCH}: $(tail -n 3 <<< "${PUSHED}")"
OPEN=$(find_pr open) || paired_fail "could not look for an open PR of ${BRANCH}"
NUMBER=$(jq -r '.[0].number // ""' <<< "${OPEN}")
if [ -z "${NUMBER}" ]; then
  BODY="${SCRATCH}/body.md"
  {
    echo "## Summary"
    echo
    echo "${LIBRARY} ${LIBRARY_VERSION} is published. Remove \`[patch.crates-io]\`, raise every \`${LIBRARY}-*\` requirement to ${LIBRARY_VERSION} and pin \`${UNPUBLISHED}\` to the \`${TAG}\` tag, so that ${HOST_VERSION} builds from published crates."
    echo
    echo "## Checks"
    echo
    if [ -z "${TAG_COPIES}" ]; then
      echo "- \`Cargo.lock\`: only ${LIBRARY}'s crates changed. Each published one comes from crates.io at ${LIBRARY_VERSION}, and \`${UNPUBLISHED}\` from the tag."
    else
      echo "- \`Cargo.lock\`: only ${LIBRARY}'s crates changed. Each published one comes from crates.io at ${LIBRARY_VERSION}, and \`${UNPUBLISHED}\` from the tag. Also from the tag at ${LIBRARY_VERSION}, beside the crates.io copy, because \`${UNPUBLISHED}\` depends on it by path: $(paired_join ', ' "$(sed 's/.*/`&`/' <<< "${TAG_COPIES}")")."
    fi
    echo "- On this commit: ${CHECKED}"
    [ -z "${LIBRARY_SHA}" ] \
      || echo "- \`conductor/paired-integration\` passed on ${LIBRARY_REPO}@${LIBRARY_SHA:0:12} before the publish."
    echo
    echo "Opened by the \`paired-release\` workflow${WORKFLOW_RUN_ID:+ (run ${WORKFLOW_RUN_ID})}, which squash-merges it when CI is green."
  } > "${BODY}"
  { printf '%s\n\n' "${SUBJECT}"; cat "${BODY}"; } > "${SCRATCH}/check.txt"
  check_text_before_post "${HOST_REPO}" "${SCRATCH}/check.txt" \
    || paired_fail "not opening the PR: its text names a private registered repo (${CHECK_TEXT_MATCHES})"
  gh_retry gh pr create --repo "${HOST_REPO}" --base "${BASE}" --head "${BRANCH}" --title "${SUBJECT}" \
    --body-file "${BODY}" >&2 || paired_fail "gh pr create failed for ${BRANCH}; resume to try again"
  # GitHub can take a moment to list a new PR.
  for delay in 0 2 5 10; do
    [ "${delay}" -eq 0 ] || sleep "${delay}"
    OPEN=$(find_pr open) || continue
    NUMBER=$(jq -r '.[0].number // ""' <<< "${OPEN}")
    [ -z "${NUMBER}" ] || break
  done
  [ -n "${NUMBER}" ] || paired_fail "opened the PR of ${BRANCH} but could not read it back; resume to reuse it"
fi
emit "PR #${NUMBER} takes ${LIBRARY} ${LIBRARY_VERSION} from crates.io on ${BASE}: only ${LIBRARY}'s crates changed in Cargo.lock. ${CHECKED}" \
  "${NUMBER}" "${HEAD_SHA}" "${WT}" false

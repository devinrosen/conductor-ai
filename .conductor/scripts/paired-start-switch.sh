#!/usr/bin/env bash
# paired-start-switch.sh — `paired-start`'s third step (#4389): the host takes the library from its
# release branch, as docs/development.md ("Building on an unreleased runkon") says, with nothing
# else in Cargo.lock moved.
#
# The inputs are HEAD's files, never the working ones, so a second run, or a run after a dry run,
# writes the same bytes:
#   1. The root Cargo.toml gets the [patch.crates-io] section, with its comment, with one entry on
#      `branch = "release/<library version>"` for each <library>-* crate that Cargo.lock takes from
#      crates.io. <library>-test-support, which isn't on crates.io, is pointed at the same branch
#      in every manifest that names it.
#   2. Cargo.lock is edited by hand, not with `cargo update -p`, which moves unrelated packages
#      too (windows-sys and socket2 for 0.45.0): each <library>-* package's source becomes the
#      branch's head commit and its checksum goes. A second copy of a library crate (the one
#      <library>-test-support took from its tag) is dropped, and the dependency strings that told
#      the copies apart lose the part that did.
#   3. `cargo metadata --locked` must accept the result. When it doesn't (a library crate on the
#      branch needs a package that isn't locked yet, or a version moved on the branch), cargo
#      resolves once without --locked, and --locked must then pass. Either way no package that
#      isn't the library's may change its name, version, source or checksum: only additions are
#      allowed, and they are listed. Every <library>-* package must then come from the branch.
#   4. Outside a dry run the result is committed as `build: take <library> from its
#      release/<library version> branch`. A refusal puts the files back.
# A HEAD whose Cargo.toml already takes the library from the branch (a resume) is reused: its lock
# is checked again, and nothing is written. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, LIBRARY_REPO, HOST_VERSION (from paired-start-check), DRY_RUN and
#      CONDUCTOR_DRY_RUN (paired_dry_run), PAIRED_CARGO (default cargo).
# Emits: paired_library_sha (the library commit Cargo.lock names) and paired_lock_added (the
#   packages that weren't locked before, "name version, …").
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
LIBRARY_REPO=$(paired_clean LIBRARY_REPO)
HOST_VERSION=$(paired_clean HOST_VERSION)
CARGO=$(paired_clean PAIRED_CARGO)
[ -n "${CARGO}" ] || CARGO=cargo
for v in LIBRARY LIBRARY_VERSION LIBRARY_REPO HOST_VERSION; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-start-check exports it"
done
[[ "${LIBRARY}" =~ ^[A-Za-z0-9_-]+$ ]] || paired_fail "not a crate prefix: '${LIBRARY}'"

BRANCH="release/${LIBRARY_VERSION}"
UNPUBLISHED="${LIBRARY}-test-support"
CRATES_IO="registry+https://github.com/rust-lang/crates.io-index"
GIT_URL="https://github.com/${LIBRARY_REPO}"
# How cargo writes a branch source: the slash encoded.
SOURCE_PREFIX="git+${GIT_URL}?branch=release%2F${LIBRARY_VERSION}#"
SUBJECT="build: take ${LIBRARY} from its ${BRANCH} branch"

ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/paired_start_switch.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -rf "${SCRATCH}"' EXIT

MANIFESTS=$(git ls-tree -r --name-only HEAD | awk '$0 == "Cargo.toml" || /\/Cargo\.toml$/')
[ -n "${MANIFESTS}" ] || paired_fail "HEAD has no Cargo.toml"
git show HEAD:Cargo.toml > "${SCRATCH}/root.toml" || paired_fail "no Cargo.toml at HEAD"
git show HEAD:Cargo.lock > "${SCRATCH}/base.lock" || paired_fail "no Cargo.lock at HEAD"

# library_problems LOCK — one line per library package that doesn't come from the branch.
library_problems() {
  local name src
  while IFS=$'\t' read -r name _ src _; do
    [ -n "${name}" ] || continue
    case "${src}" in
      "${SOURCE_PREFIX}"*) ;;
      *) echo "${name} comes from ${src}, not from ${LIBRARY}'s ${BRANCH}" ;;
    esac
  done <<< "$(paired_lock_packages "$1" | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) == 1')"
}
# lock_sha LOCK — the library commit LOCK names.
lock_sha() {
  paired_lock_packages "$1" | awk -F '\t' -v p="${SOURCE_PREFIX}" 'index($3, p) == 1 { sub(/^.*#/, "", $3); print $3; exit }'
}
# check_lock BASE NEW — sets PROBLEMS, the reasons NEW can't be used, one a line, and ADDED, the
# packages NEW has that BASE hasn't.
ADDED=""
PROBLEMS=""
check_lock() {
  local diff removed
  ADDED=""
  PROBLEMS=""
  if ! diff=$(paired_lock_diff "$1" "$2" "${LIBRARY}-"); then
    PROBLEMS="could not compare the Cargo.lock files"
    return
  fi
  removed=$(awk -F '\t' '$1 == "removed" { print $2 }' <<< "${diff}" | LC_ALL=C sort -u)
  ADDED=$(awk -F '\t' '$1 == "added" { print $2 " " $3 }' <<< "${diff}")
  if [ -n "${removed}" ]; then
    PROBLEMS="Cargo.lock changed packages that aren't ${LIBRARY}'s: $(paired_join ', ' "${removed}") (only additions are allowed)"
    ADDED=""
  fi
  PROBLEMS=$(printf '%s\n%s\n' "${PROBLEMS}" "$(library_problems "$2")" | awk 'NF')
}

# ---------------------------------------------------------------- a resume
if paired_takes_branch "$(cat "${SCRATCH}/root.toml")" "${LIBRARY}" "${LIBRARY_VERSION}"; then
  BASE_NOTE=""
  if ! paired_dry_run; then
    git fetch --quiet origin "release/${HOST_VERSION}" 2>/dev/null \
      || paired_fail "could not fetch release/${HOST_VERSION} from origin"
    git show "origin/release/${HOST_VERSION}:Cargo.lock" > "${SCRATCH}/release.lock" \
      || paired_fail "no Cargo.lock on origin/release/${HOST_VERSION}"
    check_lock "${SCRATCH}/release.lock" "${SCRATCH}/base.lock"
    [ -z "${PROBLEMS}" ] \
      || paired_refuse "the commit that takes ${LIBRARY} from ${BRANCH} can't be used: $(paired_join '; ' "${PROBLEMS}")"
    BASE_NOTE=" Cargo.lock changes only ${LIBRARY}'s packages${ADDED:+ and adds $(paired_join ', ' "${ADDED}")}."
  fi
  SHA=$(lock_sha "${SCRATCH}/base.lock")
  paired_emit "HEAD already takes ${LIBRARY} from ${BRANCH}${SHA:+ (${LIBRARY_REPO}@${SHA:0:12})}; nothing to change.${BASE_NOTE}" \
    --arg paired_library_sha "${SHA}" --arg paired_lock_added "$(paired_join ', ' "${ADDED}")"
  exit 0
fi
! paired_has_patch "$(cat "${SCRATCH}/root.toml")" \
  || paired_refuse "Cargo.toml at HEAD already has a [patch] section that doesn't take ${LIBRARY}-flow from ${BRANCH}; remove it by hand and resume"

# Only the files this step writes may differ from HEAD.
OTHER=$(git status --porcelain --untracked-files=no | awk '{ print $NF }' \
  | grep -vxF -f <(printf 'Cargo.lock\n%s\n' "${MANIFESTS}"))
[ -z "${OTHER}" ] \
  || paired_refuse "uncommitted changes besides the manifests and Cargo.lock: $(paired_join ', ' "${OTHER}"); commit or discard them and resume"

FILES=()
while IFS= read -r f; do [ -z "${f}" ] || FILES+=("${f}"); done <<< "${MANIFESTS}"
FILES+=(Cargo.lock)
give_up() { git checkout --quiet HEAD -- "${FILES[@]}" 2>/dev/null; paired_refuse "$1"; }

SHA=$(gh_retry gh api "repos/${LIBRARY_REPO}/commits/release%2F${LIBRARY_VERSION}" --jq .sha < /dev/null 2>"${SCRATCH}/err") \
  || paired_fail "could not read the head of ${LIBRARY_REPO}'s ${BRANCH}: $(paired_flat "$(tail -n 1 "${SCRATCH}/err")")"
[[ "${SHA}" =~ ^[0-9a-f]{40}$ ]] || paired_fail "the head of ${LIBRARY_REPO}'s ${BRANCH} is not a commit ('${SHA}')"

# ---------------------------------------------------------------- the manifests
CRATES=$(paired_lock_packages "${SCRATCH}/base.lock" | awk -F '\t' -v p="${LIBRARY}-" -v s="${CRATES_IO}" -v u="${UNPUBLISHED}" \
  'index($1, p) == 1 && $3 == s && $1 != u && !seen[$1]++ { print $1 }')
[ -n "${CRATES}" ] || paired_refuse "Cargo.lock at HEAD takes no ${LIBRARY}-* crate from crates.io"

while IFS= read -r manifest; do
  [ -n "${manifest}" ] || continue
  git show "HEAD:${manifest}" \
    | sed -E "/^${UNPUBLISHED}[[:space:]]*=/s#(branch|tag|rev)[[:space:]]*=[[:space:]]*\"[^\"]*\"#branch = \"${BRANCH}\"#" \
    > "${SCRATCH}/manifest" || give_up "could not edit ${manifest}"
  if [ "${manifest}" = Cargo.toml ]; then
    # The section goes at the end, after one blank line.
    awk '{ line[NR] = $0 } END { n = NR; while (n > 0 && line[n] ~ /^[ \t]*$/) n--; for (i = 1; i <= n; i++) print line[i] }' \
      "${SCRATCH}/manifest" > "${SCRATCH}/root.new"
    {
      echo
      echo "# ${LIBRARY}'s unreleased ${LIBRARY_VERSION}, so that a gap conductor finds is fixed before ${LIBRARY}"
      echo "# publishes it (paired milestones: conductor ${HOST_VERSION} with ${LIBRARY} ${LIBRARY_VERSION}). A conductor"
      echo "# PR moves this pin (Cargo.lock) only when it uses the ${LIBRARY} change it is blocked by."
      echo "# \`paired-unpatch\` removes this section when the pair is released; \`scripts/release/bump.sh\`"
      echo "# refuses a release while it is here. Moving the pin: docs/development.md, \"Building on an"
      echo "# unreleased runkon\"."
      echo "[patch.crates-io]"
      while IFS= read -r crate; do
        echo "${crate} = { git = \"${GIT_URL}\", branch = \"${BRANCH}\" }"
      done <<< "${CRATES}"
    } >> "${SCRATCH}/root.new"
    mv "${SCRATCH}/root.new" "${SCRATCH}/manifest"
  fi
  cat "${SCRATCH}/manifest" > "${manifest}" || give_up "could not write ${manifest}"
done <<< "${MANIFESTS}"

# ---------------------------------------------------------------- the lock
# Two passes over the base lock: the first finds the library's packages and the copies that become
# duplicates, the second writes the lock.
awk -v p="${LIBRARY}-" -v src="${SOURCE_PREFIX}${SHA}" '
  function value(s) { sub(/^[^"]*"/, "", s); sub(/".*$/, "", s); return s }
  FNR == NR {
    if ($0 == "[[package]]") { b++; inpkg = 1; next }
    if ($0 ~ /^\[/) { inpkg = 0; next }
    if (inpkg && $0 ~ /^name = "/) name[b] = value($0)
    if (inpkg && $0 ~ /^version = "/) {
      v = value($0)
      if (index(name[b], p) == 1) {
        islib[b] = 1
        if ((name[b], v) in seen) dup[b] = 1
        else { seen[name[b], v] = 1; versions[name[b]]++ }
      }
    }
    next
  }
  FNR == 1 { b = 0; inpkg = 0; drop = 0; blanks = 0 }
  function out(s) {
    if (s == last && s ~ /^ "/) return
    while (blanks > 0) { print ""; blanks-- }
    print s
    last = s
  }
  {
    if ($0 == "[[package]]") { b++; inpkg = 1; drop = dup[b]; lib = islib[b] }
    else if ($0 ~ /^\[/) { inpkg = 0; drop = 0; lib = 0 }
    if (drop) next
    if ($0 ~ /^[ \t]*$/) { blanks++; next }
    if (inpkg && lib && $0 ~ /^source = "/) { out("source = \"" src "\""); next }
    if (inpkg && lib && $0 ~ /^checksum = "/) next
    if ($0 ~ /^ "/ && index(substr($0, 3), p) == 1) {
      dep = $0
      sub(/^ "/, "", dep); sub(/",?[ \t]*$/, "", dep)
      n = split(dep, part, " ")
      if (part[1] in versions) {
        if (versions[part[1]] == 1 || n < 2) { out(" \"" part[1] "\","); next }
        out(" \"" part[1] " " part[2] "\","); next
      }
    }
    out($0)
  }
' "${SCRATCH}/base.lock" "${SCRATCH}/base.lock" > "${SCRATCH}/Cargo.lock" || give_up "could not edit Cargo.lock"
cat "${SCRATCH}/Cargo.lock" > Cargo.lock || give_up "could not write Cargo.lock"

# ---------------------------------------------------------------- the checks
cargo_metadata() { # [--locked]
  env -u CONDUCTOR_DB_PATH -u DRY_RUN CONDUCTOR_HOME="${SCRATCH}/home" \
    "${CARGO}" metadata "$@" --format-version 1 < /dev/null > /dev/null 2>"${SCRATCH}/cargo.err"
}
first_error() { paired_flat "$(grep -m 1 '^error' "${SCRATCH}/cargo.err" || sed '/^[[:space:]]*$/d' "${SCRATCH}/cargo.err" | tail -n 1)"; }
RESOLVED=""
if ! cargo_metadata --locked; then
  cargo_metadata || give_up "cargo metadata can't resolve the workspace with ${LIBRARY} from ${BRANCH}: $(first_error)"
  cargo_metadata --locked || give_up "cargo metadata --locked still refuses Cargo.lock after a resolve: $(first_error)"
  RESOLVED=" cargo resolved the lock once, without --locked."
fi
check_lock "${SCRATCH}/base.lock" Cargo.lock
[ -z "${PROBLEMS}" ] || give_up "$(paired_join '; ' "${PROBLEMS}")"
SHA=$(lock_sha Cargo.lock)
ADDED_TEXT=""
[ -z "${ADDED}" ] || ADDED_TEXT=" Packages that weren't locked before, which ${LIBRARY}'s branch needs: $(paired_join ', ' "${ADDED}")."
CONTEXT="The host takes ${LIBRARY} from ${BRANCH} (${LIBRARY_REPO}@${SHA:0:12}): [patch.crates-io] for $(paired_join ', ' "${CRATES}"), ${UNPUBLISHED} on the branch. Cargo.lock changes only ${LIBRARY}'s packages.${ADDED_TEXT}${RESOLVED}"

# ---------------------------------------------------------------- the commit
if paired_dry_run; then
  paired_emit "[dry run] ${CONTEXT} Not committed." \
    --arg paired_library_sha "${SHA}" --arg paired_lock_added "$(paired_join ', ' "${ADDED}")"
  exit 0
fi
if git diff --quiet HEAD -- "${FILES[@]}"; then
  paired_fail "the switch changed nothing; HEAD's Cargo.toml should have been reused"
fi
BODY="conductor ${HOST_VERSION} is paired with ${LIBRARY} ${LIBRARY_VERSION}, so it builds on ${LIBRARY}'s ${BRANCH} branch (${LIBRARY_REPO}@${SHA:0:12}) until that is published. Cargo.lock changes only ${LIBRARY}'s crates.${ADDED_TEXT}"
git add -- "${FILES[@]}" && git commit --quiet -m "${SUBJECT}" -m "${BODY}" >&2 \
  || give_up "could not commit the switch"
paired_emit "${CONTEXT} Committed." \
  --arg paired_library_sha "${SHA}" --arg paired_lock_added "$(paired_join ', ' "${ADDED}")"

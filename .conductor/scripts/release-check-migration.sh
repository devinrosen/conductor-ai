#!/usr/bin/env bash
# release-check-migration.sh — conductor-ai's hook-release-check (#3842): a patch release
# (X.Y.Z with Z > 0) must not add a database migration (CLAUDE.md, "Choosing the version"). Always
# exports release_gate_note for the gate: "Migration: yes (<files>; <runkon changes>)",
# "Migration: no" or "Migration: unknown (<reason>)".
# Not in the pipeline base: it knows conductor-ai's migrations directory.
#
# Two kinds of migration count (#4120):
#   - conductor's own: the files directly in conductor-core/src/db_base/migrations/, named
#     <number>_<name>.sql, whose name no `migrations` folder had at the fork from
#     origin/DEFAULT_BRANCH. By name, so moving the folder adds none (#4708). Files under fixtures/
#     or another subfolder, and files of another form, aren't migrations (#4158). No migration at
#     all in the folder is an error: it has moved, and the check would say "no" forever.
#   - a runkon store's (runkon-queue, runkon-pool, any later runkon_*_schema_versions table):
#     the schema versions the release's build supports, compared with those of the previous
#     release (the build of origin/DEFAULT_BRANCH). Each changed schema is named with both
#     versions. When the runkon-* entries of Cargo.lock are the same on both sides and every one
#     is pinned (has a source), the schemas can't differ and nothing is run or built. Otherwise
#     the previous release's versions come from $PREVIOUS_CONDUCTOR, else the installed
#     `conductor` when it is the previous release's build (see installed_is_previous), else a
#     build of origin/DEFAULT_BRANCH in a temporary worktree with its own target dir (removed on
#     exit).
#     The release's come from $SMOKE_CONDUCTOR when set, else `cargo run` in this worktree.
#     A version that can't be read gives "unknown" with the reason, never "no"; it doesn't stop
#     a patch release on its own.
#
# It opens no database: the only conductor commands it runs are `--version` and
# `pipeline schema-versions`, which open none.
#
# Env: VERSION, DEFAULT_BRANCH (the migrations are the ones added since it), DRY_RUN ("true"
# builds nothing), PREVIOUS_CONDUCTOR (a command for the previous release's conductor,
# word-split), SMOKE_CONDUCTOR (the release's conductor, word-split).
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)"

VERSION=${VERSION:-}
DEFAULT_BRANCH=${DEFAULT_BRANCH:-}
DRY_RUN=${DRY_RUN:-}
PREVIOUS_CONDUCTOR=${PREVIOUS_CONDUCTOR:-}
fail() { printf 'release: %s\n' "$*" >&2; exit 1; }
[[ "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "conductor-ai versions are X.Y.Z, got '${VERSION}'"
[ -n "${DEFAULT_BRANCH}" ] || fail "no default branch"

MIGRATIONS_DIR="conductor-core/src/db_base/migrations"
git fetch --quiet origin "${DEFAULT_BRANCH}" || fail "could not fetch ${DEFAULT_BRANCH} from origin"
PREV_REF="origin/${DEFAULT_BRANCH}"
FORK=$(git merge-base "${PREV_REF}" HEAD) || fail "no common commit of HEAD and ${PREV_REF}"
# migration_names REF [DIR] — the names of REF's migrations, in DIR or in any `migrations` folder.
# awk, not grep: a grep that matches nothing exits 1 and would end the script under pipefail.
migration_names() {
  git ls-tree -r --name-only "$1" | awk -v dir="${2:-}" '
    { name = $0; sub(/.*\//, "", name); folder = substr($0, 1, length($0) - length(name) - 1) }
    name ~ /^[0-9]+_.*\.sql$/ && (dir == "" ? folder ~ /(^|\/)migrations$/ : folder == dir) { print name }' | sort -u
}
BEFORE=$(migration_names "${FORK}") || fail "could not list the migrations of ${PREV_REF}"
NOW=$(migration_names HEAD "${MIGRATIONS_DIR}") || fail "could not list the migrations of HEAD"
[ -n "${NOW}" ] || fail "no migrations in ${MIGRATIONS_DIR}: when they moved, change MIGRATIONS_DIR in $(basename "$0")"
ADDED=$(comm -13 <(printf '%s\n' "${BEFORE}") <(printf '%s\n' "${NOW}"))
NAMES=$(printf '%s\n' "${ADDED}" | sed '/^$/d' | paste -sd ',' - | sed 's/,/, /g')

# ---------------------------------------------------------------- runkon schemas

# runkon_lock_entries REF — REF's runkon-* Cargo.lock packages, one sorted "name version source
# checksum" line each; "unpinned" stands for a missing source (a path dependency or [patch]).
# Nothing when REF has no Cargo.lock.
runkon_lock_entries() {
  { git show "$1:Cargo.lock" 2> /dev/null || true; } | awk '
    function flush() {
      if (name ~ /^"runkon-/) print name, ver, (src == "" ? "unpinned" : src), sum
      name = ""; ver = ""; src = ""; sum = ""
    }
    /^\[\[package\]\]/ { flush(); next }
    /^\[/ { flush(); next }
    /^name = / { name = $3 }
    /^version = / { ver = $3 }
    /^source = / { src = $3 }
    /^checksum = / { sum = $3 }
    END { flush() }' | sort
}

# to_readings LIST — `pipeline schema-versions` lines as "<table> <version>" readings, without
# conductor's own (_conductor_meta): conductor's schema is judged by the migration files.
to_readings() {
  printf '%s\n' "$1" | awk -F '\t' 'NF == 3 && $2 != "_conductor_meta" { print $2, $3 }'
}

# The previous release's version, from [workspace.package] in its Cargo.toml.
PREV_VERSION=$({ git show "${PREV_REF}:Cargo.toml" 2> /dev/null || true; } | awk '
  /^\[/ { s = ($0 == "[workspace.package]"); next }
  s && /^version[[:space:]]*=/ { v = $0; sub(/^[^=]*=[[:space:]]*/, "", v); gsub(/"/, "", v); print v; exit }')
PREV_LABEL="${PREV_VERSION:-${PREV_REF}}"

PREV_TMP=""
cleanup() {
  if [ -n "${PREV_TMP}" ]; then
    git worktree remove --force "${PREV_TMP}/prev" > /dev/null 2>&1 || true
    rm -rf "${PREV_TMP}"
    git worktree prune > /dev/null 2>&1 || true
    PREV_TMP=""
  fi
}
trap cleanup EXIT

RUNKON_CHANGES=""
RUNKON_UNKNOWN=""
PREV_LIST=""
RELEASE_LIST=""

# installed_is_previous BINARY — whether BINARY is the previous release's build: its --version,
# "X.Y.Z (<sha> <commit time>)", names that version and a commit that is origin/DEFAULT_BRANCH or
# the v<version> tag. The number alone isn't enough: a release branch keeps it until bump.sh, so
# a build of the branch reports it too.
installed_is_previous() {
  local line sha ref commit re
  re='[[:space:]]v?([0-9]+\.[0-9]+\.[0-9]+[^[:space:]]*)[[:space:]]+\(([0-9a-f]{7,40})[[:space:]]'
  line=$("$1" --version 2> /dev/null < /dev/null || true)
  [[ "${line}" =~ ${re} ]] || return 1
  [ "${BASH_REMATCH[1]}" = "${PREV_VERSION}" ] || return 1
  sha="${BASH_REMATCH[2]}"
  for ref in "${PREV_REF}" "refs/tags/v${PREV_VERSION}"; do
    commit=$(git rev-parse --verify --quiet "${ref}^{commit}") || continue
    [[ "${commit}" != "${sha}"* ]] || return 0
  done
  return 1
}

# read_previous — sets PREV_LIST, or RUNKON_UNKNOWN with the reason.
read_previous() {
  local out installed
  if [ -n "${PREVIOUS_CONDUCTOR}" ]; then
    if ! out=$(SMOKE_CONDUCTOR="${PREVIOUS_CONDUCTOR}" branch_schema_versions); then
      RUNKON_UNKNOWN="could not read the runkon schema versions of ${PREV_LABEL}: ${out}"
      return 0
    fi
    PREV_LIST="${out}"
    return 0
  fi
  installed=$(command -v conductor 2> /dev/null || true)
  if [ -n "${installed}" ] && [ -n "${PREV_VERSION}" ] && installed_is_previous "${installed}"; then
    if ! out=$(SMOKE_CONDUCTOR="${installed}" branch_schema_versions); then
      RUNKON_UNKNOWN="could not read the runkon schema versions of ${PREV_LABEL} from the installed ${installed}: ${out}"
      return 0
    fi
    PREV_LIST="${out}"
    return 0
  fi
  if [ "${DRY_RUN}" = "true" ]; then
    RUNKON_UNKNOWN="dry run: the previous release (${PREV_LABEL}) wasn't built to read its runkon schema versions"
    return 0
  fi
  if ! PREV_TMP=$(mktemp -d "${TMPDIR:-/tmp}/release-prev.XXXXXX"); then
    PREV_TMP=""
    RUNKON_UNKNOWN="could not create a temp dir to build the previous release (${PREV_LABEL})"
    return 0
  fi
  if ! out=$(git worktree add --quiet --detach "${PREV_TMP}/prev" "${PREV_REF}" 2>&1); then
    # The first line, without a pipe: under pipefail an early-closing reader can abort the script.
    out=${out%%$'\n'*}
    RUNKON_UNKNOWN="could not check out ${PREV_REF} to build the previous release (${PREV_LABEL}): ${out}"
    return 0
  fi
  if ! out=$(
    cd "${PREV_TMP}/prev" || exit 1
    export CARGO_TARGET_DIR="${PREV_TMP}/target"
    unset VC_CONDUCTOR
    SMOKE_CONDUCTOR="" branch_schema_versions
  ); then
    RUNKON_UNKNOWN="could not read the runkon schema versions of a build of ${PREV_REF} (${PREV_LABEL}): ${out}"
    return 0
  fi
  PREV_LIST="${out}"
}

# read_release — sets RELEASE_LIST, or RUNKON_UNKNOWN with the reason.
read_release() {
  local out
  if [ "${DRY_RUN}" = "true" ] && [ -z "${SMOKE_CONDUCTOR:-}" ]; then
    RUNKON_UNKNOWN="dry run: the release wasn't built to read its runkon schema versions"
    return 0
  fi
  if ! out=$(branch_schema_versions); then
    RUNKON_UNKNOWN="could not read the runkon schema versions of the release build: ${out}"
    return 0
  fi
  RELEASE_LIST="${out}"
}

PREV_LOCK=$(runkon_lock_entries "${PREV_REF}")
RELEASE_LOCK=$(runkon_lock_entries HEAD)
if [ "${PREV_LOCK}" = "${RELEASE_LOCK}" ] && [[ "${RELEASE_LOCK}" != *" unpinned "* ]]; then
  : # The same pinned runkon crates on both sides: the same schemas.
else
  read_previous
  [ -n "${RUNKON_UNKNOWN}" ] || read_release
  cleanup
  if [ -z "${RUNKON_UNKNOWN}" ]; then
    [ "${PREV_LIST}" != none ] || PREV_LIST=""
    [ "${RELEASE_LIST}" != none ] || RELEASE_LIST=""
    RUNKON_CHANGES=$(schema_changes "$(to_readings "${PREV_LIST}")" "$(to_readings "${RELEASE_LIST}")")
  fi
fi

# ---------------------------------------------------------------- decision

FOUND="${NAMES}"
[ -z "${RUNKON_CHANGES}" ] || FOUND="${FOUND:+${FOUND}; }${RUNKON_CHANGES}"

PATCH="${VERSION##*.}"
if [ -n "${FOUND}" ] && [ "${PATCH}" != "0" ]; then
  printf 'FLOW_STOP: release not ready: %s is a patch release but adds a migration (%s); move the ticket to the next minor or renumber the milestone\n' \
    "${VERSION}" "${FOUND}" >&2
  exit 1
fi
if [ -n "${FOUND}" ] && [ -n "${RUNKON_UNKNOWN}" ]; then
  NOTE="Migration: yes (${FOUND}); runkon schemas unknown (${RUNKON_UNKNOWN}); upgrade every installed binary together."
elif [ -n "${FOUND}" ]; then
  NOTE="Migration: yes (${FOUND}); upgrade every installed binary together."
elif [ -n "${RUNKON_UNKNOWN}" ]; then
  NOTE="Migration: unknown (${RUNKON_UNKNOWN}); check the runkon schema versions before releasing; an older binary can't open a database a newer schema has migrated."
else
  NOTE="Migration: no."
fi
jq -n --arg n "${NOTE}" '{markers: [], context: $n, release_gate_note: $n}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

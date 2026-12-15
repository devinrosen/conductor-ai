#!/usr/bin/env bash
# release-check-migration.sh — conductor-ai's hook-release-check (#3842): a patch release
# (X.Y.Z with Z > 0) must not add a database migration (CLAUDE.md, "Choosing the version"). Always
# exports release_gate_note, "Migration: yes (<files>)" or "Migration: no", for the gate.
# Not in the pipeline base: it knows conductor-ai's migrations directory.
#
# Env: VERSION, DEFAULT_BRANCH (the migrations are the files added since it), DRY_RUN.
set -euo pipefail

clean() { local v="${!1:-}"; [[ "${v}" == *"{{"* ]] && v=""; printf '%s' "${v}"; }
VERSION=$(clean VERSION)
DEFAULT_BRANCH=$(clean DEFAULT_BRANCH)
fail() { printf 'release: %s\n' "$*" >&2; exit 1; }
[[ "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "conductor-ai versions are X.Y.Z, got '${VERSION}'"
[ -n "${DEFAULT_BRANCH}" ] || fail "no default branch"

MIGRATIONS_DIR="conductor-core/src/db/migrations"
git fetch --quiet origin "${DEFAULT_BRANCH}" || fail "could not fetch ${DEFAULT_BRANCH} from origin"
ADDED=$(git diff --name-only --diff-filter=A "origin/${DEFAULT_BRANCH}...HEAD" -- "${MIGRATIONS_DIR}/") \
  || fail "could not diff HEAD against origin/${DEFAULT_BRANCH}"
NAMES=$(printf '%s\n' "${ADDED}" | sed '/^$/d' | sed 's|.*/||' | paste -sd ',' - | sed 's/,/, /g')

PATCH="${VERSION##*.}"
if [ -n "${NAMES}" ] && [ "${PATCH}" != "0" ]; then
  printf 'FLOW_STOP: release not ready: %s is a patch release but adds a migration (%s); move the ticket to the next minor or renumber the milestone\n' \
    "${VERSION}" "${NAMES}" >&2
  exit 1
fi
if [ -n "${NAMES}" ]; then
  NOTE="Migration: yes (${NAMES}); upgrade every installed binary together."
else
  NOTE="Migration: no."
fi
jq -n --arg n "${NOTE}" '{markers: [], context: $n, release_gate_note: $n}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

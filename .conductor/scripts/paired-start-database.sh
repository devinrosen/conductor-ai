#!/usr/bin/env bash
# paired-start-database.sh — `paired-start`'s seventh step (#4389): the build on the library's
# branch opens a copy of the live database, and nothing in it is lost.
#
#   1. conductor is built (`cargo build --locked --bin conductor`, into CARGO_TARGET_DIR or the
#      worktree's target/).
#   2. The live database is copied with paired_db_snapshot, which reads it with
#      `sqlite3 -readonly`, into a scratch home with config.toml. The live one is only read.
#   3. Before and after the build opens the copy (`conductor repo list`, with CONDUCTOR_HOME at
#      the copy and CONDUCTOR_DB_PATH unset): every schema version (real_schema_versions),
#      `PRAGMA quick_check`, and the row counts of workflow_runs, workflow_run_steps,
#      runkon_queue_items and tickets ("none" for a table that doesn't exist).
#   4. It refuses when the build can't open the copy, a row count changed, quick_check isn't ok,
#      or a schema version went down or disappeared. A raised version is reported: every
#      installed binary has to be upgraded together when the PR merges.
# The result is recorded for HEAD in the worktree's git directory, so a resume on the same commit
# reuses it. Not in the pipeline base.
#
# Env: DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run), PAIRED_CARGO (default cargo),
#      PAIRED_CONDUCTOR_BIN (a conductor to use instead of building one), CONDUCTOR_HOME and
#      CONDUCTOR_DB_PATH (where the live database is, as conductor resolves it).
# Emits: paired_schema_raised ("runkon-queue schema 11 to 12, …", "" for none) and
#   paired_db_result (a sentence for the PR description).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

CARGO=$(paired_clean PAIRED_CARGO)
[ -n "${CARGO}" ] || CARGO=cargo
BIN=$(paired_clean PAIRED_CONDUCTOR_BIN)
TABLES="workflow_runs workflow_run_steps runkon_queue_items tickets"

if paired_dry_run; then
  paired_emit "[dry run] the live database was not copied." --arg paired_schema_raised "" \
    --arg paired_db_result "[dry run] not checked."
  exit 0
fi
command -v sqlite3 >/dev/null 2>&1 || paired_fail "sqlite3 is not installed"
ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
cd "${ROOT}" || exit 1
GIT_DIR_WT=$(git rev-parse --absolute-git-dir) || paired_fail "not in a git worktree"
LOG="${GIT_DIR_WT}/paired-start-database.log"
RECORD="${GIT_DIR_WT}/paired-start-database"
HEAD_SHA=$(git rev-parse HEAD) || paired_fail "no HEAD"

if [ -f "${RECORD}" ] && [ "$(head -n 1 "${RECORD}")" = "${HEAD_SHA}" ]; then
  SAVED=$(tail -n +2 "${RECORD}")
  if RAISED=$(jq -er '.raised' <<< "${SAVED}" 2>/dev/null) && RESULT=$(jq -er '.result' <<< "${SAVED}" 2>/dev/null); then
    paired_emit "${RESULT} (checked on this commit before)" --arg paired_schema_raised "${RAISED}" \
      --arg paired_db_result "${RESULT}"
    exit 0
  fi
fi

REAL_DB=$(real_db_path)
[ -f "${REAL_DB}" ] || paired_fail "no conductor database at ${REAL_DB} to copy"
REAL_CONFIG="${CONDUCTOR_HOME:-${HOME}/.conductor}/config.toml"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/paired_start_db.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -rf "${SCRATCH}"' EXIT
COPY_HOME="${SCRATCH}/home"
COPY="${COPY_HOME}/conductor.db"
mkdir -p "${COPY_HOME}" || paired_fail "could not make ${COPY_HOME}"
: > "${LOG}" || paired_fail "could not write ${LOG}"

if [ -z "${BIN}" ]; then
  echo "== ${CARGO} build --locked --bin conductor" >> "${LOG}"
  env -u CONDUCTOR_DB_PATH -u DRY_RUN CONDUCTOR_HOME="${SCRATCH}/build-home" \
    "${CARGO}" build --locked --bin conductor >> "${LOG}" 2>&1 < /dev/null \
    || paired_fail "cargo build --bin conductor failed: $(paired_flat "$(grep -m 1 '^error' "${LOG}" || tail -n 1 "${LOG}")"); the log is ${LOG}"
  BIN="${CARGO_TARGET_DIR:-${ROOT}/target}/debug/conductor"
fi
[ -x "${BIN}" ] || paired_fail "no conductor binary at ${BIN}"

paired_db_snapshot "${REAL_DB}" "${COPY}" 2>>"${LOG}" \
  || paired_fail "could not copy the conductor database at ${REAL_DB}: $(paired_flat "$(tail -n 1 "${LOG}")")"
if [ -f "${REAL_CONFIG}" ]; then
  cp "${REAL_CONFIG}" "${COPY_HOME}/config.toml" || paired_fail "could not copy ${REAL_CONFIG}"
fi

# reading — the schema versions, quick_check and the counts of the copy, one "key value" a line.
# Out of WAL mode first: `sqlite3 -readonly` can't open a WAL database no process holds open.
reading() {
  local versions t n
  sqlite3 "${COPY}" 'PRAGMA journal_mode = DELETE' >> "${LOG}" 2>&1 < /dev/null
  versions=$(unset CONDUCTOR_DB_PATH; CONDUCTOR_HOME="${COPY_HOME}" real_schema_versions) \
    || { echo "error the schema versions can't be read: ${versions}"; return; }
  printf '%s\n' "${versions}" | sed 's/^/schema /'
  printf 'quick_check %s\n' "$(paired_flat "$(sqlite3 -readonly "${COPY}" 'PRAGMA quick_check' 2>&1 < /dev/null | head -n 1)")"
  for t in ${TABLES}; do
    n=$(sqlite3 -readonly "${COPY}" "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = '${t}'" 2>&1 < /dev/null)
    if [ "${n}" = 1 ]; then
      n=$(sqlite3 -readonly "${COPY}" "SELECT count(*) FROM \"${t}\"" 2>&1 < /dev/null)
      [[ "${n}" =~ ^[0-9]+$ ]] || n="unreadable"
    elif [ "${n}" = 0 ]; then
      n=none
    else
      n=unreadable
    fi
    printf 'count %s %s\n' "${t}" "${n}"
  done
}
value() { awk -v k="$2" -v t="$3" '$1 == k && (t == "" || $2 == t) { print (t == "" ? $2 : $3); exit }' <<< "$1"; }

BEFORE=$(reading)
reasons=()
err=$(value "${BEFORE}" error "")
[ -z "${err}" ] || paired_fail "the copy, before the build opened it: $(awk '$1 == "error"' <<< "${BEFORE}" | cut -d ' ' -f 2-)"
echo "== ${BIN} repo list" >> "${LOG}"
if ! env -u CONDUCTOR_DB_PATH -u DRY_RUN CONDUCTOR_HOME="${COPY_HOME}" "${BIN}" repo list \
       >> "${LOG}" 2>&1 < /dev/null; then
  paired_refuse "the build on the library's branch can't open a copy of the live database (a migration failed?): $(paired_flat "$(grep -m 1 -i 'error' "${LOG}" || tail -n 1 "${LOG}")"); the log is ${LOG}"
fi
AFTER=$(reading)
if [ -n "$(value "${AFTER}" error "")" ]; then
  reasons+=("after the build opened the copy, $(awk '$1 == "error"' <<< "${AFTER}" | cut -d ' ' -f 2-)")
fi

q=$(value "${AFTER}" quick_check "")
[ "${q}" = ok ] || reasons+=("quick_check of the copy after the build opened it: ${q}")
COUNTS=""
for t in ${TABLES}; do
  from=$(value "${BEFORE}" count "${t}")
  to=$(value "${AFTER}" count "${t}")
  if [ "${from}" != "${to}" ]; then
    reasons+=("the row count of ${t} changed from ${from} to ${to}")
  fi
  COUNTS+="${t} ${to}"$'\n'
done
SCHEMA_BEFORE=$(awk '$1 == "schema" { print $2, $3 }' <<< "${BEFORE}")
SCHEMA_AFTER=$(awk '$1 == "schema" { print $2, $3 }' <<< "${AFTER}")
while read -r table from; do
  [ -n "${table}" ] || continue
  to=$(schema_version_of "${SCHEMA_AFTER}" "${table}")
  if [ "${to}" = none ]; then
    reasons+=("${table} is gone after the build opened the copy (it was at ${from})")
  elif [[ "${from}" =~ ^[0-9]+$ ]] && [[ "${to}" =~ ^[0-9]+$ ]] && [ "${to}" -lt "${from}" ]; then
    reasons+=("${table} went down from ${from} to ${to}")
  fi
done <<< "${SCHEMA_BEFORE}"
if [ "${#reasons[@]}" -gt 0 ]; then
  printf '%s\n' "${reasons[@]}" >&2
  paired_refuse "the build on the library's branch changed a copy of the live database: $(paired_join '; ' "$(printf '%s\n' "${reasons[@]}")"). The live database is unchanged; the log is ${LOG}"
fi

RAISED=$(schema_changes "${SCHEMA_BEFORE}" "${SCHEMA_AFTER}")
RESULT="A copy of the live database opened with this build: $(if [ -n "${RAISED}" ]; then echo "${RAISED}"; else echo "no schema version changed"; fi); quick_check ok; the row counts are unchanged ($(paired_join ', ' "${COUNTS}"))."
{ printf '%s\n' "${HEAD_SHA}"; jq -cn --arg raised "${RAISED}" --arg result "${RESULT}" '{raised: $raised, result: $result}'; } \
  > "${RECORD}" || paired_fail "could not write ${RECORD}"
paired_emit "${RESULT}" --arg paired_schema_raised "${RAISED}" --arg paired_db_result "${RESULT}"

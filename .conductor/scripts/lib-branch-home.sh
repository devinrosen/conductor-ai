#!/usr/bin/env bash
# lib-branch-home.sh — keep a branch build of conductor off the real database (#3469).
#
# Every `conductor` command opens the database, and opening applies pending
# migrations. A build from a branch that adds a migration therefore migrates
# whatever database it opens, and once the real ~/.conductor/conductor.db is on
# the newer schema every installed binary (MCP server, TUI, web, the `conductor`
# that running workflows' script steps call) refuses to open it.
#
# The database holds several schemas, each with its own version: conductor's
# (_conductor_meta) and one per runkon store (runkon_queue_schema_versions,
# runkon_pool_schema_versions). Opening migrates all of them, so a branch that only
# moves to a runkon with a newer schema does the same damage, and all are compared
# (#4110).
#
# Pipeline scripts that run the branch build source this file:
#
#   throwaway_home            — prints a new empty temp dir; branch_home_setup
#                               copies the real home into it. Static `workflow
#                               validate` needs no isolation (read-only, #3470).
#   branch_home_setup         — for checks that need the real data (dry-run smokes,
#                               screenshots of real runs). Compares every schema
#                               version the branch's build supports with the real
#                               database's and sets BRANCH_HOME_MODE:
#                                 real    — all equal (or no real database); the
#                                           real home is left as it is.
#                                 copy    — the build would raise one (a schema the
#                                           database lacks counts): the database is copied
#                                           (VACUUM INTO) with config.toml into a temp
#                                           home, and CONDUCTOR_HOME points at it
#                                           (CONDUCTOR_DB_PATH unset). Run IDs exist
#                                           only in the copy.
#                                 behind  — a schema in the real database is newer
#                                           than the branch's, even if another is older;
#                                           the branch build would refuse to open it.
#                                 unknown — a version couldn't be read, or the copy
#                                           failed. Don't run the branch build.
#                               BRANCH_HOME_NOTE says what was decided, in one line.
#                               Returns 0 for real and copy, 1 otherwise.
#   branch_home_cleanup       — removes the copy (call it from an EXIT trap).
#   real_schema_versions      — prints every schema version in the real database, one
#                               "<table> <version>" line each, "none" when there is no
#                               database; when one can't be read, prints why and
#                               returns 1. Read-only. It finds the runkon tables by
#                               name (runkon_*_schema_versions), so it needs no build.
#   schema_changes A B        — names each schema whose version differs between two
#                               real_schema_versions readings, with both versions.
#   real_schema_version       — prints the real database's conductor schema_version, "none"
#                               when there is no database; when it can't be read,
#                               prints why (sqlite3's first error line) and
#                               returns 1. Read-only.
#   db_copy_out_of_wal DB     — switches a copy of a database to journal_mode DELETE, so
#                               that `sqlite3 -readonly` can open it without -wal and -shm
#                               files (macOS's can't). Refuses a missing file and the real
#                               database by any path to it (-ef). On failure prints why
#                               (sqlite3's first line) and returns 1; prints nothing on success.
#
# The real database is $CONDUCTOR_DB_PATH when set and non-empty, else
# ${CONDUCTOR_HOME:-$HOME/.conductor}/conductor.db, as conductor itself resolves it.
# The build's versions come from the build, `conductor pipeline schema-versions`, which
# opens no database: runkon's are constants in a dependency, which a script can't read
# from the checkout. The conductor asked is the one the caller runs: $SMOKE_CONDUCTOR when
# set, else VC_CONDUCTOR (lib-verify-config.sh) when set, else `cargo run`. One without the
# command (older) gives `unknown`, never "not ahead". A checkout without
# conductor-base/src/db_base/migrations.rs (0.52.2 on), conductor-core/src/db_base/migrations.rs
# or conductor-core/src/db/migrations.rs (older) isn't conductor and can't migrate anything, so it
# counts as not ahead and no conductor is run.

# Results for the scripts that source this file.
# shellcheck disable=SC2034
BRANCH_HOME_MODE=""
# shellcheck disable=SC2034
BRANCH_HOME_NOTE=""
BRANCH_HOME_DIR=""

real_db_path() {
  if [ -n "${CONDUCTOR_DB_PATH:-}" ]; then
    printf '%s' "${CONDUCTOR_DB_PATH}"
  else
    printf '%s' "${CONDUCTOR_HOME:-${HOME}/.conductor}/conductor.db"
  fi
}

db_copy_out_of_wal() {
  local out
  if [ ! -f "$1" ]; then echo "no database at $1"; return 1; fi
  if [ "$1" -ef "$(real_db_path)" ]; then echo "refusing to change the real conductor database ($1); only a copy is taken out of WAL mode"; return 1; fi
  out=$(sqlite3 "$1" 'PRAGMA journal_mode = DELETE' 2>&1 < /dev/null)
  [ "${out}" = delete ] || { printf '%s\n' "${out:-sqlite3 gave no answer}" | head -n 1; return 1; }
}

# real_schema_version — read-only; "none" when the database doesn't exist. On
# failure it prints the reason instead of a version.
real_schema_version() {
  local db v
  db=$(real_db_path)
  if [ ! -e "${db}" ]; then
    echo none
    return 0
  fi
  if ! command -v sqlite3 > /dev/null 2>&1; then
    echo "sqlite3 is not installed"
    return 1
  fi
  if ! v=$(sqlite3 -readonly "${db}" "SELECT value FROM _conductor_meta WHERE key = 'schema_version'" 2>&1); then
    printf '%s\n' "${v}" | head -n 1
    return 1
  fi
  case "${v}" in
    '' | *[!0-9]*)
      echo "no numeric schema_version in _conductor_meta (got '${v}')"
      return 1
      ;;
  esac
  echo "${v}"
}

# real_schema_versions — read-only; "none" when the database doesn't exist. An empty
# version table prints no line, like a missing one. On failure it prints only the reason.
real_schema_versions() {
  local db v out tables t
  v=$(real_schema_version) || { echo "${v}"; return 1; }
  if [ "${v}" = none ]; then
    echo none
    return 0
  fi
  out="_conductor_meta ${v}"
  db=$(real_db_path)
  tables=$(sqlite3 -readonly "${db}" "SELECT name FROM sqlite_master WHERE type = 'table' AND name GLOB 'runkon_*_schema_versions' ORDER BY name" 2>&1) \
    || { printf '%s\n' "${tables}" | head -n 1; return 1; }
  while IFS= read -r t; do
    [ -n "${t}" ] || continue
    if ! v=$(sqlite3 -readonly "${db}" "SELECT MAX(version) FROM \"${t}\"" 2>&1 < /dev/null); then
      printf '%s: %s\n' "${t}" "$(printf '%s\n' "${v}" | head -n 1)"
      return 1
    fi
    case "${v}" in
      '') continue ;;
      *[!0-9]*)
        echo "no numeric version in ${t} (got '${v}')"
        return 1
        ;;
    esac
    out="${out}
${t} ${v}"
  done <<< "${tables}"
  printf '%s\n' "${out}"
}

# schema_version_of VERSIONS TABLE — TABLE's version in a real_schema_versions reading,
# "none" when it has no line there.
schema_version_of() {
  printf '%s\n' "$1" | awk -v t="$2" 'NF == 2 && $1 == t { v = $2 } END { print (v == "" ? "none" : v) }'
}

# schema_changes BEFORE AFTER — "runkon-queue schema 7 to 8, ..." for two
# real_schema_versions readings; a table that appeared reads "none to N".
schema_changes() {
  local t name from to out=""
  while IFS= read -r t; do
    [ -n "${t}" ] || continue
    from=$(schema_version_of "$1" "${t}")
    to=$(schema_version_of "$2" "${t}")
    [ "${from}" != "${to}" ] || continue
    if [ "${t}" = _conductor_meta ]; then
      name=conductor
    else
      name=$(printf '%s' "${t%_schema_versions}" | tr '_' '-')
    fi
    out="${out:+${out}, }${name} schema ${from} to ${to}"
  done < <(printf '%s\n%s\n' "$1" "$2" | awk 'NF == 2 && !seen[$1]++ { print $1 }')
  printf '%s' "${out}"
}

# branch_schema_versions — the schema versions this checkout's build supports, as
# `conductor pipeline schema-versions` prints them ("<name>\t<table>\t<version>" lines);
# "none" when the checkout isn't conductor. On failure it prints the reason and returns 1.
branch_schema_versions() {
  local cmd errf out rc err
  if [ ! -f conductor-base/src/db_base/migrations.rs ] && [ ! -f conductor-core/src/db_base/migrations.rs ] \
    && [ ! -f conductor-core/src/db/migrations.rs ]; then
    echo none
    return 0
  fi
  if [ -n "${SMOKE_CONDUCTOR:-}" ]; then
    # Word-split, as smoke-workflows.sh runs it.
    read -ra cmd <<< "${SMOKE_CONDUCTOR}"
  elif [ -n "${VC_CONDUCTOR[*]:-}" ]; then
    cmd=("${VC_CONDUCTOR[@]}")
  else
    cmd=(cargo run -q --bin conductor --)
  fi
  if ! errf=$(mktemp "${TMPDIR:-/tmp}/schema-versions.XXXXXX"); then
    echo "mktemp failed"
    return 1
  fi
  out=$("${cmd[@]}" pipeline schema-versions 2> "${errf}" < /dev/null)
  rc=$?
  # The error line when there is one: cargo may print warnings first.
  err=$(grep -m 1 -i '^error' "${errf}" || sed '/^[[:space:]]*$/d' "${errf}" | head -n 1)
  rm -f "${errf}"
  if [ "${rc}" -ne 0 ]; then
    echo "\`${cmd[*]} pipeline schema-versions\` exited ${rc}: ${err:-no error output}"
    return 1
  fi
  if ! printf '%s\n' "${out}" | awk -F '\t' '
      NF != 3 || $1 == "" || $2 == "" || $3 !~ /^[0-9]+$/ { bad = 1 }
      $1 == "conductor" { own = 1 }
      END { exit (bad || !own) }'; then
    echo "\`${cmd[*]} pipeline schema-versions\` printed no readable list of versions: $(printf '%s\n' "${out}" | head -n 1)"
    return 1
  fi
  printf '%s\n' "${out}"
}

throwaway_home() {
  mktemp -d "${TMPDIR:-/tmp}/conductor-home.XXXXXX"
}

# shellcheck disable=SC2034  # BRANCH_HOME_MODE/NOTE are read by the caller
branch_home_setup() {
  local real branch db err name table want have newer="" older=""
  BRANCH_HOME_DIR=""
  if ! real=$(real_schema_versions); then
    BRANCH_HOME_MODE=unknown
    BRANCH_HOME_NOTE="could not read the schema versions of the conductor database at $(real_db_path) (${real}); not running this branch's build against it"
    return 1
  fi
  if [ "${real}" = none ]; then
    BRANCH_HOME_MODE=real
    BRANCH_HOME_NOTE="no conductor database at $(real_db_path) yet"
    return 0
  fi
  if ! branch=$(branch_schema_versions); then
    BRANCH_HOME_MODE=unknown
    BRANCH_HOME_NOTE="could not read the schema versions this branch's build supports (${branch}); not running it against the real database"
    return 1
  fi
  if [ "${branch}" = none ]; then
    BRANCH_HOME_MODE=real
    BRANCH_HOME_NOTE="real conductor database (this checkout isn't conductor, so it has no migrations)"
    return 0
  fi
  # A runkon table the build doesn't list is left out: the build neither migrates nor
  # refuses it.
  while IFS='	' read -r name table want; do
    have=$(schema_version_of "${real}" "${table}")
    if [ "${have}" = none ] || [ "${have}" -lt "${want}" ]; then
      older="${older:+${older}, }${name} schema ${have} to ${want}"
    elif [ "${have}" -gt "${want}" ]; then
      newer="${newer:+${newer}, }${name} schema ${have}, the branch has schema ${want}"
    fi
  done <<< "${branch}"
  # Newer wins over older: the build refuses to open the database, a copy of it too.
  if [ -n "${newer}" ]; then
    BRANCH_HOME_MODE=behind
    BRANCH_HOME_NOTE="the conductor database is newer than this branch (${newer}), so this branch's build can't open it; merge the base branch"
    return 1
  fi
  if [ -z "${older}" ]; then
    BRANCH_HOME_MODE=real
    BRANCH_HOME_NOTE="real conductor database (every schema version equals this branch's)"
    return 0
  fi
  db=$(real_db_path)
  BRANCH_HOME_DIR=$(throwaway_home) || {
    BRANCH_HOME_MODE=unknown
    BRANCH_HOME_NOTE="could not create a temp dir for a copy of the conductor database"
    return 1
  }
  # A plain connection: VACUUM INTO reads the source and writes only the new file
  # (under -readonly sqlite3 can't create the output).
  if ! err=$(sqlite3 "${db}" "VACUUM INTO '${BRANCH_HOME_DIR}/conductor.db'" 2>&1 > /dev/null); then
    branch_home_cleanup
    BRANCH_HOME_MODE=unknown
    BRANCH_HOME_NOTE="could not copy the conductor database at ${db} ($(printf '%s\n' "${err}" | head -n 1)); not running this branch's build against it (${older})"
    return 1
  fi
  local cfg
  cfg="${CONDUCTOR_HOME:-${HOME}/.conductor}/config.toml"
  if [ -f "${cfg}" ] && ! err=$(cp "${cfg}" "${BRANCH_HOME_DIR}/config.toml" 2>&1); then
    branch_home_cleanup
    BRANCH_HOME_MODE=unknown
    BRANCH_HOME_NOTE="could not copy ${cfg} next to the database copy (${err}); not running this branch's build"
    return 1
  fi
  export CONDUCTOR_HOME="${BRANCH_HOME_DIR}"
  unset CONDUCTOR_DB_PATH
  BRANCH_HOME_MODE=copy
  BRANCH_HOME_NOTE="a copy of the conductor database: this branch migrates it (${older}), so the run IDs exist only in the copy, which was deleted"
  return 0
}

branch_home_cleanup() {
  if [ -n "${BRANCH_HOME_DIR}" ]; then
    rm -rf "${BRANCH_HOME_DIR}"
    BRANCH_HOME_DIR=""
  fi
}

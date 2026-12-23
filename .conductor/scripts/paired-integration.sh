#!/usr/bin/env bash
# paired-integration.sh — `paired-release`'s integration step (#4288): builds and tests the host's
# release branch against the commit the library is about to release, and posts the result on that
# commit as the status `conductor/paired-integration`, which the library's own release requires.
#
# 1. The library's commit is the head of its release/<LIBRARY_VERSION>, or the one before it when
#    the head is the version commit `release: <LIBRARY_VERSION>`.
# 2. In a temporary detached worktree of origin/release/<HOST_VERSION> with its own target
#    directory, `cargo update -p <library>-flow --precise <commit>` moves the lock there, and every
#    <library>-* package taken from git must then name that commit.
# 3. The conductor database is copied (paired_db_snapshot, read-only on the real one) with
#    config.toml into a scratch home. Everything below except the workspace tests runs with
#    CONDUCTOR_HOME there and CONDUCTOR_DB_PATH unset. The tests run with both unset, so each test
#    process makes its own temporary home, as in CI. Either way the build never opens the real
#    database. In the copy, the run's worktree row points at the temporary worktree, so the smokes
#    find a registered worktree, and unfinished runs are marked cancelled, so nothing takes them for
#    its own.
# 4. The checks: build, clippy, the workspace tests, the migration of the copy (it opens, has the
#    build's schema versions and passes integrity_check) and the release smokes
#    (release-test-smokes.sh). A failed build ends the list; otherwise all of them run, so that the
#    count of failures is right.
# 5. The status is posted, success or failure. A dry run prints it instead.
# 6. On a failure it looks for the library commit that brought it, then stops the run with the
#    failures and the two ways on: revert the commit in the library and move its issue, or add a
#    host ticket.
#
# Finding the commit: the range is the release branch's first-parent commits after the newest one
# with a successful status, or after the merge base with the default branch when there is none. At
# most 10 are tested, newest first, and only what failed is rerun; a lock that can't move there and
# a failed build count as failures. The answer is the oldest commit that fails right after one that
# passes. The last passing commit is read before this run's failure is posted.
#
# The full log is paired-integration.log in the worktree's git directory. Not in the pipeline base.
#
# Env: LIBRARY, LIBRARY_VERSION, LIBRARY_REPO (owner/name), LIBRARY_PATH (its checkout),
#      HOST_VERSION, WORKFLOW_RUN_ID, WORKTREE_ID, REPO_ID, REPO_NAME, DRY_RUN and
#      CONDUCTOR_DRY_RUN (paired_dry_run), PAIRED_BUILD_GB (default 12: the free space a build
#      needs beside two copies of the database).
# Emits: paired_library_sha, the commit tested.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

STATUS_CONTEXT="conductor/paired-integration"
MAX_COMMITS=10

LIBRARY=$(paired_clean LIBRARY)
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
LIBRARY_REPO=$(paired_clean LIBRARY_REPO)
LIBRARY_PATH=$(paired_clean LIBRARY_PATH)
HOST_VERSION=$(paired_clean HOST_VERSION)
WORKFLOW_RUN_ID=$(paired_clean WORKFLOW_RUN_ID)
WORKTREE_ID=$(paired_clean WORKTREE_ID)
REPO_ID=$(paired_clean REPO_ID)
REPO_NAME=$(paired_clean REPO_NAME)
BUILD_GB=$(paired_clean PAIRED_BUILD_GB)
[[ "${BUILD_GB}" =~ ^[0-9]+$ ]] || BUILD_GB=12
for v in LIBRARY LIBRARY_VERSION LIBRARY_REPO LIBRARY_PATH HOST_VERSION; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-check exports it"
done
command -v sqlite3 >/dev/null 2>&1 || paired_fail "sqlite3 is not installed"

ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
ROOT=$(cd "${ROOT}" && pwd -P)
cd "${ROOT}" || exit 1
LOG="$(git rev-parse --absolute-git-dir)/paired-integration.log"
: > "${LOG}" || paired_fail "could not write ${LOG}"

# ---------------------------------------------------------------- the two branches
HOST_REF="origin/release/${HOST_VERSION}"
LIB_REF="origin/release/${LIBRARY_VERSION}"
LIB_DEFAULT=$(paired_default_branch "${LIBRARY_PATH}")
git fetch --quiet origin "release/${HOST_VERSION}" 2>>"${LOG}" \
  || paired_fail "could not fetch release/${HOST_VERSION} from origin: $(tail -n 2 "${LOG}")"
git -C "${LIBRARY_PATH}" fetch --quiet origin "release/${LIBRARY_VERSION}" "${LIB_DEFAULT}" 2>>"${LOG}" \
  || paired_fail "could not fetch release/${LIBRARY_VERSION} and ${LIB_DEFAULT} of ${LIBRARY} in ${LIBRARY_PATH}: $(tail -n 2 "${LOG}")"
SHA=$(paired_released_sha "${LIBRARY_PATH}" "${LIB_REF}" "${LIBRARY_VERSION}") \
  || paired_fail "could not find the commit ${LIBRARY} ${LIBRARY_VERSION} releases on ${LIB_REF}"

ROOT_MANIFEST=$(git show "${HOST_REF}:Cargo.toml" 2>/dev/null) || paired_fail "no Cargo.toml on ${HOST_REF}"
if ! awk -v lib="${LIBRARY}-flow" -v branch="branch = \"release/${LIBRARY_VERSION}\"" '
       /^[ \t]*\[/ { in_patch = ($0 ~ /^[ \t]*\[patch\.crates-io\]/); next }
       in_patch && $1 == lib && index($0, branch) { found = 1 }
       END { exit !found }' <<< "${ROOT_MANIFEST}"; then
  paired_refuse "release/${HOST_VERSION} doesn't build on ${LIBRARY}'s release/${LIBRARY_VERSION}: its Cargo.toml has no [patch.crates-io] entry for ${LIBRARY}-flow on that branch (docs/development.md, \"Building on an unreleased runkon\")"
fi

# ---------------------------------------------------------------- the scratch directory
REAL_DB=$(real_db_path)
[ -f "${REAL_DB}" ] || paired_fail "no conductor database at ${REAL_DB} to copy"
REAL_CONFIG="${CONDUCTOR_HOME:-${HOME}/.conductor}/config.toml"
SCRATCH=$(mktemp -d "${TMPDIR:-/tmp}/paired-integration.XXXXXX") || paired_fail "mktemp failed"
SCRATCH=$(cd "${SCRATCH}" && pwd -P)
HOST_WT="${SCRATCH}/host"
HOME_COPY="${SCRATCH}/home"
TARGET="${SCRATCH}/target"
cleanup() {
  cd / || true
  git -C "${ROOT}" worktree remove --force "${HOST_WT}" >/dev/null 2>&1
  rm -rf "${SCRATCH}"
  git -C "${ROOT}" worktree prune >/dev/null 2>&1
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

DB_KB=$(( $(wc -c < "${REAL_DB}") / 1024 ))
NEED_KB=$((DB_KB * 2 + BUILD_GB * 1024 * 1024))
FREE_KB=$(df -Pk "${SCRATCH}" | awk 'NR == 2 { print $4 }')
if [[ "${FREE_KB}" =~ ^[0-9]+$ ]] && [ "${FREE_KB}" -lt "${NEED_KB}" ]; then
  paired_refuse "not enough free disk space for a full build and two copies of the database: $((FREE_KB / 1048576)) GB free at ${SCRATCH%/*}, about $((NEED_KB / 1048576)) GB needed; free some (old target directories) and resume"
fi

git worktree add --quiet --detach "${HOST_WT}" "${HOST_REF}" >>"${LOG}" 2>&1 \
  || paired_fail "could not make a temporary worktree of ${HOST_REF}: $(tail -n 2 "${LOG}")"
HOST_SHA=$(git -C "${HOST_WT}" rev-parse HEAD)

# pristine.db is the copy as taken; no build opens it. Each migration starts from it, because one
# library commit's build can't open a database a newer one has migrated.
PRISTINE="${SCRATCH}/pristine.db"
mkdir -p "${HOME_COPY}"
paired_db_snapshot "${REAL_DB}" "${PRISTINE}" 2>>"${LOG}" \
  || paired_fail "could not copy the conductor database at ${REAL_DB}: $(tail -n 2 "${LOG}")"
if [ -f "${REAL_CONFIG}" ]; then
  cp "${REAL_CONFIG}" "${HOME_COPY}/config.toml" || paired_fail "could not copy ${REAL_CONFIG}"
fi
sql_quote() { sed "s/'/''/g" <<< "$1"; }
if [[ "${WORKTREE_ID}" =~ ^[0-9A-HJKMNP-TV-Z]{26}$ ]]; then
  WHERE="id = '${WORKTREE_ID}'"
else
  WHERE="path = '$(sql_quote "${ROOT}")'"
fi
sqlite3 "${PRISTINE}" >>"${LOG}" 2>&1 <<SQL || paired_fail "could not prepare the database copy: $(tail -n 2 "${LOG}")"
.bail on
UPDATE worktrees SET path = '$(sql_quote "${HOST_WT}")' WHERE ${WHERE};
UPDATE workflow_runs SET status = 'cancelled'
  WHERE status IN ('pending', 'running', 'waiting', 'needs_resume', 'cancelling');
SQL

reset_home() {
  rm -f "${HOME_COPY}/conductor.db" "${HOME_COPY}/conductor.db-wal" "${HOME_COPY}/conductor.db-shm"
  # A clone (APFS) takes no space and no time.
  cp -c "${PRISTINE}" "${HOME_COPY}/conductor.db" 2>/dev/null || cp "${PRISTINE}" "${HOME_COPY}/conductor.db"
}
reset_home || paired_fail "could not copy the database into the scratch home"

# in_host COMMAND… — run in the temporary worktree with the scratch home. Nothing that runs the
# integration build may be started any other way. The workspace tests start through it too, but drop
# its CONDUCTOR_HOME (check_tests).
BIN="${TARGET}/debug/conductor"
in_host() {
  ( cd "${HOST_WT}" && env -u CONDUCTOR_DB_PATH -u DRY_RUN -u CONDUCTOR_DRY_RUN \
      -u CONDUCTOR_PIPELINE_REPO -u CONDUCTOR_PIPELINE_BASE -u TICKET_ID \
      CONDUCTOR_HOME="${HOME_COPY}" CARGO_TARGET_DIR="${TARGET}" CARGO_TERM_COLOR=never "$@" ) < /dev/null
}

# ---------------------------------------------------------------- the lock
# git_packages — "name<TAB>commit" of each library package the lock takes from git.
git_packages() {
  paired_lock_packages "${HOST_WT}/Cargo.lock" \
    | awk -F '\t' -v p="${LIBRARY}-" 'index($1, p) == 1 && $3 ~ /^git\+/ { c = $3; sub(/^.*#/, "", c); print $1 "\t" c }'
}

# move_lock SHA — the host's lock at that library commit. On a failure, LOCK_ERROR says why.
LOCK_ERROR=""
move_lock() {
  local out others name
  LOCK_ERROR=""
  git -C "${HOST_WT}" checkout --quiet -- . 2>>"${LOG}"
  echo "== lock at ${LIBRARY} $1" >> "${LOG}"
  if ! out=$(in_host cargo update -p "${LIBRARY}-flow" --precise "$1" 2>&1); then
    printf '%s\n' "${out}" >> "${LOG}"
    LOCK_ERROR="cargo update -p ${LIBRARY}-flow --precise ${1:0:12} failed: $(grep -m 1 '^error' <<< "${out}" || tail -n 1 <<< "${out}")"
    return 1
  fi
  printf '%s\n' "${out}" >> "${LOG}"
  # cargo moves the packages of one git source together; move any it left behind.
  while IFS= read -r name; do
    [ -n "${name}" ] || continue
    in_host cargo update -p "${name}" --precise "$1" >> "${LOG}" 2>&1
  done <<< "$(git_packages | awk -F '\t' -v s="$1" '$2 != s { print $1 }')"
  if [ -z "$(git_packages)" ]; then
    LOCK_ERROR="Cargo.lock takes no ${LIBRARY}-* package from git"
    return 1
  fi
  others=$(git_packages | awk -F '\t' -v s="$1" '$2 != s { print $1 " at " substr($2, 1, 12) }')
  if [ -n "${others}" ]; then
    LOCK_ERROR="Cargo.lock has $(paired_join ', ' "${others}"), not ${1:0:12}"
    return 1
  fi
}

# ---------------------------------------------------------------- the checks
# Each check appends what failed to FAILURES, one line per failure; a failing test's line is its
# name as the runner prints it.
FAILURES=""
OUT="${SCRATCH}/check.out"
USE_NEXTEST=""
if cargo nextest --version >/dev/null 2>&1; then USE_NEXTEST=1; fi

add_failure() { FAILURES="${FAILURES}$(paired_flat "$1")"$'\n'; }

run_logged() { # LABEL COMMAND…
  local label="$1" rc=0
  shift
  echo "== ${label}: $*" >> "${LOG}"
  echo "paired-integration: ${label}" >&2
  in_host "$@" > "${OUT}" 2>&1 || rc=$?
  cat "${OUT}" >> "${LOG}"
  return "${rc}"
}

first_error() { grep -m 1 -E '^error' "${OUT}" || sed '/^[[:space:]]*$/d' "${OUT}" | tail -n 1; }

check_build() {
  run_logged build cargo build --workspace && return 0
  add_failure "build: $(first_error)"
  return 1
}

check_clippy() {
  run_logged clippy cargo clippy --workspace --all-targets -- -D warnings && return 0
  add_failure "clippy: $(first_error)"
  return 1
}

# check_tests [NAMES] — the whole workspace, or only the tests in NAMES (lines as
# paired_failed_tests printed them).
check_tests() {
  local rc=0 name names="${1:-}" failed expr=""
  local -a exact=()
  # Each test process then makes its own temporary home, as in CI. With a shared one, tests that run
  # at the same time see each other's files (#4315).
  local -a own_home=(env -u CONDUCTOR_HOME -u CONDUCTOR_DB_PATH)
  if [ -n "${names}" ]; then
    while IFS= read -r name; do
      [ -n "${name}" ] || continue
      # nextest's line is "<binary id> <test>"; the test's own name has no space.
      expr="${expr:+${expr} | }test(=${name##* })"
      exact+=("${name}")
    done <<< "${names}"
  fi
  if [ -n "${USE_NEXTEST}" ] && [ -n "${names}" ]; then
    run_logged "tests that failed" "${own_home[@]}" cargo nextest run --workspace --no-fail-fast --no-tests=pass -E "${expr}" || rc=$?
  elif [ -n "${USE_NEXTEST}" ]; then
    run_logged tests "${own_home[@]}" cargo nextest run --workspace --no-fail-fast || rc=$?
  elif [ -n "${names}" ]; then
    run_logged "tests that failed" "${own_home[@]}" cargo test --workspace --no-fail-fast -- --exact "${exact[@]}" || rc=$?
  else
    run_logged tests "${own_home[@]}" cargo test --workspace --no-fail-fast || rc=$?
  fi
  [ "${rc}" -ne 0 ] || return 0
  failed=$(paired_failed_tests "${OUT}")
  if [ -n "${failed}" ]; then
    FAILURES="${FAILURES}${failed}"$'\n'
  else
    add_failure "tests: $(first_error)"
  fi
  return 1
}

check_migration() {
  local want have name table v got
  reset_home || { add_failure "migration: could not copy the database"; return 1; }
  if ! run_logged migration "${BIN}" repo list; then
    add_failure "migration: the build can't open a copy of the database: $(first_error)"
    return 1
  fi
  # Out of WAL mode: `sqlite3 -readonly`, here and in the smokes, can't open a WAL database that
  # no process holds open.
  sqlite3 "${HOME_COPY}/conductor.db" 'PRAGMA journal_mode = DELETE' >> "${LOG}" 2>&1 < /dev/null
  if ! run_logged "schema versions" "${BIN}" pipeline schema-versions; then
    add_failure "migration: the build's schema versions can't be read: $(first_error)"
    return 1
  fi
  want=$(cat "${OUT}")
  have=$(unset CONDUCTOR_DB_PATH; CONDUCTOR_HOME="${HOME_COPY}" real_schema_versions) || {
    add_failure "migration: the migrated copy's schema versions can't be read: ${have}"
    return 1
  }
  while IFS=$'\t' read -r name table v; do
    [ -n "${table}" ] || continue
    got=$(schema_version_of "${have}" "${table}")
    if [ "${got}" != "${v}" ]; then
      add_failure "migration: ${name} is at schema ${got} after the migration, the build has ${v}"
      return 1
    fi
  done <<< "${want}"
  got=$(sqlite3 "${HOME_COPY}/conductor.db" 'PRAGMA integrity_check' 2>&1 < /dev/null | head -n 1)
  if [ "${got}" != ok ]; then
    add_failure "migration: integrity_check of the migrated copy: ${got}"
    return 1
  fi
}

# The smokes come from the branch under test. VERIFY_CONFIG_CONDUCTOR is the build too: the
# installed conductor may be older than the migrated copy.
SMOKES_NOTE=""
check_smokes() {
  if ! run_logged smokes env SMOKE_CONDUCTOR="${BIN}" VERIFY_CONFIG_CONDUCTOR="${BIN}" \
         REPO_ID="${REPO_ID}" REPO_NAME="${REPO_NAME}" bash .conductor/scripts/release-test-smokes.sh; then
    add_failure "smokes: $(sed '/^[[:space:]]*$/d' "${OUT}" | tail -n 1)"
    return 1
  fi
  # A smoke the branch home refused to run is reported as a skip, not a failure.
  if grep -q '(not run: ' "${OUT}"; then
    add_failure "smokes: $(grep -m 1 '(not run: ' "${OUT}")"
    return 1
  fi
  SMOKES_NOTE=$(awk '/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }' "${OUT}" \
    | jq -r '.context // ""' 2>/dev/null)
}

# ---------------------------------------------------------------- the run at the released commit
FAILED_CHECKS=""
TESTS_PASSED=0
if ! move_lock "${SHA}"; then
  paired_fail "could not move the host's lock to ${LIBRARY} ${SHA:0:12}: ${LOCK_ERROR}"
fi
if ! check_build; then
  FAILED_CHECKS="build"
else
  check_clippy || FAILED_CHECKS="${FAILED_CHECKS} clippy"
  if check_tests; then
    TESTS_PASSED=$( { grep -oE '^test result: ok\. [0-9]+ passed' "${OUT}" | awk '{ print $4 }'
                      grep -oE 'tests? run: [0-9]+ passed' "${OUT}" | awk '{ print $3 }'; } \
                    | awk '{ n += $1 } END { print n + 0 }')
  else
    FAILED_CHECKS="${FAILED_CHECKS} tests"
  fi
  if check_migration; then
    check_smokes || FAILED_CHECKS="${FAILED_CHECKS} smokes"
  else
    # The smokes need the migrated copy.
    FAILED_CHECKS="${FAILED_CHECKS} migration"
  fi
fi
HEAD_FAILURES="${FAILURES}"

# post_status STATE DESCRIPTION — or, in a dry run, say what it would post.
STATUS_NOTE=""
post_status() {
  if paired_dry_run; then
    STATUS_NOTE="[dry run] would post ${STATUS_CONTEXT}=$1 on ${LIBRARY_REPO} ${SHA}: $2"
    echo "${STATUS_NOTE}" >&2
    return 0
  fi
  local err
  if ! err=$(gh_retry gh api -X POST "repos/${LIBRARY_REPO}/statuses/${SHA}" -f "state=$1" \
               -f "context=${STATUS_CONTEXT}" -f "description=$2" 2>&1 >/dev/null); then
    STATUS_NOTE="could not post ${STATUS_CONTEXT}=$1 on ${LIBRARY_REPO} ${SHA:0:12}: $(tail -n 1 <<< "${err}")"
    return 1
  fi
  STATUS_NOTE="Posted ${STATUS_CONTEXT}=$1 on ${LIBRARY_REPO} ${SHA:0:12}: $2"
}

RUN_LABEL="${WORKFLOW_RUN_ID:-unknown}"
if [ -z "${FAILED_CHECKS}" ]; then
  post_status success "build, clippy, ${TESTS_PASSED} tests, migration and smokes passed (run ${RUN_LABEL})" \
    || paired_fail "${STATUS_NOTE}"
  paired_emit "release/${HOST_VERSION} (${HOST_SHA:0:12}) passed with ${LIBRARY} ${LIBRARY_VERSION} at ${SHA:0:12}: build, clippy, ${TESTS_PASSED} workspace tests and the migration of a copy of the database. ${SMOKES_NOTE} ${STATUS_NOTE}" \
    --arg paired_library_sha "${SHA}"
  exit 0
fi

# ---------------------------------------------------------------- the failure
COUNT=$(awk 'NF { n++ } END { print n + 0 }' <<< "${HEAD_FAILURES}")
FIRST=$(awk 'NF { print; exit }' <<< "${HEAD_FAILURES}")

# The commits to look at, newest first, up to and without the last one that passed. Read before the
# failure is posted: a head that passed earlier would otherwise show only the failure.
MERGE_BASE=$(git -C "${LIBRARY_PATH}" merge-base "origin/${LIB_DEFAULT}" "${SHA}" 2>/dev/null) || {
  MERGE_BASE=""
  echo "Warning: no merge base of ${LIBRARY} ${SHA:0:12} with origin/${LIB_DEFAULT}; looking at the whole first-parent history." >&2
}
COMMITS=$(git -C "${LIBRARY_PATH}" rev-list --first-parent "${SHA}" ${MERGE_BASE:+"^${MERGE_BASE}"} 2>>"${LOG}") \
  || paired_fail "could not list the ${LIBRARY} commits before ${SHA:0:12}: $(tail -n 2 "${LOG}")"
RANGE=()
BASE_NOTE="the merge base with ${LIB_DEFAULT}"
i=0
while IFS= read -r c; do
  [ -n "${c}" ] || continue
  # One more than is tested, to know whether the range ends there.
  if [ "${i}" -le "${MAX_COMMITS}" ]; then
    if st=$(gh_retry gh api "repos/${LIBRARY_REPO}/commits/${c}/statuses?per_page=100" 2>>"${LOG}" < /dev/null); then
      if jq -e --arg c "${STATUS_CONTEXT}" 'any(.[]; .context == $c and .state == "success")' >/dev/null 2>&1 <<< "${st}"; then
        BASE_NOTE="${c:0:12}, the last commit with a successful ${STATUS_CONTEXT}"
        break
      fi
    else
      echo "Warning: could not read the statuses on ${LIBRARY} ${c:0:12}; taking it as not validated." >&2
    fi
  fi
  RANGE+=("${c}")
  i=$((i + 1))
done <<< "${COMMITS}"

POSTED=1
post_status failure "$(paired_status_text "${COUNT}" "${FIRST}" "${RUN_LABEL}")" || POSTED=""
echo "${STATUS_NOTE}" >&2
{ echo "== failures with ${LIBRARY} ${SHA}"; printf '%s' "${HEAD_FAILURES}"; } | tee -a "${LOG}" >&2

# passes_at SHA — rerun what failed with the library at SHA.
passes_at() {
  local ok=0 names
  FAILURES=""
  move_lock "$1" || return 1
  check_build || return 1
  case " ${FAILED_CHECKS} " in *" clippy "*) check_clippy || ok=1 ;; esac
  case " ${FAILED_CHECKS} " in
    *" tests "*)
      # No name could be read (a test that doesn't compile): run them all.
      names=$(grep -vE '^(build|clippy|tests|migration|smokes): ' <<< "${HEAD_FAILURES}")
      check_tests "${names}" || ok=1
      ;;
  esac
  case " ${FAILED_CHECKS} " in *" migration "*) check_migration || ok=1 ;; esac
  case " ${FAILED_CHECKS} " in
    *" smokes "*) { check_migration && check_smokes; } || ok=1 ;;
  esac
  return "${ok}"
}

describe() { git -C "${LIBRARY_PATH}" log -1 --format='%h %s' "$1"; }

CULPRIT=""
if [ "${#RANGE[@]}" -eq 0 ]; then
  FOUND="No ${LIBRARY} commit since ${BASE_NOTE}, so the cause is in the host: look at what changed on release/${HOST_VERSION}"
else
  RESULTS=()
  TESTED=0
  for c in "${RANGE[@]}"; do
    [ "${TESTED}" -lt "${MAX_COMMITS}" ] || break
    TESTED=$((TESTED + 1))
    if passes_at "${c}"; then RESULTS+=(pass); else RESULTS+=(fail); fi
    echo "paired-integration: ${RESULTS[$((TESTED - 1))]} with ${LIBRARY} $(describe "${c}")" >&2
    # The head passes now: nothing to look for.
    if [ "${TESTED}" -eq 1 ] && [ "${RESULTS[0]}" = pass ]; then break; fi
  done
  # Oldest to newest. The commit before the range counts as passing when all of it was tested.
  prev=unknown
  [ "${TESTED}" -lt "${#RANGE[@]}" ] || prev=pass
  i=$((TESTED - 1))
  while [ "${i}" -ge 0 ]; do
    if [ "${RESULTS[$i]}" = fail ] && [ "${prev}" = pass ]; then
      CULPRIT="${RANGE[$i]}"
      break
    fi
    prev="${RESULTS[$i]}"
    i=$((i - 1))
  done
  if [ "${RESULTS[0]}" = pass ]; then
    CULPRIT=""
    FOUND="What failed passed when it ran again at the same ${LIBRARY} commit, so it is flaky; fix the test or resume to run it again"
  elif [ -n "${CULPRIT}" ]; then
    FOUND="First failing ${LIBRARY} commit: $(describe "${CULPRIT}")"
  else
    FOUND="All ${TESTED} tested ${LIBRARY} commits fail, so the cause is older than $(describe "${RANGE[$((TESTED - 1))]}")"
  fi
fi
echo "${FOUND}" | tee -a "${LOG}" >&2

LIST=$(awk 'NF' <<< "${HEAD_FAILURES}" | head -n 10)
LIST=$(paired_join ', ' "${LIST}")
[ "${COUNT}" -le 10 ] || LIST="${LIST}, and $((COUNT - 10)) more"
WAYS=""
if [ "${#RANGE[@]}" -gt 0 ] && [ "${RESULTS[0]}" = fail ]; then
  WAYS=" Either revert the commit in ${LIBRARY} and move its issue to a later milestone, or add a ticket to milestone ${HOST_VERSION} that adapts the host; then run paired-release again."
fi
[ -n "${POSTED}" ] || WAYS="${WAYS} The status wasn't posted (${STATUS_NOTE})."
paired_refuse "release/${HOST_VERSION} fails with ${LIBRARY} ${LIBRARY_VERSION} at ${SHA:0:12}, ${COUNT} failing: ${LIST}. ${FOUND}.${WAYS} The full log is ${LOG}."

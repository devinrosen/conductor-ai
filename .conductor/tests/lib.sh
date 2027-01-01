#!/usr/bin/env bash
# lib.sh — helpers for the pipeline script tests. Source it from a test-*.sh.
# bash 3.2 compatible: no mapfile, no associative arrays, no ${var,,}.

: "${TESTS_DIR:=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
: "${REPO_ROOT:=$(cd "$TESTS_DIR/../.." && pwd)}"
: "${SCRIPTS:=$REPO_ROOT/.conductor/scripts}"

# Isolate git from the developer's config (signing, hooks, templates,
# init.defaultBranch), the same lesson as conductor_cmd() (#3235).
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com
# Git reaches only local folders (#4784): a fetch, push or clone over https, ssh or git@host: fails
# with `transport '…' not allowed` before any network call, so a test that ends up in the wrong
# folder can't reach GitHub. URLs that are only read (`git remote get-url`) still work.
export GIT_ALLOW_PROTOCOL=file

CASE_NAME=""
CASE_FAILED=0
FAILED_CASES=0
STDOUT=""
STDERR=""
EXIT=0

# TEST_TMP — this test file's own temp dir, made here in the main shell and removed by the
# EXIT trap. scratch_dir and every mktemp land inside it: TMPDIR points at it, so the scripts
# under test (and nested run.sh runs) write their temp files there too. Registering each
# scratch dir for cleanup didn't work, because callers run scratch_dir in a $(...) subshell
# and the registration was lost; a quarter of a million leftovers made the suite 6x slower and
# made bash's getcwd fallback, in a stub started from a deleted cwd, scan them all (#3687).
TEST_TMP=$(mktemp -d "${TMPDIR:-/tmp}/pipeline-test.XXXXXX") || { echo "FAIL  setup: mktemp failed" >&2; exit 1; }
export TEST_TMP TMPDIR="$TEST_TMP"

# The last command of an EXIT trap doesn't change the shell's exit status, so the file's
# exit code survives. cd / first so the shell never removes its own cwd, and make the tree
# writable in case a test dropped write permission on a dir.
_cleanup() {
  cd / || true
  chmod -R u+w "$TEST_TMP" 2>/dev/null
  rm -rf "$TEST_TMP"
}
# _CASE_SKIP=0 first: under --case a skipped case's DEBUG trap (below) would skip the cleanup.
trap '_CASE_SKIP=0; _cleanup' EXIT

# The test file's main shell. A die in a subshell sends it USR1 (#3702): bash runs this trap
# once its foreground subshell has ended, the EXIT trap above still cleans up, and the file
# exits 1. Subshells reset caught traps, so only the main shell handles it; a test file must
# not trap or ignore USR1 itself.
_LIB_MAIN_PID=$$
trap '_CASE_SKIP=0; exit 1' USR1

# CHECK_TEXT_CONDUCTOR — the command lib-check-text.sh runs before a script posts to GitHub
# (#4176). It defaults to a stub that allows every text, so the posting fixtures never run a real
# conductor (which would read the developer's database and ask gh) and a PATH `conductor` stub
# never sees the call. test-check-text.sh sets its own.
if [ -z "${CHECK_TEXT_CONDUCTOR:-}" ]; then
  printf '#!/bin/sh\nexit 0\n' > "$TEST_TMP/check-text-allow"
  chmod +x "$TEST_TMP/check-text-allow"
  export CHECK_TEXT_CONDUCTOR="$TEST_TMP/check-text-allow"
fi

# die MSG — print the FAIL line to stderr and exit the test file with a failure; used when the
# environment is broken. Called in a subshell, as in `x=$(scratch_dir)`, it stops the whole
# file, not only the subshell (#3702): it signals the main shell and TERMs every subshell
# between itself and the main shell, so no caller goes on with an empty value (an empty path
# makes `git -C "" …`, `cd ""` or `mkdir -p "/x"` act on the current directory; need_path, below,
# checks a path before the first command that uses it). It protects only a file that loaded lib.sh:
# a test file loads it with `source … || exit 1`, which run.sh enforces (#4784). The message goes to
# stderr so a `$(…)` never captures it as a value; run.sh reads stderr with stdout.
die() {
  echo "FAIL  ${CASE_NAME:-setup}: $*" >&2
  if [ "${BASH_SUBSHELL:-0}" -gt 0 ]; then _die_abort_main; fi
  exit 1
}

# _die_abort_main — from a subshell: USR1 the main shell, then TERM the subshells between this
# one and it. bash 3.2 has no BASHPID, so this subshell's PID is the parent of an exec'd sh,
# and the chain up to the main shell comes from ps. Every process on it shares $$, so all are
# forks of this test file's shell. When the walk doesn't reach the main shell (no ps, a PID
# gone), nothing is TERMed; the USR1 still stops the file once the outer subshells end.
_die_abort_main() {
  local self p chain="" n=0
  kill -USR1 "$_LIB_MAIN_PID" 2>/dev/null
  self=$(exec sh -c 'echo $PPID')
  p=$(ps -o ppid= -p "$self" 2>/dev/null | tr -d ' ')
  while [ -n "$p" ] && [ "$p" != "$_LIB_MAIN_PID" ] && [ "$p" -gt 1 ] 2>/dev/null && [ "$n" -lt 64 ]; do
    chain="$chain $p"
    p=$(ps -o ppid= -p "$p" 2>/dev/null | tr -d ' ')
    n=$((n + 1))
  done
  if [ "$p" = "$_LIB_MAIN_PID" ] && [ -n "$chain" ]; then
    # shellcheck disable=SC2086
    kill -TERM $chain 2>/dev/null
  fi
  return 0
}

# need_path VALUE WHAT — die unless VALUE is a folder that exists. Call it in a setup helper on each
# repo or folder path it makes, before the first git, cd or mkdir that uses it: `cd ""` succeeds
# and stays put, and `git -C ""` works on the current folder (#4784).
need_path() {
  [ -n "$1" ] || die "$2 is empty"
  [ -d "$1" ] || die "$2 is not a folder: $1"
}

# case_begin NAME — end the case before and start this one. Under run.sh --case TEXT (RUN_CASE,
# #4784; _CASE_TEXT, read at the end of this file) a case whose NAME doesn't contain TEXT as plain
# text is skipped (see _case_debug below), and the name of one that does is added to RUN_CASE_LOG,
# so run.sh sees the match even when the case dies early.
case_begin() {
  case_end
  CASE_NAME="$1"
  CASE_FAILED=0
  [ -n "$_CASE_TEXT" ] || return 0
  case "$1" in
    *"$_CASE_TEXT"*)
      _CASE_SKIP=0
      [ -z "$_CASE_LOG" ] || printf '%s\n' "$1" >>"$_CASE_LOG"
      ;;
    *) _CASE_SKIP=1 _CASE_LAST=0 _CASE_SEEN="" ;;
  esac
}

case_end() {
  if [ -n "$CASE_NAME" ] && [ "${_CASE_SKIP:-0}" != 1 ]; then
    if [ "$CASE_FAILED" -eq 0 ]; then
      echo "PASS  $CASE_NAME"
    else
      FAILED_CASES=$((FAILED_CASES + 1))
    fi
  fi
  CASE_NAME=""
}

# Call at the end of a test file; exits non-zero when any case failed.
finish() {
  case_end
  _CASE_SKIP=0
  [ "$FAILED_CASES" -eq 0 ]
  exit $?
}

fail() {
  if [ "$CASE_FAILED" -eq 0 ]; then
    echo "FAIL  $CASE_NAME"
  fi
  CASE_FAILED=1
  echo "      $*"
}

# scratch_dir — print a new temp dir inside TEST_TMP, removed with it when the test file
# exits; safe to call in a subshell, since nothing needs registering. When mktemp fails (say
# TEST_TMP is gone), die stops the whole test file, even from `x=$(scratch_dir)`, and x never
# holds the FAIL message (#3702).
scratch_dir() {
  mktemp -d "$TEST_TMP/scratch.XXXXXX" || die "mktemp failed"
}

# scratch_repo — create a git repo on branch main with one commit; print its path.
scratch_repo() {
  local d
  d=$(scratch_dir) || exit 1
  git -C "$d" init -q >/dev/null 2>&1 || die "git init failed"
  git -C "$d" symbolic-ref HEAD refs/heads/main
  git -C "$d" config commit.gpgsign false
  git -C "$d" config core.hooksPath /dev/null
  echo "$d"
}

# scratch_conductor_home VERSION [QUEUE] [POOL] — a temp conductor home whose conductor.db is at
# schema VERSION, with a config.toml and a `marker` table holding 'real-data'
# (needs sqlite3); print its path. QUEUE and POOL add runkon-queue's and runkon-pool's
# version tables at those versions ("" for no table). For lib-branch-home.sh and
# verify's tripwire.
scratch_conductor_home() {
  local h
  h=$(scratch_dir) || exit 1
  sqlite3 "$h/conductor.db" "CREATE TABLE _conductor_meta (key TEXT PRIMARY KEY, value TEXT);
    INSERT INTO _conductor_meta VALUES ('schema_version', '$1');
    CREATE TABLE marker (v TEXT); INSERT INTO marker VALUES ('real-data');" || die "sqlite3 failed"
  [ -z "${2:-}" ] || sqlite3 "$h/conductor.db" "CREATE TABLE runkon_queue_schema_versions (version INTEGER PRIMARY KEY);
    INSERT INTO runkon_queue_schema_versions VALUES (1), ($2);" || die "sqlite3 failed"
  [ -z "${3:-}" ] || sqlite3 "$h/conductor.db" "CREATE TABLE runkon_pool_schema_versions (version INTEGER PRIMARY KEY);
    INSERT INTO runkon_pool_schema_versions VALUES (1), ($3);" || die "sqlite3 failed"
  echo 'theme = "test"' > "$h/config.toml"
  echo "$h"
}

# write_schema_versions_stub FILE — write an executable that answers
# `conductor pipeline schema-versions`: conductor's version from the current checkout's
# migrations.rs, in the crate that has it now or had it before (a failure when it declares
# none), then runkon-queue's and runkon-pool's
# from $STUB_QUEUE_SCHEMA and $STUB_POOL_SCHEMA, when set. For lib-branch-home.sh.
write_schema_versions_stub() {
  cat > "$1" <<'STUB'
#!/usr/bin/env bash
f=conductor-base/src/db_base/migrations.rs
[ -f "$f" ] || f=conductor-core/src/db_base/migrations.rs
v=$(sed -n -E 's/^pub const LATEST_SCHEMA_VERSION: u32 = ([0-9]+);.*/\1/p' "$f")
[ -n "$v" ] || { echo "error: no LATEST_SCHEMA_VERSION" >&2; exit 101; }
printf 'conductor\t_conductor_meta\t%s\n' "$v"
[ -z "${STUB_QUEUE_SCHEMA:-}" ] || printf 'runkon-queue\trunkon_queue_schema_versions\t%s\n' "$STUB_QUEUE_SCHEMA"
[ -z "${STUB_POOL_SCHEMA:-}" ] || printf 'runkon-pool\trunkon_pool_schema_versions\t%s\n' "$STUB_POOL_SCHEMA"
STUB
  chmod +x "$1"
}

# commit_file REPO PATH CONTENT MSG — write a file and commit it. An empty REPO stops the test
# file before anything is written (#4784).
commit_file() {
  need_path "$1" "commit_file: repo"
  mkdir -p "$(dirname "$1/$2")"
  printf '%s\n' "$3" > "$1/$2"
  git -C "$1" add -A
  git -C "$1" commit -q -m "$4"
}

# run_script NAME [ENV=VAL...] — run $SCRIPTS/NAME in the current directory with
# the given extra environment; set STDOUT, STDERR and EXIT.
# Inside run_with_prior_file (BIG_PRIOR_FILE set) the script gets PRIOR_CONTEXTS_FILE instead of
# PRIOR_CONTEXTS, and the exec guard in front of PATH (see below).
run_script() {
  local name="$1"
  shift
  local errf
  if [ -n "${BIG_PRIOR_FILE:-}" ]; then
    _big_args "$@"
    set -- ${_BIG_ARGS[@]+"${_BIG_ARGS[@]}"}
  fi
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(env "$@" bash "$SCRIPTS/$name" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# conductor_home — set DB_HOME to a new CONDUCTOR_HOME with a migrated database that knows the repo
# o/r as r1. The first call makes the database with the conductor under test, and later ones copy it.
_DB_TEMPLATE=""
conductor_home() {
  if [ -z "$_DB_TEMPLATE" ]; then
    command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is not installed"
    _DB_TEMPLATE=$(scratch_dir)
    env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME="$_DB_TEMPLATE" "$VERIFY_CONFIG_CONDUCTOR" repo list >/dev/null 2>&1
    [ -f "$_DB_TEMPLATE/conductor.db" ] || die "no scratch database"
    DB_HOME="$_DB_TEMPLATE" sql "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at)
      VALUES ('r1', 'r', '/tmp/r', 'https://github.com/o/r.git', '/tmp/ws', '2026-01-01T00:00:00Z');"
  fi
  DB_HOME=$(scratch_dir)
  cp -R "$_DB_TEMPLATE/." "$DB_HOME/" || die "copying the scratch database failed"
}
sql() { sqlite3 "$DB_HOME/conductor.db" "$1" || die "sqlite3 failed"; }
# quoted TEXT — TEXT as an SQL string.
quoted() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/''/g")"; }
# db_run ID WORKFLOW — a run of repo r1.
db_run() {
  sql "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, trigger, started_at, iteration, repo_id)
    VALUES ('$1', '$2', 'agent', 'running', 0, 'manual', '2026-01-01T00:00:00Z', 0, 'r1');"
}
# db_step ID RUN NAME POSITION MARKERS_JSON OUTPUT_JSON [ROLE]
db_step() {
  sql "INSERT INTO workflow_run_steps
      (id, workflow_run_id, step_name, role, position, status, started_at, markers_out, structured_output)
    VALUES ('$1', '$2', '$3', '${7:-script}', $4, 'completed', '2026-01-01T00:0$4:00Z', $(quoted "$5"), $(quoted "$6"));"
}
# db_answer STEP_ID [AT] — devin answered that gate: approved at AT, or rejected without it.
db_answer() {
  sql "UPDATE workflow_run_steps SET gate_type = step_name, gate_approved_by = 'devin',
    gate_approved_at = $([ -n "${2:-}" ] && quoted "$2" || echo NULL) WHERE id = '$1';"
}

# flow_output — print the JSON between the FLOW_OUTPUT markers of $STDOUT.
flow_output() {
  printf '%s\n' "$STDOUT" | awk '
    /^<<<END_FLOW_OUTPUT>>>/ { p = 0 }
    p { print }
    /^<<<FLOW_OUTPUT>>>/ { p = 1 }'
}

# require_flow_output — fail the case unless the FLOW_OUTPUT block is valid JSON.
require_flow_output() {
  local out
  out=$(flow_output)
  if [ -z "$out" ] || ! printf '%s' "$out" | jq -e 'type == "object"' >/dev/null 2>&1; then
    fail "FLOW_OUTPUT block missing or not a JSON object; stdout: $STDOUT"
    return 1
  fi
}

assert_eq() { # EXPECTED ACTUAL [WHAT]
  if [ "$1" != "$2" ]; then
    fail "${3:-value}: expected [$1], got [$2]"
  fi
}

assert_exit() {
  if [ "$EXIT" -ne "$1" ]; then
    fail "exit code: expected $1, got $EXIT; stderr: $STDERR"
  fi
}

assert_exit_nonzero() {
  if [ "$EXIT" -eq 0 ]; then
    fail "expected a non-zero exit, got 0; stdout: $STDOUT"
  fi
}

# assert_jq EXPR — jq -e EXPR over the FLOW_OUTPUT must be truthy.
assert_jq() {
  require_flow_output || return 0
  if ! flow_output | jq -e "$1" >/dev/null 2>&1; then
    fail "jq check failed: $1"
    echo "      flow output: $(flow_output | jq -c .)"
  fi
}

assert_marker() {
  assert_jq "(.markers | index(\"$1\")) != null"
}

assert_no_marker() {
  assert_jq "(.markers | index(\"$1\")) == null"
}

assert_no_markers() {
  assert_jq '.markers == []'
}

assert_stderr_contains() {
  case "$STDERR" in
    *"$1"*) ;;
    *) fail "stderr does not contain [$1]; stderr: $STDERR" ;;
  esac
}

assert_context_contains() {
  require_flow_output || return 0
  local ctx
  ctx=$(flow_output | jq -r '.context')
  case "$ctx" in
    *"$1"*) ;;
    *) fail "context does not contain [$1]; context: $ctx" ;;
  esac
}

# assert_stdout_contains TEXT / assert_stdout_not_contains TEXT — for scripts that
# print plain text (pr-body.sh) rather than a FLOW_OUTPUT block.
assert_stdout_contains() {
  case "$STDOUT" in
    *"$1"*) ;;
    *) fail "stdout does not contain [$1]; stdout: $STDOUT" ;;
  esac
}

assert_stdout_not_contains() {
  case "$STDOUT" in
    *"$1"*) fail "stdout contains [$1]; stdout: $STDOUT" ;;
  esac
}

# --- Large step values (#4413) ------------------------------------------------------------------
# On Linux one argument or environment string may be at most 131,072 bytes, and runkon passes a
# longer PRIOR_CONTEXTS as PRIOR_CONTEXTS_FILE, a path to a file, with PRIOR_CONTEXTS unset. These
# helpers run a script that way and catch any command it starts with a too-large string.
BIG_LIMIT=131072

# big_history HISTORY_JSON [BYTES] — print the history with one extra entry in front: a step no
# script reads ("big-history-padding") whose context is long enough that the whole array is at
# least BYTES (default 300000) bytes. A script must give the same result for it as for HISTORY.
big_history() {
  local base="$1" bytes="${2:-300000}" have pad
  have=$(printf '%s' "$base" | LC_ALL=C wc -c | tr -d ' ')
  pad=$((bytes - have))
  [ "$pad" -gt 0 ] || pad=1
  head -c "$pad" /dev/zero | tr '\0' 'p' \
    | jq -cRs --argjson base "$base" '[{step: "big-history-padding", iteration: 0, context: ., markers: []}] + $base' \
    || die "big_history: could not pad the history"
}

# big_exec_guard — make a dir of shims for jq, gh, git, cat and conductor, and vc-conductor, and
# print its path. Put it first on PATH. Each shim records "TOOL: … string of N bytes" in its
# dir's log and fails when one of its arguments or environment strings is over the limit, so a
# too-large string is caught on every OS, not only by Linux's E2BIG (which fails the exec of the
# shim itself). Otherwise it runs the next TOOL on PATH after its own dir, so the test's stubs
# still answer. vc-conductor runs the VERIFY_CONFIG_CONDUCTOR set when the guard was made: point
# VERIFY_CONFIG_CONDUCTOR at "$dir/vc-conductor" for the run.
big_exec_guard() {
  local dir tool real_conductor="${VERIFY_CONFIG_CONDUCTOR:-}"
  dir=$(scratch_dir) || exit 1
  : > "$dir/log"
  for tool in jq gh git cat conductor vc-conductor; do
    {
      printf '#!/usr/bin/env bash\n'
      printf 'GUARD_DIR=%q TOOL=%q REAL_CONDUCTOR=%q LIMIT=%q\n' "$dir" "$tool" "$real_conductor" "$BIG_LIMIT"
      cat <<'SHIM'
log="$GUARD_DIR/log"
over=0
# Count bytes, not characters, without changing the locale the real tool gets.
lc_set=${LC_ALL+x} lc_old=${LC_ALL-}
LC_ALL=C
for a in "$@"; do
  if [ $(( ${#a} + 1 )) -gt "$LIMIT" ]; then
    echo "$TOOL: argument string of $(( ${#a} + 1 )) bytes" >> "$log"
    over=1
  fi
done
for n in $(compgen -e); do
  v="${!n}"
  if [ $(( ${#n} + ${#v} + 2 )) -gt "$LIMIT" ]; then
    echo "$TOOL: environment string $n of $(( ${#n} + ${#v} + 2 )) bytes" >> "$log"
    over=1
  fi
done
unset v
if [ -n "$lc_set" ]; then LC_ALL=$lc_old; else unset LC_ALL; fi
if [ "$over" -ne 0 ]; then
  echo "exec guard: $TOOL was started with an argument or environment string over $LIMIT bytes" >&2
  exit 126
fi
if [ "$TOOL" = vc-conductor ]; then
  [ -n "$REAL_CONDUCTOR" ] || { echo "exec guard: no VERIFY_CONFIG_CONDUCTOR" >&2; exit 127; }
  exec "$REAL_CONDUCTOR" "$@"
fi
rest=""
IFS=: read -r -a parts <<< "$PATH"
for p in "${parts[@]}"; do
  [ "$p" = "$GUARD_DIR" ] && continue
  rest="${rest:+$rest:}$p"
done
real=$(PATH="$rest" command -v "$TOOL") || { echo "exec guard: no $TOOL on PATH" >&2; exit 127; }
exec "$real" "$@"
SHIM
    } > "$dir/$tool"
    chmod +x "$dir/$tool"
  done
  echo "$dir"
}

# assert_guard_clean GUARD_DIR — fail the case when a shim saw a too-large string.
assert_guard_clean() {
  if [ -s "$1/log" ]; then
    fail "a command was started with a string over $BIG_LIMIT bytes: $(cat "$1/log")"
  fi
}

# _big_args ENV=VAL... — the run's environment arguments for a run with BIG_PRIOR_FILE: any
# PRIOR_CONTEXTS dropped and unset, PRIOR_CONTEXTS_FILE set, BIG_GUARD in front of PATH (the
# given PATH, else this shell's) and VERIFY_CONFIG_CONDUCTOR at the guard's vc-conductor. Sets
# _BIG_ARGS.
_big_args() {
  local arg path="$PATH"
  _BIG_ARGS=(-u PRIOR_CONTEXTS)
  for arg in "$@"; do
    case "$arg" in
      PRIOR_CONTEXTS=*) ;;
      PATH=*) path="${arg#PATH=}" ;;
      *) _BIG_ARGS+=("$arg") ;;
    esac
  done
  _BIG_ARGS+=("PATH=$BIG_GUARD:$path" "PRIOR_CONTEXTS_FILE=$BIG_PRIOR_FILE")
  [ -z "${VERIFY_CONFIG_CONDUCTOR:-}" ] || _BIG_ARGS+=("VERIFY_CONFIG_CONDUCTOR=$BIG_GUARD/vc-conductor")
}

# run_with_prior_file HISTORY_FILE GUARD_DIR CMD [ARGS...] — run CMD (a test's own runner, which
# ends in run_script) so that the script reads the history from HISTORY_FILE through
# PRIOR_CONTEXTS_FILE, with PRIOR_CONTEXTS unset and the guard GUARD_DIR in front. A
# VERIFY_CONFIG_CONDUCTOR among the runner's arguments is replaced by the guard's.
run_with_prior_file() {
  local file="$1" guard="$2"
  shift 2
  BIG_PRIOR_FILE="$file" BIG_GUARD="$guard"
  "$@"
  BIG_PRIOR_FILE="" BIG_GUARD=""
}

# big_compare HISTORY CMD [ARGS...] — the large-history check (#4413). Run CMD ARGS with
# PRIOR_CONTEXTS=HISTORY added to ARGS, then with HISTORY padded to 300,000 bytes or more
# (big_history) in PRIOR_CONTEXTS_FILE, under a new exec guard. Fail the case when the exit
# status, the FLOW_OUTPUT (or stdout, when there is none) or the output of $BIG_SNAPSHOT (a
# command, eval'd after each run, such as the stub's calls) differ, or when the guard saw a
# string over the limit. $BIG_RESET, when set, is eval'd before each run (to empty the stub's
# calls, say). STDOUT, STDERR and EXIT are the file run's; BIG_FILE is the file.
big_compare() {
  local history="$1" env_exit env_out env_snap="" file_out file_snap="" guard
  shift
  [ -z "${BIG_RESET:-}" ] || eval "$BIG_RESET"
  "$@" "PRIOR_CONTEXTS=$history"
  env_exit=$EXIT
  env_out=$(flow_output)
  [ -n "$env_out" ] || env_out=$STDOUT
  [ -z "${BIG_SNAPSHOT:-}" ] || env_snap=$(eval "$BIG_SNAPSHOT")
  BIG_FILE="$(scratch_dir)/prior-contexts.json"
  big_history "$history" > "$BIG_FILE"
  [ "$(LC_ALL=C wc -c < "$BIG_FILE" | tr -d ' ')" -ge 300000 ] || die "big_history made a short file"
  guard=$(big_exec_guard)
  [ -z "${BIG_RESET:-}" ] || eval "$BIG_RESET"
  run_with_prior_file "$BIG_FILE" "$guard" "$@"
  file_out=$(flow_output)
  [ -n "$file_out" ] || file_out=$STDOUT
  [ -z "${BIG_SNAPSHOT:-}" ] || file_snap=$(eval "$BIG_SNAPSHOT")
  assert_guard_clean "$guard"
  assert_eq "$env_exit" "$EXIT" "exit status with the history in PRIOR_CONTEXTS_FILE (stderr: $STDERR)"
  assert_eq "$env_out" "$file_out" "output with the history in PRIOR_CONTEXTS_FILE"
  assert_eq "$env_snap" "$file_snap" "${BIG_SNAPSHOT:-snapshot} with the history in PRIOR_CONTEXTS_FILE"
}

# --- run.sh --case TEXT (#4784) ----------------------------------------------------------------
# Cases are plain code between two case_begin lines, so a case that doesn't match is skipped by a
# DEBUG trap under extdebug: while _CASE_SKIP is 1, each command of the test file's own top level
# is skipped, except case_begin, case_end, finish, source and `.`, a `for` header (a case_begin can
# sit in the loop), a call of a function that calls case_begin (a wrapper such as new_case NAME), and
# plain assignments (`name=…`, export, declare, readonly), with the command substitutions in them,
# because later cases use what they set. Function definitions aren't simple commands, so they always
# run. Commands in functions and sourced files run as usual. A skipped command returns 0, so a
# `while` in a skipped case would loop forever: a skipped command at a line before the last one, or
# the same command again on a line, means a loop, and the trap runs `break`.
# Before the first case the file moves to an empty folder outside any git repo, so a case that runs
# without the `cd "$repo"` of a skipped one before it can't reach the caller's checkout.

# _case_assignment CMD — CMD is only assignments: each word until the end is NAME=VALUE, and no
# unquoted blank, `;`, `&` or `|` outside $(…), ${…} and quotes leads to another word.
_CASE_ASSIGN_RE='^[A-Za-z_][A-Za-z0-9_]*(\[[^]]*\])?\+?='
_case_assignment() {
  local s=$1 c i=0 n q="" d=0 rest
  [[ $s =~ $_CASE_ASSIGN_RE ]] || return 1
  case "$s" in *[[:space:]\;\&\|]*) ;; *) return 0 ;; esac
  n=${#s}
  while [ "$i" -lt "$n" ]; do
    c=${s:i:1}
    if [ "$q" = "'" ]; then
      [ "$c" = "'" ] && q=""
    elif [ "$c" = '\' ]; then
      i=$((i + 1))
    elif [ "$q" = '"' ] && [ "$d" -eq 0 ]; then
      [ "$c" = '"' ] && q=""
    else
      case "$c" in
        "'") [ "$d" -eq 0 ] && q="'" ;;
        '"') [ "$d" -eq 0 ] && q='"' ;;
        '(' | '{') d=$((d + 1)) ;;
        ')' | '}') d=$((d - 1)) ;;
        ' ' | $'\t' | $'\n' | ';' | '&' | '|')
          if [ "$d" -eq 0 ]; then
            rest=${s:i+1}
            [[ $rest =~ ^[[:space:]]*$ ]] && return 0
            rest=${rest#"${rest%%[![:space:]]*}"}
            [[ $rest =~ $_CASE_ASSIGN_RE ]] || return 1
          fi
          ;;
      esac
    fi
    i=$((i + 1))
  done
  return 0
}

# _case_wrapper NAME — NAME is a function that calls case_begin; cached in _CASE_WRAPPERS and
# _CASE_PLAIN.
_CASE_WRAPPERS=" " _CASE_PLAIN=" "
_case_wrapper() {
  case "$_CASE_WRAPPERS" in *" $1 "*) return 0 ;; esac
  case "$_CASE_PLAIN" in *" $1 "*) return 1 ;; esac
  case "$1" in '' | *[!A-Za-z0-9_-]*) return 1 ;; esac
  if declare -F "$1" >/dev/null && case "$(declare -f "$1")" in *case_begin*) true ;; *) false ;; esac; then
    _CASE_WRAPPERS="$_CASE_WRAPPERS$1 "
    return 0
  fi
  _CASE_PLAIN="$_CASE_PLAIN$1 "
  return 1
}

# _case_debug DEPTH LINE — for the DEBUG trap in a skipped case: 0 runs the command, 1 skips it and 3
# skips it and ends the loop it is in. DEPTH is ${#BASH_SOURCE[@]}: above 1 in a function or a
# sourced file. A subshell (BASH_SUBSHELL) runs only inside the lines of the last command that ran,
# from the line after the one before it: the $(…) of an assignment, not a `( … )` of the case.
_CASE_SKIP=0 _CASE_LAST=0 _CASE_SEEN="" _CASE_SUB_FROM=0 _CASE_SUB_TO=0
_case_debug() {
  [ "$1" -le 1 ] || return 0
  local line=$2 cmd=$BASH_COMMAND from loop=0
  if [ "$BASH_SUBSHELL" -gt 0 ]; then
    [ "$line" -gt "$_CASE_SUB_FROM" ] && [ "$line" -le "$_CASE_SUB_TO" ] && return 0
    return 1
  fi
  from=$_CASE_LAST
  if [ "$line" -lt "$_CASE_LAST" ]; then
    loop=1
    _CASE_SEEN="<$cmd>"
  elif [ "$line" -eq "$_CASE_LAST" ]; then
    case "$_CASE_SEEN" in *"<$cmd>"*) loop=1 _CASE_SEEN="" ;; esac
    _CASE_SEEN="$_CASE_SEEN<$cmd>"
  else
    _CASE_SEEN="<$cmd>"
  fi
  _CASE_LAST=$line
  case "$cmd" in
    case_begin | case_begin\ * | case_end | finish | source\ * | .\ * | for\ * \
      | export\ * | declare\ * | typeset\ * | readonly\ *)
      _CASE_SUB_FROM=$from _CASE_SUB_TO=$line
      return 0
      ;;
  esac
  if _case_assignment "$cmd" || _case_wrapper "${cmd%%[[:space:]]*}"; then
    _CASE_SUB_FROM=$from _CASE_SUB_TO=$line
    return 0
  fi
  [ "$loop" -eq 0 ] || return 3
  return 1
}

# Read once and unset, so a test file this one starts (test-lib.sh's children) runs whole.
_CASE_TEXT=${RUN_CASE:-} _CASE_LOG=${RUN_CASE_LOG:-}
unset RUN_CASE RUN_CASE_LOG
if [ -n "$_CASE_TEXT" ]; then
  mkdir "$TEST_TMP/cwd" && cd "$TEST_TMP/cwd" || die "--case: can't make its empty folder"
  export GIT_CEILING_DIRECTORIES="$TEST_TMP"
  if git rev-parse --git-dir >/dev/null 2>&1; then
    die "--case: its empty folder $TEST_TMP/cwd is inside a git repo"
  fi
  # set -T: bash 3.2 (macOS) doesn't pass the trap on to a `( … )` with extdebug alone.
  shopt -s extdebug
  set -T
  # The trap's last status decides: not 0 skips the command. `break` runs here, in the loop's scope.
  trap 'if [ "${_CASE_SKIP:-0}" = 1 ]; then _case_debug "${#BASH_SOURCE[@]}" "$LINENO"; case $? in 0) true ;; 1) false ;; *) break 2>/dev/null; false ;; esac; fi' DEBUG
fi

#!/usr/bin/env bash
# lib-paired-release.sh — what the `paired-release` workflow's scripts share (#4288). Source it
# after lib-path.sh: source "$(lib_path lib-paired-release.sh)"
# It defines functions and runs nothing. Bash 3.2 compatible. Not in the pipeline base: the
# workflow releases a library (runkon) with conductor-ai, and edits its Cargo.toml.
#
#   paired_clean VAR             VAR's value, "" when unset or still holding an unrendered {{…}}
#   paired_dry_run               succeeds in a dry run: DRY_RUN (the engine's --dry-run, which
#                                {{dry_run}} always is) or CONDUCTOR_DRY_RUN (the workflow's own
#                                dry_run input) is "true"
#   paired_emit CONTEXT [JQ_ARGS…]  the FLOW_OUTPUT block; `--arg name value` adds a string field
#   paired_refuse MSG            stops the run on purpose (FLOW_STOP as the last stderr line)
#   paired_fail MSG              an error: the run fails
#   paired_flat TEXT             TEXT on one line
#   paired_join SEP LINES        LINES (newline-separated) on one line
#   paired_issue_numbers TEXT    the issue numbers in "#12, 13 14", one per line, without repeats;
#                                fails on a token that isn't one
#   paired_repo_field SLUG COL   repos.COL of a registered repo, from conductor's database
#   paired_worktree_path REPO WT the path of a repo's active worktree, "" when there is none
#   paired_ensure_worktree REPO WT BASE  prints that path, creating the conductor worktree when needed
#   paired_run_status ID         a workflow run's status, "" when it isn't in the database
#   paired_run_state STATUS      active, completed, cancelled or stuck (only a resume goes on)
#   paired_start_release REPO WT VERSION [NAME=VALUE…]  starts `release` in the background, with
#                                those extra inputs, and prints the run ID
#   paired_default_branch DIR    origin's default branch in the clone at DIR (main when unknown)
#   paired_released_sha DIR REF VERSION  the commit being released: REF, or its parent when REF is
#                                the version commit `release: VERSION`, which only changes versions
#   paired_lock_packages FILE    Cargo.lock as "name<TAB>version<TAB>source<TAB>checksum" lines,
#                                "-" for a missing source or checksum
#   paired_db_snapshot SRC DEST  a consistent copy of a database other processes write to
#   paired_failed_tests FILE     the failing tests in cargo test or cargo nextest output
#   paired_status_text COUNT FIRST RUN_ID  a failure's commit status description, at most 140
#                                characters (GitHub's limit)
#
# The database is read with `sqlite3 -readonly`, at lib-branch-home.sh's real_db_path, which the
# caller sources too.

paired_clean() {
  local v="${!1:-}"
  [[ "${v}" == *"{{"* ]] && v=""
  printf '%s' "${v}"
}

paired_dry_run() {
  [ "$(paired_clean DRY_RUN)" = "true" ] || [ "$(paired_clean CONDUCTOR_DRY_RUN)" = "true" ]
}

paired_flat() { printf '%s' "$1" | tr '\r\n\t' '   '; }

paired_join() { awk -v sep="$1" 'NF { printf "%s%s", (n++ ? sep : ""), $0 } END { if (n) print "" }' <<< "$2"; }

paired_emit() {
  local context="$1"
  shift
  jq -n --arg context "${context}" "$@" '{markers: []} + $ARGS.named' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

paired_refuse() { printf 'FLOW_STOP: paired release: %s\n' "$(paired_flat "$*")" >&2; exit 1; }
paired_fail() { printf 'paired release: %s\n' "$(paired_flat "$*")" >&2; exit 1; }

paired_issue_numbers() {
  local tok out=""
  for tok in $(printf '%s' "${1:-}" | tr ',\r\n\t' '    '); do
    tok="${tok#\#}"
    [[ "${tok}" =~ ^[0-9]+$ ]] || { echo "not an issue number: ${tok}" >&2; return 1; }
    out="${out}$((10#${tok}))"$'\n'
  done
  printf '%s' "${out}" | awk 'NF && !seen[$0]++'
}

# _paired_sql QUERY — one read-only query on the real database.
_paired_sql() {
  local db
  db=$(real_db_path)
  [ -e "${db}" ] || { echo "no conductor database at ${db}" >&2; return 1; }
  sqlite3 -readonly "${db}" "$1" < /dev/null
}

# _paired_name NAME — a slug that is safe in a query.
_paired_name() { [[ "$1" =~ ^[A-Za-z0-9._+@-]+$ ]] || { echo "not a slug: '$1'" >&2; return 1; }; }

paired_repo_field() {
  _paired_name "$1" || return 1
  _paired_sql "SELECT $2 FROM repos WHERE slug = '$1'"
}

paired_worktree_path() {
  _paired_name "$1" && _paired_name "$2" || return 1
  _paired_sql "SELECT w.path FROM worktrees w JOIN repos r ON r.id = w.repo_id
    WHERE r.slug = '$1' AND w.slug = '$2' AND w.status = 'active'"
}

paired_ensure_worktree() {
  local path out
  path=$(paired_worktree_path "$1" "$2") || return 1
  if [ -z "${path}" ]; then
    if ! out=$(_paired_conductor worktree create "$1" "$2" --from "$3" < /dev/null 2>&1); then
      echo "conductor worktree create $1 $2 --from $3 failed: $(tail -n 3 <<< "${out}")" >&2
      return 1
    fi
    path=$(paired_worktree_path "$1" "$2") || return 1
  fi
  [ -n "${path}" ] && [ -d "${path}" ] || { echo "no directory for worktree $2 of $1 ('${path}')" >&2; return 1; }
  printf '%s\n' "${path}"
}

paired_run_status() {
  [[ "$1" =~ ^[0-9A-Za-z]+$ ]] || { echo "not a run ID: '$1'" >&2; return 1; }
  _paired_sql "SELECT status FROM workflow_runs WHERE id = '$1'"
}

paired_run_state() {
  case "$1" in
    completed) echo completed ;;
    pending | running | waiting | cancelling) echo active ;;
    cancelled | "") echo cancelled ;;
    *) echo stuck ;;
  esac
}

# _paired_conductor ARGS… — conductor without this run's own variables: a run it starts inherits
# the environment, and its scripts must not read this run's inputs (ALLOW_UNVALIDATED, a dry run)
# or this repo's pipeline folders as their own.
_paired_conductor() {
  env -u DRY_RUN -u ALLOW_UNVALIDATED -u LIBRARY -u LIBRARY_VERSION -u LIBRARY_REPO \
    -u LIBRARY_PATH -u LIBRARY_SHA -u HOST_VERSION -u HOST_REPO -u HOST_SLUG \
    -u CONDUCTOR_DRY_RUN -u CONDUCTOR_ALLOW_UNVALIDATED -u CONDUCTOR_LIBRARY \
    -u CONDUCTOR_LIBRARY_VERSION -u CONDUCTOR_HOST_VERSION \
    -u LOCAL_SUITE -u CONDUCTOR_LOCAL_SUITE \
    -u CONDUCTOR_PIPELINE_REPO -u CONDUCTOR_PIPELINE_BASE \
    conductor "$@"
}

paired_start_release() {
  local errf out rc=0 id input
  local -a inputs=(--input "version=$3")
  for input in "${@:4}"; do inputs+=(--input "${input}"); done
  errf=$(mktemp "${TMPDIR:-/tmp}/paired_start.XXXXXX") || return 1
  out=$(_paired_conductor workflow run release "$1" "$2" "${inputs[@]}" --background \
    < /dev/null 2> "${errf}") || rc=$?
  id=$(tail -n 1 <<< "${out}")
  if [ "${rc}" -ne 0 ] || ! [[ "${id}" =~ ^[0-9A-Z]{10,}$ ]]; then
    echo "starting release of $1 in $2 failed (exit ${rc}): $(tail -n 3 "${errf}") ${out}" >&2
    rm -f "${errf}"
    return 1
  fi
  rm -f "${errf}"
  printf '%s\n' "${id}"
}

paired_default_branch() {
  local ref
  ref=$(git -C "$1" symbolic-ref -q --short refs/remotes/origin/HEAD 2>/dev/null) || ref=""
  ref="${ref#origin/}"
  printf '%s\n' "${ref:-main}"
}

paired_released_sha() {
  local subject
  subject=$(git -C "$1" log -1 --format=%s "$2" 2>/dev/null) || return 1
  if [ "${subject}" = "release: $3" ]; then
    git -C "$1" rev-parse --verify -q "$2~1^{commit}"
  else
    git -C "$1" rev-parse --verify -q "$2^{commit}"
  fi
}

paired_lock_packages() {
  awk '
    function flush() {
      if (name != "") printf "%s\t%s\t%s\t%s\n", name, ver, src, sum
      name = ""; ver = "-"; src = "-"; sum = "-"
    }
    function value(s) { sub(/^[^"]*"/, "", s); sub(/".*$/, "", s); return s }
    BEGIN { flush() }
    /^\[/ { flush(); in_pkg = ($0 == "[[package]]"); next }
    !in_pkg { next }
    /^name = "/ { name = value($0) }
    /^version = "/ { ver = value($0) }
    /^source = "/ { src = value($0) }
    /^checksum = "/ { sum = value($0) }
    END { flush() }
  ' "$1"
}

# The backup runs inside a read transaction: a plain .backup starts over each time another
# process commits, and never ends on a database in use.
paired_db_snapshot() {
  case "$2" in *"'"*) echo "a quote in the path $2" >&2; return 1 ;; esac
  printf ".bail on\nBEGIN;\nSELECT count(*) FROM sqlite_master;\n.backup '%s'\nCOMMIT;\n" "$2" \
    | sqlite3 -readonly "$1" > /dev/null
}

# nextest: "        FAIL [   0.1s] (3/9) conductor-core queue::tests::x" (or TIMEOUT, SIGABRT, …),
# printed when it happens and again in the summary. cargo test: "test queue::tests::x ... FAILED".
paired_failed_tests() {
  awk '
    /^[ \t]*(TRY [0-9]+ )?(FAIL|LEAK-FAIL|TIMEOUT|ABORT|SIG[A-Z0-9]+) +\[/ {
      sub(/^[^]]*\][ \t]*/, ""); sub(/^\([^)]*\)[ \t]*/, ""); sub(/[ \t]+$/, "")
      if (!seen[$0]++) print
      next
    }
    /^test .* \.\.\. FAILED/ {
      sub(/^test /, ""); sub(/ \.\.\. FAILED.*$/, "")
      if (!seen[$0]++) print
    }
  ' "$1"
}

paired_status_text() {
  local first head tail room
  first=$(paired_flat "$2")
  head="$1 failing: "
  tail=" (run $3)"
  room=$((140 - ${#head} - ${#tail}))
  # The end of a test's path says which test it is, so the start is cut.
  [ "${#first}" -le "${room}" ] || first="...${first:$((${#first} - room + 3))}"
  printf '%s%s%s' "${head}" "${first}" "${tail}"
}

#!/usr/bin/env bash
# lib-paired-release.sh — what the scripts of the `paired-release` workflow (#4288) and of
# `paired-start` (#4389) share. Source it after lib-path.sh: source "$(lib_path lib-paired-release.sh)"
# It defines functions and runs nothing. Bash 3.2 compatible. Not in the pipeline base: the
# workflows pair a library (runkon) with conductor-ai, and edit its Cargo.toml.
#
#   paired_clean VAR             VAR's value, "" when unset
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
#   paired_lock_diff BASE NEW PREFIX  the packages not named PREFIX* that differ between two
#                                Cargo.lock files, in name, version, source or checksum:
#                                "removed<TAB>name<TAB>version" for one only in BASE and
#                                "added<TAB>name<TAB>version" for one only in NEW (a moved
#                                package is both)
#   paired_pairs_re LIBRARY VERSION  the regex a host milestone's description matches when it
#                                says `Pairs with LIBRARY VERSION`
#   paired_has_patch TEXT        succeeds when a Cargo.toml's TEXT has a [patch…] section
#   paired_takes_branch TEXT LIBRARY VERSION  succeeds when a root Cargo.toml's TEXT patches
#                                LIBRARY-flow with LIBRARY's branch release/VERSION
#   paired_library_links LIBRARY LIBRARY_REPO LIBRARY_VERSION HOST_REPO HOST_VERSION ALLOWED
#                                reads which host issue each issue of the library milestone
#                                blocks (GitHub's blocked-by links). Prints tab-separated lines:
#                                  number N            every issue of the milestone
#                                  open N TITLE        one still open
#                                  no_host N TITLE (REASON)  labelled no-host-use or umbrella,
#                                                      or closed as not planned; REASON is
#                                                      no-host-use, umbrella or not planned
#                                  excused N TITLE     named in ALLOWED (issue numbers, one a line)
#                                  used N HOST         blocks HOST, an issue of the host milestone
#                                  unused N TITLE      blocks none of them
#                                  reason TEXT         a failed gh call, an unreadable reply or an
#                                                      empty milestone: a reason to refuse
#                                Needs lib-gh-retry.sh.
#   paired_db_snapshot SRC DEST  a consistent copy of a database other processes write to
#   paired_failed_tests FILE     the failing tests in cargo test or cargo nextest output
#   paired_status_text COUNT FIRST RUN_ID  a failure's commit status description, at most 140
#                                characters (GitHub's limit)
#
# The database is read with `sqlite3 -readonly`, at lib-branch-home.sh's real_db_path, which the
# caller sources too.

paired_clean() { printf '%s' "${!1:-}"; }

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

paired_lock_diff() {
  local d
  d=$(mktemp -d "${TMPDIR:-/tmp}/paired_lock.XXXXXX") || return 1
  paired_lock_packages "$1" | awk -F '\t' -v p="$3" 'index($1, p) != 1' | LC_ALL=C sort > "${d}/base"
  paired_lock_packages "$2" | awk -F '\t' -v p="$3" 'index($1, p) != 1' | LC_ALL=C sort > "${d}/new"
  LC_ALL=C comm -23 "${d}/base" "${d}/new" | awk -F '\t' '{ print "removed\t" $1 "\t" $2 }'
  LC_ALL=C comm -13 "${d}/base" "${d}/new" | awk -F '\t' '{ print "added\t" $1 "\t" $2 }'
  rm -rf "${d}"
}

# The version, regex-escaped, then the end, a character that can't continue a version, or a `.`
# that ends a sentence, as the library's own release check matches it: 0.24.0-alpha doesn't match
# 0.24.0-alpha.1.
paired_pairs_re() {
  printf '%s' "Pairs with $1 ${2//./\\.}([^0-9A-Za-z.-]|\\.([^0-9A-Za-z]|\$)|\$)"
}

paired_has_patch() { grep -E '^[[:space:]]*\[patch' <<< "$1" >/dev/null; }

paired_takes_branch() {
  awk -v lib="$2-flow" -v branch="branch = \"release/$3\"" '
    /^[ \t]*\[/ { in_patch = ($0 ~ /^[ \t]*\[patch\.crates-io\]/); next }
    in_patch && $1 == lib && index($0, branch) { found = 1 }
    END { exit !found }' <<< "$1"
}

paired_library_links() {
  local lib="$1" lib_repo="$2" lib_version="$3" host_repo="$4" host_version="$5" allowed="${6:-}"
  local err issues rows n exempt state title blocks host
  err=$(mktemp "${TMPDIR:-/tmp}/paired_links.XXXXXX") || { printf 'reason\tmktemp failed\n'; return 1; }
  if ! issues=$(gh_retry gh issue list --repo "${lib_repo}" --milestone "${lib_version}" --state all \
         --limit 500 --json number,title,labels,state,stateReason < /dev/null 2>"${err}"); then
    printf 'reason\tcould not list %s'"'"'s milestone %s: %s\n' "${lib_repo}" "${lib_version}" "$(_paired_why "${err}")"
  elif ! rows=$(jq -r '.[] | [ (.number | tostring),
           ([.labels[]?.name] as $l
            | if ($l | index("no-host-use")) != null then "no-host-use"
              elif ($l | index("umbrella")) != null then "umbrella"
              elif .state == "CLOSED" and .stateReason == "NOT_PLANNED" then "not planned"
              else "-" end),
           (.state // ""), .title ] | @tsv' <<< "${issues}" 2>"${err}"); then
    printf 'reason\tcould not read %s'"'"'s milestone %s: %s\n' "${lib_repo}" "${lib_version}" "$(_paired_why "${err}")"
  elif [ -z "${rows}" ]; then
    printf 'reason\t%s'"'"'s milestone %s has no issues\n' "${lib_repo}" "${lib_version}"
  else
    while IFS=$'\t' read -r n exempt state title; do
      [ -n "${n}" ] || continue
      printf 'number\t%s\n' "${n}"
      [ "${state}" != "OPEN" ] || printf 'open\t%s\t%s\n' "${n}" "${title}"
      if [ "${exempt}" != - ]; then
        printf 'no_host\t%s\t%s (%s)\n' "${n}" "${title}" "${exempt}"
      elif grep -qxF -- "${n}" <<< "${allowed}"; then
        printf 'excused\t%s\t%s\n' "${n}" "${title}"
      elif ! blocks=$(gh_retry gh api --paginate "repos/${lib_repo}/issues/${n}/dependencies/blocking?per_page=100" \
               < /dev/null 2>"${err}"); then
        printf 'reason\tcould not read the issues %s#%s blocks: %s\n' "${lib}" "${n}" "$(_paired_why "${err}")"
      elif ! host=$(jq -rs --arg repo "${host_repo}" --arg t "${host_version}" '
               [ add // [] | .[]
                 | select(((.repository_url // "") | ascii_downcase | endswith("/repos/" + ($repo | ascii_downcase)))
                          and .milestone.title == $t) | .number ] | first // empty' <<< "${blocks}" 2>"${err}"); then
        printf 'reason\tcould not read the issues %s#%s blocks: %s\n' "${lib}" "${n}" "$(_paired_why "${err}")"
      elif [ -n "${host}" ]; then
        printf 'used\t%s\t%s\n' "${n}" "${host}"
      else
        printf 'unused\t%s\t%s\n' "${n}" "${title}"
      fi
    done <<< "${rows}"
  fi
  rm -f "${err}"
  return 0
}

# _paired_why FILE — the last non-empty line of an error file, on one line.
_paired_why() { paired_flat "$(sed '/^[[:space:]]*$/d' "$1" | tail -n 1)"; }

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

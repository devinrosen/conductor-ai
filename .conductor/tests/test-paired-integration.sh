#!/usr/bin/env bash
# paired-integration.sh (#4288): the status it posts on the library's commit, the library commit it
# names on a failure, and that the integration build never sees the real conductor home. `cargo`,
# `gh` and the built `conductor` are stubs; git is real, with a scratch library and host. Not in the
# pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"
export GH_RETRY_DELAYS=0

# Stubs, driven by files in $STUB_DIR. Each logs "<name>|<CONDUCTOR_HOME>|<CONDUCTOR_DB_PATH>|<args>",
# with `unset` for a variable that isn't set.
#   cargo      — `update --precise SHA` writes the lock; `build` puts the built conductor in the
#                target dir. bad_lock, bad_build and bad_test hold the library SHAs that fail.
#                test_name is the failing test; a `flaky` file fails one test run and goes away.
#   conductor  — the integration build: `repo list` migrates the database it is pointed at to 91.
#   gh         — logs posted statuses to posts, answers statuses-<SHA>.json.
STUBS=$(scratch_dir)
cat > "$STUBS/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo|${CONDUCTOR_HOME-unset}|${CONDUCTOR_DB_PATH-unset}|$*" >> "$STUB_DIR/calls"
listed() { [ -f "$STUB_DIR/$1" ] && grep -qF "$2" "$STUB_DIR/$1"; }
sha=$(sed -n 's/^source = "git+.*#\(.*\)"$/\1/p' Cargo.lock 2>/dev/null | head -n 1)
case "$*" in
  "nextest --version") [ -f "$STUB_DIR/nextest" ] || exit 1 ;;
  "update -p runkon-flow --precise "*)
    new="$5"
    if listed bad_lock "$new"; then echo "error: failed to select a version" >&2; exit 101; fi
    printf '[[package]]\nname = "runkon-flow"\nversion = "0.23.0-alpha"\nsource = "git+https://github.com/acme/runkon?branch=release%%2F0.24.0-alpha#%s"\n' "$new" > Cargo.lock ;;
  "build --workspace")
    if listed bad_build "$sha"; then echo "error: could not compile conductor-core" >&2; exit 101; fi
    mkdir -p "$CARGO_TARGET_DIR/debug"
    cp "$STUBS/built-conductor" "$CARGO_TARGET_DIR/debug/conductor" ;;
  "clippy "*) ;;
  "test "* | "nextest run "*)
    name=$(cat "$STUB_DIR/test_name")
    failing=""
    if listed bad_test "$sha"; then failing=1; fi
    if [ -f "$STUB_DIR/flaky" ]; then rm "$STUB_DIR/flaky"; failing=1; fi
    if [ -n "$failing" ] && [ "$1" = nextest ]; then
      echo "        FAIL [   0.004s] (3/9) conductor-core $name"
      echo "     Summary [   1.0s] 9 tests run: 8 passed, 1 failed, 0 skipped"
      echo "        FAIL [   0.004s] (3/9) conductor-core $name"
      exit 100
    elif [ -n "$failing" ]; then
      echo "test $name ... FAILED"
      echo "test result: FAILED. 6 passed; 1 failed"
      exit 101
    fi
    echo "test result: ok. 7 passed; 0 failed" ;;
  *) echo "cargo stub: unexpected call: $*" >&2; exit 1 ;;
esac
exit 0
STUB
cat > "$STUBS/built-conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor|${CONDUCTOR_HOME-unset}|${CONDUCTOR_DB_PATH-unset}|$*" >> "$STUB_DIR/calls"
case "$*" in
  "repo list")
    if [ -f "$STUB_DIR/bad_migration" ]; then echo "Error: no such table: agent_runs" >&2; exit 1; fi
    sqlite3 "$CONDUCTOR_HOME/conductor.db" "UPDATE _conductor_meta SET value = '91' WHERE key = 'schema_version'" ;;
  "pipeline schema-versions") printf 'conductor\t_conductor_meta\t91\n' ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
cat > "$STUBS/gh" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  "api -X POST repos/acme/runkon/statuses/"*)
    [ ! -f "$STUB_DIR/bad_post" ] || { echo "gh stub: HTTP 403" >&2; exit 1; }
    echo "$4" | sed 's|.*/||' > "$STUB_DIR/posted_sha"
    for a in "$@"; do
      case "$a" in
        state=* | context=* | description=*) printf '%s\n' "${a#*=}" > "$STUB_DIR/posted_${a%%=*}" ;;
      esac
    done ;;
  "api repos/acme/runkon/commits/"*"/statuses?per_page=100")
    sha="${2#repos/acme/runkon/commits/}"
    sha="${sha%%/*}"
    cat "$STUB_DIR/statuses-$sha.json" 2>/dev/null || echo '[]' ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$STUBS/cargo" "$STUBS/built-conductor" "$STUBS/gh"
export STUBS

# new_origin SEED — a bare origin of SEED, with main as its default branch; print its path.
new_origin() {
  local o
  o="$(scratch_dir)/origin.git"
  git init -q --bare "$o" || die "git init --bare failed"
  git -C "$o" symbolic-ref HEAD refs/heads/main
  git -C "$1" remote add origin "$o"
  git -C "$1" push -q origin main 2>/dev/null || die "push failed"
  echo "$o"
}

# library_commits N — a library whose release/0.24.0-alpha has N commits after main; LIB is a clone,
# LIB_SEED pushes to it, and SHAS[1..N] are the commits, oldest first.
library_commits() {
  local o i
  LIB_SEED=$(scratch_repo)
  commit_file "$LIB_SEED" lib.txt 0 "init"
  o=$(new_origin "$LIB_SEED")
  git -C "$LIB_SEED" checkout -q -b release/0.24.0-alpha
  SHAS=("")
  i=1
  while [ "$i" -le "$1" ]; do
    commit_file "$LIB_SEED" lib.txt "$i" "feat: part $i"
    SHAS+=("$(git -C "$LIB_SEED" rev-parse HEAD)")
    i=$((i + 1))
  done
  git -C "$LIB_SEED" push -q origin release/0.24.0-alpha 2>/dev/null || die "push failed"
  LIB=$(scratch_dir)
  git clone -q "$o" "$LIB" 2>/dev/null || die "clone failed"
}

# setup N — the library with N commits, a host whose release branch patches to it, a conductor home
# at schema 90 that stands for the real one, and empty stub state.
setup() {
  local seed o
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  echo "queue::tests::clash" > "$STUB_DIR/test_name"
  library_commits "$1"

  seed=$(scratch_repo)
  commit_file "$seed" a.txt a init
  o=$(new_origin "$seed")
  git -C "$seed" checkout -q -b release/0.42.0
  mkdir -p "$seed/.conductor/scripts"
  cat > "$seed/.conductor/scripts/release-test-smokes.sh" <<'STUB'
#!/usr/bin/env bash
echo "smokes|${CONDUCTOR_HOME-unset}|${CONDUCTOR_DB_PATH-unset}|$SMOKE_CONDUCTOR" >> "$STUB_DIR/calls"
sqlite3 -readonly "$CONDUCTOR_HOME/conductor.db" "SELECT path FROM worktrees" > "$STUB_DIR/smoke_worktree"
sqlite3 -readonly "$CONDUCTOR_HOME/conductor.db" "SELECT status FROM workflow_runs" > "$STUB_DIR/smoke_run"
pwd -P > "$STUB_DIR/smoke_cwd"
[ ! -f "$STUB_DIR/bad_smokes" ] || { echo "release: a smoke failed: review-pr" >&2; exit 1; }
printf '<<<FLOW_OUTPUT>>>\n{"markers": [], "context": "%s"}\n<<<END_FLOW_OUTPUT>>>\n' "$(cat "$STUB_DIR/smokes_line" 2>/dev/null || echo 'Smokes: all pass.')"
STUB
  printf '[workspace]\nmembers = []\n\n[patch.crates-io]\nrunkon-flow = { git = "https://github.com/acme/runkon", branch = "release/0.24.0-alpha" }\n' > "$seed/Cargo.toml"
  commit_file "$seed" Cargo.lock "$(printf '[[package]]\nname = "runkon-flow"\nversion = "0.23.0-alpha"\nsource = "git+https://github.com/acme/runkon?branch=release%%2F0.24.0-alpha#0000000"')" "build: patch"
  git -C "$seed" push -q origin release/0.42.0 2>/dev/null || die "push failed"
  HOST_SEED="$seed"
  WT=$(scratch_dir)
  git clone -q -b release/0.42.0 "$o" "$WT" 2>/dev/null || die "clone failed"
  cd "$WT" || die "cd failed"

  REAL=$(scratch_conductor_home 90)
  sqlite3 "$REAL/conductor.db" "CREATE TABLE worktrees (id TEXT, path TEXT);
    INSERT INTO worktrees VALUES ('w1', '$(pwd -P)');
    CREATE TABLE workflow_runs (id TEXT, status TEXT);
    INSERT INTO workflow_runs VALUES ('run1', 'running');" || die "sqlite3 failed"
  REAL_SUM=$(cksum < "$REAL/conductor.db")
}

integrate() { # [ENV=VAL...]
  run_script paired-integration.sh PATH="$STUBS:$PATH" CONDUCTOR_HOME="$REAL" \
    CONDUCTOR_DB_PATH="$REAL/conductor.db" LIBRARY=runkon LIBRARY_VERSION=0.24.0-alpha \
    LIBRARY_REPO=acme/runkon LIBRARY_PATH="$LIB" HOST_VERSION=0.42.0 WORKFLOW_RUN_ID=01RUNID \
    WORKTREE_ID="" REPO_ID="" REPO_NAME=host DRY_RUN=false CONDUCTOR_DRY_RUN=false PAIRED_BUILD_GB=0 "$@"
}

posted() { cat "$STUB_DIR/posted_$1" 2>/dev/null || echo "(none)"; }
# bad_from KIND I — the library's commits from number I on fail as KIND (bad_test, bad_build).
bad_from() {
  local i="$2"
  while [ "$i" -lt "${#SHAS[@]}" ]; do
    echo "${SHAS[$i]}" >> "$STUB_DIR/$1"
    i=$((i + 1))
  done
}
# passed_before SHA — SHA has a successful status from an earlier run.
passed_before() {
  echo '[{"context": "conductor/paired-integration", "state": "success"}]' > "$STUB_DIR/statuses-$1.json"
}
# SCRATCH_HOME — a regex for the script's scratch home, as a call logs it.
SCRATCH_HOME='/paired-integration\.[A-Za-z0-9]+/home'
# assert_real_untouched — the fixture that stands for the real home is byte for byte the same, the
# test commands got neither CONDUCTOR_HOME nor CONDUCTOR_DB_PATH, and every other cargo, build and
# smoke call got the scratch home and no CONDUCTOR_DB_PATH.
assert_real_untouched() {
  assert_eq "$REAL_SUM" "$(cksum < "$REAL/conductor.db")" "the real database"
  assert_eq "" "$(ls "$REAL" | grep -vxE 'conductor\.db|config\.toml')" "new files in the real home"
  [ -s "$STUB_DIR/calls" ] || fail "no stub was called"
  # `cargo nextest --version` only asks whether nextest is there; it isn't the build.
  local bad
  bad=$(grep -v '|nextest --version$' "$STUB_DIR/calls" \
    | awk -F '|' '
        $1 == "cargo" && $4 ~ /^(test|nextest run) / { if ($2 != "unset" || $3 != "unset") print; next }
        $2 !~ /\/paired-integration\.[A-Za-z0-9]+\/home$/ || $3 != "unset"')
  assert_eq "" "$bad" "calls with the wrong home"
}
# assert_called REGEX LABEL — a stub logged a call that matches.
assert_called() {
  grep -qE -- "$1" "$STUB_DIR/calls" || fail "no call: $2"
}
# assert_scratch_home_calls — the migration, the schema check and the smokes ran, in the scratch home.
assert_scratch_home_calls() {
  assert_called "^conductor\|.*${SCRATCH_HOME}\|unset\|repo list\$" "the migration in the scratch home"
  assert_called "^conductor\|.*${SCRATCH_HOME}\|unset\|pipeline schema-versions\$" "the schema check in the scratch home"
  assert_called "^smokes\|.*${SCRATCH_HOME}\|unset\|" "the smokes in the scratch home"
}
assert_cleaned_up() {
  assert_eq "1" "$(git -C "$WT" worktree list | wc -l | tr -d ' ')" "worktrees left"
  assert_eq "" "$(find "$TMPDIR" -maxdepth 1 -name 'paired-integration.*')" "scratch directories left"
}

case_begin "a pass posts success on the library's head"
setup 3
integrate
assert_exit 0
assert_eq "${SHAS[3]}" "$(posted sha)" "commit"
assert_eq success "$(posted state)" "state"
assert_eq "conductor/paired-integration" "$(posted context)" "status context"
assert_eq "build, clippy, 7 tests, migration and smokes passed (run 01RUNID)" "$(posted description)" "description"
assert_jq ".paired_library_sha == \"${SHAS[3]}\""
assert_context_contains "Smokes: all pass."

case_begin "the integration build only ever sees a copy of the real home"
assert_real_untouched
assert_eq "1" "$(grep -c '^conductor|.*|repo list$' "$STUB_DIR/calls")" "migrations"
assert_eq "$(cat "$STUB_DIR/smoke_cwd")" "$(cat "$STUB_DIR/smoke_worktree")" "the worktree's path in the copy"
assert_eq "cancelled" "$(cat "$STUB_DIR/smoke_run")" "unfinished runs in the copy"
assert_cleaned_up

# No CI runs the host with the unpublished library, so these checks stay on the machine (#4368).
case_begin "a pass ran the full suite: build, clippy, every workspace test, the migration and the smokes"
for runner in cargo-test nextest; do
  setup 1
  [ "$runner" = cargo-test ] || touch "$STUB_DIR/nextest"
  integrate
  assert_exit 0
  tests="test --workspace --no-fail-fast"
  [ "$runner" = cargo-test ] || tests="nextest run --workspace --no-fail-fast"
  assert_eq "cargo build --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo $tests
conductor repo list
conductor pipeline schema-versions
smokes" "$(awk -F '|' '$4 ~ /^(update|nextest --version)/ { next } $1 == "smokes" { print $1; next } { print $1 " " $4 }' "$STUB_DIR/calls")" \
    "what ran with $runner"
done

case_begin "the status goes on the commit before the library's version commit"
setup 2
commit_file "$LIB_SEED" v.txt v "release: 0.24.0-alpha"
git -C "$LIB_SEED" push -q origin release/0.24.0-alpha 2>/dev/null || die "push failed"
integrate
assert_exit 0
assert_eq "${SHAS[2]}" "$(posted sha)" "commit"

case_begin "cargo test failing from one commit on names that commit"
setup 5
bad_from bad_test 3
integrate
assert_exit 1
assert_eq "${SHAS[5]}" "$(posted sha)" "commit"
assert_eq failure "$(posted state)" "state"
assert_eq "1 failing: queue::tests::clash (run 01RUNID)" "$(posted description)" "description"
assert_stderr_contains "FLOW_STOP: paired release: release/0.42.0 fails with runkon 0.24.0-alpha at ${SHAS[5]:0:12}, 1 failing: queue::tests::clash. First failing runkon commit: "
assert_stderr_contains "feat: part 3."
assert_stderr_contains "Either revert the commit in runkon"
[ "$(grep -c -- '--exact queue::tests::clash' "$STUB_DIR/calls")" -eq 5 ] || fail "the search didn't rerun only the failed test"
assert_real_untouched
assert_cleaned_up

case_begin "with nextest, the failing test is named once and rerun by its own name"
setup 2
touch "$STUB_DIR/nextest"
bad_from bad_test 2
integrate
assert_exit 1
assert_eq "1 failing: conductor-core queue::tests::clash (run 01RUNID)" "$(posted description)" "description"
grep -F 'nextest run --workspace --no-fail-fast --no-tests=pass -E test(=queue::tests::clash)' "$STUB_DIR/calls" >/dev/null \
  || fail "no rerun of the failed test alone"
assert_stderr_contains "feat: part 2."

case_begin "cargo test runs without a conductor home, everything else in the scratch home"
setup 2
bad_from bad_test 2
integrate
assert_exit 1
assert_called '^cargo\|unset\|unset\|test --workspace --no-fail-fast$' "the full run without a home"
assert_called '^cargo\|unset\|unset\|test --workspace --no-fail-fast -- --exact ' "the rerun without a home"
assert_scratch_home_calls
assert_real_untouched

case_begin "nextest runs without a conductor home, everything else in the scratch home"
setup 2
touch "$STUB_DIR/nextest"
bad_from bad_test 2
integrate
assert_exit 1
assert_called '^cargo\|unset\|unset\|nextest run --workspace --no-fail-fast$' "the full run without a home"
assert_called '^cargo\|unset\|unset\|nextest run --workspace --no-fail-fast --no-tests=pass -E ' "the rerun without a home"
assert_scratch_home_calls
assert_real_untouched

case_begin "a build failure counts, and ends the checks"
setup 3
bad_from bad_build 2
integrate
assert_exit 1
assert_eq "1 failing: build: error: could not compile conductor-core (run 01RUNID)" "$(posted description)" "description"
assert_stderr_contains "feat: part 2."
grep '|clippy ' "$STUB_DIR/calls" >/dev/null && fail "clippy ran after a failed build"

case_begin "a commit the lock can't move to counts as failing"
setup 4
bad_from bad_test 4
echo "${SHAS[3]}" > "$STUB_DIR/bad_lock"
integrate
assert_exit 1
assert_stderr_contains "feat: part 3."

case_begin "a failed migration and failed smokes are failures"
setup 1
touch "$STUB_DIR/bad_migration"
integrate
assert_exit 1
assert_eq failure "$(posted state)" "state"
assert_stderr_contains "migration: the build can't open a copy of the database: Error: no such table: agent_runs"
setup 1
touch "$STUB_DIR/bad_smokes"
integrate
assert_exit 1
assert_stderr_contains "smokes: release: a smoke failed: review-pr"

case_begin "smokes that did not run are a failure, not a pass"
setup 1
echo '`review-pr` skip (not run: the conductor database is newer than this branch)' > "$STUB_DIR/smokes_line"
integrate
assert_exit 1
assert_eq failure "$(posted state)" "state"

case_begin "a cause older than the ten tested commits is reported as such"
setup 12
bad_from bad_test 1
integrate
assert_exit 1
assert_stderr_contains "All 10 tested runkon commits fail, so the cause is older than "
assert_stderr_contains "feat: part 3."

case_begin "ten failing commits right after the merge base name the oldest"
setup 10
bad_from bad_test 1
integrate
assert_exit 1
assert_stderr_contains "First failing runkon commit: "
assert_stderr_contains "feat: part 1."

case_begin "the search starts after the last commit with a successful status"
setup 5
bad_from bad_test 1
passed_before "${SHAS[2]}"
integrate
assert_exit 1
assert_stderr_contains "First failing runkon commit: "
assert_stderr_contains "feat: part 3."

case_begin "no library commit since the last pass points at the host"
setup 3
bad_from bad_test 1
passed_before "${SHAS[3]}"
integrate
assert_exit 1
assert_eq failure "$(posted state)" "state"
assert_stderr_contains "No runkon commit since ${SHAS[3]:0:12}"
assert_stderr_contains "the cause is in the host"

case_begin "a failure that passes when it runs again is reported as flaky"
setup 3
touch "$STUB_DIR/flaky"
integrate
assert_exit 1
assert_eq failure "$(posted state)" "state"
assert_stderr_contains "so it is flaky"

case_begin "a long test name is shortened to GitHub's 140 characters"
setup 1
printf 'workflow::%s::the_end\n' "$(printf 'a_long_module_name_%.0s' 1 2 3 4 5 6 7 8 9 10)" > "$STUB_DIR/test_name"
bad_from bad_test 1
integrate
assert_exit 1
d=$(posted description)
assert_eq 140 "${#d}" "description length"
case "$d" in "1 failing: ..."*"::the_end (run 01RUNID)") ;; *) fail "description: $d" ;; esac

case_begin "a dry run posts nothing and prints the status"
setup 2
integrate CONDUCTOR_DRY_RUN=true
assert_exit 0
assert_eq "(none)" "$(posted state)" "state"
assert_context_contains "[dry run] would post conductor/paired-integration=success on acme/runkon ${SHAS[2]}"
bad_from bad_test 2
integrate CONDUCTOR_DRY_RUN=true
assert_exit 1
assert_eq "(none)" "$(posted state)" "state"
assert_stderr_contains "[dry run] would post conductor/paired-integration=failure"
integrate DRY_RUN=true
assert_eq "(none)" "$(posted state)" "state"

case_begin "a status that can't be posted fails the step"
setup 1
touch "$STUB_DIR/bad_post"
integrate
assert_exit 1
assert_stderr_contains "could not post conductor/paired-integration=success"

case_begin "a host that doesn't build on the library's branch refuses"
setup 1
commit_file "$HOST_SEED" Cargo.toml "[workspace]" "build: unpatched"
git -C "$HOST_SEED" push -q origin release/0.42.0 2>/dev/null || die "push failed"
integrate
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: release/0.42.0 doesn't build on runkon's release/0.24.0-alpha"

case_begin "a fetch that fails quotes git's error"
setup 1
git remote set-url origin "$WT/no-such-origin"
integrate
assert_exit 1
assert_stderr_contains "could not fetch release/0.42.0 from origin: "
assert_stderr_contains "the repository exists"

case_begin "too little free disk space refuses before the build"
setup 1
integrate PAIRED_BUILD_GB=100000000
assert_exit 1
assert_stderr_contains "not enough free disk space"
[ ! -f "$STUB_DIR/calls" ] || assert_eq "" "$(grep '|build' "$STUB_DIR/calls")" "builds"
assert_cleaned_up

finish

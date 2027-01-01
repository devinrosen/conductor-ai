#!/usr/bin/env bash
# conductor-ai's fillings of the `release` workflow's hooks (#3842): release-check-migration.sh (no
# migration in a patch release, conductor's or a runkon schema raise (#4120), only numbered
# migration files and not fixtures (#4158), and the gate note), release-bump.sh (bump.sh once, skipped when the
# version commit is there, its refusals as a stop, and a dry run that leaves nothing),
# release-version-checks.sh (the release_version tests on the release commit: a pass, each failure
# as a stop before the push that names the test, and what to do next, #4322; first the installed
# conductor reads the commit's settings, and a refusal stops before any test, #4697),
# release-test-smokes.sh (the ticket the smokes use, and each skip's reason, #3966),
# release-test-downstream.sh (a copied home when only a runkon schema is raised, #4110),
# release-test-suite.sh (every check runs, whatever passed before, #4364), the order and conditions
# of the hooks' steps (the suite only with local_suite, the smokes and the migration check always,
# #4368) and release-after-merge.sh (the finish.sh step). release-ci-checks.sh is in
# test-release-ci-checks.sh. Not in the pipeline base, like the scripts.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v cargo >/dev/null 2>&1 || die "cargo is required"

# new_repo [MAIN_QUEUE RELEASE_QUEUE [RELEASE_LOCK]] — a scratch origin with main, and a clone on a
# release branch one commit ahead. Sets ORIGIN and WT; cds into WT. With arguments, main also has
# a Cargo.toml at 0.31.0, a migrations.rs, a Cargo.lock with runkon-queue 0.21.0 and a
# schema-versions.tsv (what the stubs answer for `pipeline schema-versions`) with runkon-queue at
# MAIN_QUEUE; the release branch moves the lock's runkon-queue to RELEASE_LOCK (0.22.0 by
# default) and its schema to RELEASE_QUEUE.
new_repo() {
  local seed
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  seed=$(scratch_repo)
  commit_file "$seed" conductor-base/src/db_base/migrations/098_old.sql "-- old" "init"
  if [ $# -gt 0 ]; then
    commit_file "$seed" Cargo.toml "$(printf '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "0.31.0"')" "chore: workspace"
    commit_file "$seed" conductor-base/src/db_base/migrations.rs "pub const LATEST_SCHEMA_VERSION: u32 = 89;" "feat: migrations"
    commit_file "$seed" Cargo.lock "$(runkon_lock 0.21.0)" "chore: lock"
    commit_file "$seed" schema-versions.tsv "$(schema_tsv "$1")" "chore: schemas"
  fi
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" push -q origin main 2>/dev/null || die "push failed"
  WT=$(scratch_dir)
  git clone -q -b main "$ORIGIN" "$WT" 2>/dev/null || die "clone failed"
  git -C "$WT" config commit.gpgsign false
  git -C "$WT" checkout -q -b release/0.32.0
  commit_file "$WT" src.txt "x" "feat: something"
  if [ $# -gt 0 ]; then
    [ "${3:-0.22.0}" = 0.21.0 ] || commit_file "$WT" Cargo.lock "$(runkon_lock "${3:-0.22.0}")" "chore(deps): runkon"
    commit_file "$WT" schema-versions.tsv "$(schema_tsv "$2")" "chore: schemas"
  fi
  cd "$WT" || die "cd failed"
}

# runkon_lock VERSION — a Cargo.lock holding runkon-queue VERSION from the registry, or, when
# RUNKON_UNPINNED is set, with no source (a path dependency or [patch]).
runkon_lock() {
  if [ -n "${RUNKON_UNPINNED:-}" ]; then
    printf '[[package]]\nname = "runkon-queue"\nversion = "%s"\n' "$1"
    return
  fi
  printf '[[package]]\nname = "runkon-queue"\nversion = "%s"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "sum-%s"\n' "$1" "$1"
}

# schema_tsv QUEUE — `pipeline schema-versions` output with runkon-queue at QUEUE.
schema_tsv() {
  printf 'conductor\t_conductor_meta\t89\nrunkon-queue\trunkon_queue_schema_versions\t%s\n' "$1"
}

# Stubs for release-check-migration.sh, none of which reaches a real conductor or cargo. Each logs
# "<name>|<PWD>|<CARGO_TARGET_DIR>|<args>" to $STUB_LOG.
#   bin/cargo     — `run … pipeline schema-versions` prints the checkout's schema-versions.tsv.
#   bin/conductor — the installed conductor: `--version` reports $STUB_INSTALLED_VERSION built
#                   from $STUB_INSTALLED_SHA (origin/main's commit by default);
#                   `pipeline schema-versions` prints origin/main's schema-versions.tsv.
#   prev          — for PREVIOUS_CONDUCTOR: prints origin/main's schema-versions.tsv, or fails
#                   like a conductor without the command when $STUB_PREV_FAIL is set.
MIG_STUBS=$(scratch_dir)
mkdir -p "$MIG_STUBS/bin"
cat > "$MIG_STUBS/bin/cargo" <<'EOF'
#!/usr/bin/env bash
printf 'cargo|%s|%s|%s\n' "$PWD" "${CARGO_TARGET_DIR:-}" "$*" >> "${STUB_LOG:?}"
case "$*" in
  run*"pipeline schema-versions") cat schema-versions.tsv ;;
  *) echo "cargo stub: unexpected call: $*" >&2; exit 1 ;;
esac
EOF
cat > "$MIG_STUBS/bin/conductor" <<'EOF'
#!/usr/bin/env bash
printf 'conductor|%s|%s|%s\n' "$PWD" "${CARGO_TARGET_DIR:-}" "$*" >> "${STUB_LOG:?}"
case "$*" in
  --version) echo "conductor ${STUB_INSTALLED_VERSION:?} (${STUB_INSTALLED_SHA:-$(git rev-parse --short origin/main)} 2026-01-01T00:00:00Z)" ;;
  "pipeline schema-versions") git show origin/main:schema-versions.tsv ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
EOF
cat > "$MIG_STUBS/prev" <<'EOF'
#!/usr/bin/env bash
printf 'prev|%s|%s|%s\n' "$PWD" "${CARGO_TARGET_DIR:-}" "$*" >> "${STUB_LOG:?}"
if [ -n "${STUB_PREV_FAIL:-}" ]; then
  echo "error: unrecognized subcommand 'schema-versions'" >&2
  exit 2
fi
git show origin/main:schema-versions.tsv
EOF
chmod +x "$MIG_STUBS/bin/cargo" "$MIG_STUBS/bin/conductor" "$MIG_STUBS/prev"

# check_migration VERSION [ENV=VAL...] — release-check-migration.sh with the stubs first on PATH
# and an installed conductor that isn't the previous release; sets STUB_LOG.
check_migration() {
  local v="$1"
  shift
  STUB_LOG="$(scratch_dir)/calls"
  run_script release-check-migration.sh VERSION="$v" DEFAULT_BRANCH=main STUB_LOG="$STUB_LOG" \
    PATH="$MIG_STUBS/bin:$PATH" STUB_INSTALLED_VERSION=0.30.0 "$@"
}

# ---------------------------------------------------------------- release-check-migration.sh

case_begin "release-check-migration: no migration passes with the note"
new_repo
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: a migration in a patch release refuses"
commit_file "$WT" conductor-base/src/db_base/migrations/099_new.sql "-- new" "feat: a migration"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not ready: 0.32.1 is a patch release but adds a migration (099_new.sql)"

case_begin "release-check-migration: a migration in a minor release passes, with the gate note"
run_script release-check-migration.sh VERSION=0.32.0 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: yes (099_new.sql)")'

case_begin "release-check-migration: a changed, not added, migration doesn't count"
new_repo
commit_file "$WT" conductor-base/src/db_base/migrations/098_old.sql "-- edited" "fix: comment"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: moving the migrations folder adds no migration (#4708)"
new_repo
git -C "$WT" checkout -q main
mkdir -p "$WT/conductor-core/src/db_base"
git -C "$WT" mv conductor-base/src/db_base/migrations conductor-core/src/db_base/migrations
git -C "$WT" commit -q -m "refactor: the old folder" && git -C "$WT" push -q origin main 2>/dev/null
git -C "$WT" checkout -q -B release/0.32.0 main
mkdir -p "$WT/conductor-base/src/db_base"
git -C "$WT" mv conductor-core/src/db_base/migrations conductor-base/src/db_base/migrations
git -C "$WT" commit -q -m "refactor: move the migrations"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: a migration added with the move is named alone (#4708)"
commit_file "$WT" conductor-base/src/db_base/migrations/099_new.sql "-- new" "feat: a migration"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 1
assert_stderr_contains "adds a migration (099_new.sql); move the ticket"

case_begin "release-check-migration: an empty migrations folder stops the release (#4708)"
new_repo
mkdir -p "$WT/elsewhere"
git -C "$WT" mv conductor-base/src/db_base/migrations elsewhere/migrations
git -C "$WT" commit -q -m "refactor: move the migrations again"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 1
assert_stderr_contains "no migrations in conductor-base/src/db_base/migrations: when they moved, change MIGRATIONS_DIR"

case_begin "release-check-migration: a fixture alone isn't a migration (#4158)"
new_repo
commit_file "$WT" conductor-base/src/db_base/migrations/fixtures/v0_31_0.sql "-- 0.31.0 db" "test: a fixture"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: a migration and a fixture name only the migration (#4158)"
commit_file "$WT" conductor-base/src/db_base/migrations/099_new.sql "-- new" "feat: a migration"
run_script release-check-migration.sh VERSION=0.32.0 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: yes (099_new.sql); upgrade every installed binary together."'

case_begin "release-check-migration: a patch release with a migration and a fixture names only the migration (#4158)"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 1
assert_stderr_contains "adds a migration (099_new.sql); move the ticket"

case_begin "release-check-migration: a file not named like a migration doesn't count (#4158)"
new_repo
commit_file "$WT" conductor-base/src/db_base/migrations/README.md "notes" "docs: migrations readme"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: a runkon schema raise in a patch release refuses and names it"
new_repo 7 8
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev"
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not ready: 0.32.1 is a patch release but adds a migration (runkon-queue schema 7 to 8)"

case_begin "release-check-migration: a runkon schema raise in a minor release is named in the gate note"
check_migration 0.32.0 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev"
assert_exit 0
assert_jq '.release_gate_note == "Migration: yes (runkon-queue schema 7 to 8); upgrade every installed binary together."'

case_begin "release-check-migration: unchanged runkon lock entries say no and run nothing"
new_repo 7 8 0.21.0
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev"
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'
[ ! -e "$STUB_LOG" ] || fail "something was run: $(cat "$STUB_LOG")"

case_begin "release-check-migration: changed runkon lock entries with equal schemas say no"
new_repo 7 7
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev"
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: an unreadable previous version says unknown with the reason, not no"
new_repo 7 8
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev" STUB_PREV_FAIL=1
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: unknown (could not read the runkon schema versions of 0.31.0: ")'
assert_jq '.release_gate_note | contains("exited 2: error: unrecognized subcommand")'

case_begin "release-check-migration: a conductor migration in a patch release refuses with runkon unknown"
commit_file "$WT" conductor-base/src/db_base/migrations/099_new.sql "-- new" "feat: a migration"
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev" STUB_PREV_FAIL=1
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not ready: 0.32.1 is a patch release but adds a migration (099_new.sql)"

case_begin "release-check-migration: a conductor migration with runkon unknown in a minor release says both"
check_migration 0.32.0 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev" STUB_PREV_FAIL=1
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: yes (099_new.sql); runkon schemas unknown (could not read")'

case_begin "release-check-migration: a conductor migration and a runkon raise are both named"
check_migration 0.32.0 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev"
assert_exit 0
assert_jq '.release_gate_note == "Migration: yes (099_new.sql; runkon-queue schema 7 to 8); upgrade every installed binary together."'

case_begin "release-check-migration: the installed conductor is asked when it is the previous release"
new_repo 7 8
check_migration 0.32.0 STUB_INSTALLED_VERSION=0.31.0
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: yes (runkon-queue schema 7 to 8)")'
grep -q '^conductor|.*|pipeline schema-versions$' "$STUB_LOG" || fail "the installed conductor wasn't asked: $(cat "$STUB_LOG")"
assert_eq "1" "$(grep -c '^cargo|' "$STUB_LOG")" "cargo calls (the release build only)"

case_begin "release-check-migration: another installed version builds the previous release in a temp worktree"
new_repo 7 8
home=$(scratch_dir)
fake_home=$(scratch_dir)
check_migration 0.32.0 CONDUCTOR_HOME="$home" HOME="$fake_home" CONDUCTOR_DB_PATH=
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: yes (runkon-queue schema 7 to 8)")'
if grep '^conductor|' "$STUB_LOG" | grep -v '|--version$' >/dev/null; then
  fail "the installed conductor of another version was asked for its schemas: $(cat "$STUB_LOG")"
fi
prev_call=$(grep '^cargo|.*/prev|' "$STUB_LOG" || true)
[ -n "$prev_call" ] || fail "the previous release wasn't built in a temp worktree: $(cat "$STUB_LOG")"
[ -n "$(printf '%s' "$prev_call" | cut -d'|' -f3)" ] || fail "the previous release's build had no target dir of its own: $prev_call"
assert_eq "1" "$(git worktree list | wc -l | tr -d ' ')" "worktrees after the run"
[ -z "$(find "$TEST_TMP" -maxdepth 1 -name 'release-prev.*')" ] || fail "the temp dir of the previous build was left behind"
[ -z "$(find "$home" "$fake_home" -name conductor.db)" ] || fail "a conductor database was created"

case_begin "release-check-migration: an installed build of the previous version from another commit isn't asked"
new_repo 7 8
check_migration 0.32.1 STUB_INSTALLED_VERSION=0.31.0 STUB_INSTALLED_SHA="$(git rev-parse --short HEAD)"
assert_exit 1
assert_stderr_contains "adds a migration (runkon-queue schema 7 to 8)"
if grep '^conductor|' "$STUB_LOG" | grep -v '|--version$' >/dev/null; then
  fail "a build of another commit was asked for its schemas: $(cat "$STUB_LOG")"
fi
grep -q '^cargo|.*/prev|' "$STUB_LOG" || fail "the previous release wasn't built: $(cat "$STUB_LOG")"

case_begin "release-check-migration: the installed build of the previous release's tag is asked"
new_repo 7 8
git tag v0.31.0 origin/main~1
check_migration 0.32.0 STUB_INSTALLED_VERSION=0.31.0 STUB_INSTALLED_SHA="$(git rev-parse --short v0.31.0)"
assert_exit 0
grep -q '^conductor|.*|pipeline schema-versions$' "$STUB_LOG" || fail "the installed conductor wasn't asked: $(cat "$STUB_LOG")"

case_begin "release-check-migration: unpinned runkon lock entries compare schemas though the entries match"
RUNKON_UNPINNED=1 new_repo 7 8 0.21.0
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev"
assert_exit 1
assert_stderr_contains "adds a migration (runkon-queue schema 7 to 8)"

case_begin "release-check-migration: an unreadable release build says unknown with the reason"
new_repo 7 8
check_migration 0.32.1 PREVIOUS_CONDUCTOR="$MIG_STUBS/prev" SMOKE_CONDUCTOR=false
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: unknown (could not read the runkon schema versions of the release build: ")'

case_begin "release-check-migration: a failed checkout of the previous release says unknown with git's first line"
new_repo 7 8
d=$(scratch_dir)
cat > "$d/git" <<EOF
#!/usr/bin/env bash
if [ "\$1 \$2" = "worktree add" ]; then
  printf 'fatal: first line\nsecond line\n' >&2
  exit 128
fi
exec "$(command -v git)" "\$@"
EOF
chmod +x "$d/git"
check_migration 0.32.1 PATH="$d:$MIG_STUBS/bin:$PATH"
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: unknown (could not check out origin/main to build the previous release (0.31.0): fatal: first line); ")'

case_begin "release-check-migration: a dry run builds nothing and says unknown"
new_repo 7 8
check_migration 0.32.1 DRY_RUN=true
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: unknown (dry run: ")'
if grep -q '^cargo|' "$STUB_LOG" 2>/dev/null; then fail "cargo ran in a dry run: $(cat "$STUB_LOG")"; fi

# ---------------------------------------------------------------- release-bump.sh

# A stub bump.sh: logs its arguments, edits Cargo.toml and commits `release: X` unless
# --no-commit; bump_refuse makes it refuse like the real one.
write_bump() { # REPO
  mkdir -p "$1/scripts/release"
  cat > "$1/scripts/release/bump.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "${BUMP_LOG:?}"
if [ -f "${BUMP_LOG}.refuse" ]; then
  echo "error: pipeline/base.toml asks for min_conductor 0.32.0 with this release" >&2
  exit 1
fi
commit=1; v=""
for a in "$@"; do case $a in --no-commit) commit=0 ;; *) v=$a ;; esac; done
for f in Cargo.toml Cargo.lock plugin/.claude-plugin/plugin.json pipeline/base.toml; do echo "version $v" > "$f"; done
if [ "$commit" -eq 1 ]; then
  git add Cargo.toml Cargo.lock plugin/.claude-plugin/plugin.json pipeline/base.toml
  git commit -q -m "release: $v"
fi
EOF
  chmod +x "$1/scripts/release/bump.sh"
  for f in Cargo.toml Cargo.lock plugin/.claude-plugin/plugin.json pipeline/base.toml; do
    mkdir -p "$(dirname "$1/$f")"
    echo "version old" > "$1/$f"
  done
  git -C "$1" add -A
  git -C "$1" commit -q -m "chore: files"
}

case_begin "release-bump: makes the version commit once"
new_repo
write_bump "$WT"
BUMP_LOG=$(scratch_dir)/bump.log
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=false BUMP_LOG="$BUMP_LOG"
assert_exit 0
assert_eq "release: 0.32.0" "$(git log -1 --format=%s)" "HEAD subject"
assert_eq "0.32.0" "$(cat "$BUMP_LOG")" "bump.sh args"
count=$(git rev-list --count HEAD)
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=false BUMP_LOG="$BUMP_LOG"
assert_exit 0
assert_context_contains "already HEAD"
assert_eq "$count" "$(git rev-list --count HEAD)" "commits after a second run"
assert_eq "1" "$(wc -l < "$BUMP_LOG" | tr -d ' ')" "bump.sh runs"

case_begin "release-bump: a bump.sh refusal stops the run with its reason"
new_repo
write_bump "$WT"
BUMP_LOG=$(scratch_dir)/bump.log
touch "$BUMP_LOG.refuse"
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=false BUMP_LOG="$BUMP_LOG"
assert_exit 1
assert_stderr_contains "FLOW_STOP: release: scripts/release/bump.sh 0.32.0 refused: error: pipeline/base.toml asks for min_conductor"

# The real bump.sh, since the stop reason depends on it keeping every entry on one `error:` line.
case_begin "release-bump: unpublished crates stop the run, with every entry in the stop reason"
new_repo
mkdir -p scripts/release .conductor/scripts a/src plugin/.claude-plugin pipeline .cargo
cp "$REPO_ROOT/scripts/release/bump.sh" scripts/release/bump.sh
# bump.sh sources the version lib from the checkout it sits in.
cp "$REPO_ROOT/.conductor/scripts/lib-version.sh" .conductor/scripts/lib-version.sh
GIT_URL=https://example.invalid/runkon
printf '[workspace]\nmembers = ["a"]\nresolver = "2"\n\n[workspace.package]\nversion = "0.31.0"\n\n[patch.crates-io]\np1 = { git = "%s" }\n' "$GIT_URL" > Cargo.toml
printf '[patch.crates-io]\np2 = { git = "%s" }\n' "$GIT_URL" > .cargo/config.toml
printf '[package]\nname = "a"\nversion.workspace = true\nedition = "2021"\n\n[dependencies]\nd1 = { git = "%s", branch = "next" }\nd2 = { git = "%s" }\n' \
  "$GIT_URL" "$GIT_URL" > a/Cargo.toml
: > a/src/lib.rs
: > Cargo.lock
printf '{\n  "version": "0.31.0"\n}\n' > plugin/.claude-plugin/plugin.json
printf 'version = "0.31.0"\n' > pipeline/base.toml
git add -A
git commit -q -m "chore: a workspace with unpublished crates"
head_before=$(git rev-parse HEAD)
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=false
assert_exit 1
stop=$(printf '%s\n' "$STDERR" | tail -n 1)
case "$stop" in
  "FLOW_STOP: release: scripts/release/bump.sh 0.32.0 refused: error: a release must build from published crates"*) ;;
  *) fail "the last stderr line is not the stop reason: $stop" ;;
esac
for entry in "[patch.crates-io] p1 in Cargo.toml" "[patch.crates-io] p2 in .cargo/config.toml" \
  "d1 (git $GIT_URL, branch next) in a/Cargo.toml" \
  "d2 (git $GIT_URL, no tag or rev, so its default branch) in a/Cargo.toml" \
  "Move onto published crates first"; do
  case "$stop" in *"$entry"*) ;; *) fail "the stop reason does not contain [$entry]: $stop" ;; esac
done
assert_eq "$head_before" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "worktree"

case_begin "release-bump: a dry run runs --no-commit and leaves the files as they were"
new_repo
write_bump "$WT"
BUMP_LOG=$(scratch_dir)/bump.log
head_before=$(git rev-parse HEAD)
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=true BUMP_LOG="$BUMP_LOG"
assert_exit 0
assert_eq "--no-commit 0.32.0" "$(cat "$BUMP_LOG")" "bump.sh args"
assert_eq "$head_before" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain --untracked-files=no)" "worktree"

case_begin "release-bump: a dry run whose restore fails exits 1 and doesn't claim the files were restored"
new_repo
write_bump "$WT"
git -C "$WT" rm -q --cached pipeline/base.toml
git -C "$WT" commit -q -m "chore: untrack base.toml"
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=true BUMP_LOG="$BUMP_LOG"
assert_exit 1
assert_stderr_contains "release: could not restore the version files"

case_begin "release-bump: a version that isn't X.Y.Z fails"
run_script release-bump.sh VERSION=0.32 DRY_RUN=false BUMP_LOG="$BUMP_LOG"
assert_exit 1

# ---------------------------------------------------------------- release-version-checks.sh

# A stub cargo: logs its arguments, prints $STUB_OUT and exits $STUB_RC. `nextest --version`
# succeeds unless $STUB_NO_NEXTEST is set, and isn't logged.
VC_STUBS=$(scratch_dir)
cat > "$VC_STUBS/cargo" <<'EOF'
#!/usr/bin/env bash
if [ "$*" = "nextest --version" ]; then
  [ -z "${STUB_NO_NEXTEST:-}" ]
  exit $?
fi
printf '%s\n' "$*" >> "${STUB_LOG:?}"
cat "${STUB_OUT:?}"
exit "${STUB_RC:-0}"
EOF
chmod +x "$VC_STUBS/cargo"
# A stub installed conductor: logs its arguments to $STUB_CONDUCTOR_LOG; `--version` reports
# 0.31.0, and `workflow validate --path . release` prints $STUB_VALIDATE_OUT and exits
# $STUB_VALIDATE_RC (0 by default).
cat > "$VC_STUBS/conductor" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${STUB_CONDUCTOR_LOG:?}"
case "$*" in
  --version) echo "conductor 0.31.0 (abc1234 2026-01-01T00:00:00Z)" ;;
  "workflow validate --path . release")
    printf '%s\n' "${STUB_VALIDATE_OUT:-release: valid}"
    exit "${STUB_VALIDATE_RC:-0}" ;;
  *) echo "stub conductor: unexpected arguments: $*" >&2; exit 2 ;;
esac
EOF
chmod +x "$VC_STUBS/conductor"

# version_repo — new_repo with the release branch pushed, then the version commit, unpushed.
version_repo() {
  new_repo
  git push -q origin HEAD:release/0.32.0 2>/dev/null || die "push failed"
  commit_file "$WT" Cargo.toml "version 0.32.0" "release: 0.32.0"
}

# version_checks OUTPUT [ENV=VAL...] — release-version-checks.sh with a cargo that prints OUTPUT;
# sets STUB_LOG (cargo's calls), STUB_CONDUCTOR_LOG (conductor's) and STOP to the last stderr line.
version_checks() {
  local d
  d=$(scratch_dir)
  printf '%s\n' "$1" > "$d/out"
  shift
  STUB_LOG="$d/calls"
  : > "$STUB_LOG"
  STUB_CONDUCTOR_LOG="$d/conductor-calls"
  : > "$STUB_CONDUCTOR_LOG"
  run_script release-version-checks.sh VERSION=0.32.0 RELEASE_BRANCH=release/0.32.0 DRY_RUN=false \
    PATH="$VC_STUBS:$PATH" STUB_LOG="$STUB_LOG" STUB_CONDUCTOR_LOG="$STUB_CONDUCTOR_LOG" \
    STUB_OUT="$d/out" "$@"
  STOP=$(printf '%s\n' "$STDERR" | tail -n 1)
}

assert_stop_contains() {
  case "$STOP" in
    "FLOW_STOP: "*"$1"*) ;;
    *) fail "the last stderr line is not a stop with [$1]: $STOP" ;;
  esac
}

HELP_TEST=cli_docs::tests::release_version::version_is_not_in_the_files
PLUGIN_TEST=release_version::plugin_manifest_version_matches_workspace
NEXTEST_PASS="    Starting 6 tests across 12 binaries (6712 tests skipped)
        PASS [   0.012s] (1/6) conductor-cli $HELP_TEST
     Summary [   0.310s] 6 tests run: 6 passed, 6712 skipped"
# nextest prints a failure as it happens and again under its summary.
NEXTEST_FAIL="        FAIL [   0.012s] (1/6) conductor-cli $HELP_TEST
  stderr ───
    docs/cli/queue.md contains the version 0.32.0
     TIMEOUT [ 300.012s] (2/6) conductor-cli::plugin_tests $PLUGIN_TEST
     Summary [   0.310s] 6 tests run: 4 passed, 1 failed, 1 timed out, 6712 skipped
        FAIL [   0.012s] (1/6) conductor-cli $HELP_TEST
     TIMEOUT [ 300.012s] (2/6) conductor-cli::plugin_tests $PLUGIN_TEST
error: test run failed"

case_begin "release-version-checks: a pass with nextest reports the number of tests"
version_repo
version_checks "$NEXTEST_PASS"
assert_exit 0
assert_context_contains "6 version tests passed at 0.32.0"
assert_eq "nextest run --workspace --no-fail-fast release_version::" "$(cat "$STUB_LOG")" "cargo args"

SETTINGS_REFUSAL="error: .conductor/pipeline.toml: unknown field \`fixes\` in [queue.agent]
  expected one of \`fix_limit\`, \`model\`"

case_begin "release-version-checks: a conductor that refuses the release commit's settings stops the run, runs no test and pushes nothing"
version_repo
origin_before=$(git -C "$ORIGIN" rev-parse release/0.32.0)
version_checks "$NEXTEST_PASS" STUB_VALIDATE_RC=1 STUB_VALIDATE_OUT="$SETTINGS_REFUSAL"
assert_exit 1
assert_stop_contains "release not pushed: the installed conductor 0.31.0 (abc1234 2026-01-01T00:00:00Z) can't read the release commit's settings:"
assert_stop_contains "unknown field \`fixes\` in [queue.agent] expected one of \`fix_limit\`, \`model\`;"
assert_stop_contains 'let the rename wait for the next release: see the setting that gets its new name with the release, under "Release commit" in docs/releasing.md'
assert_stderr_contains "$SETTINGS_REFUSAL"
assert_eq "" "$(cat "$STUB_LOG")" "cargo calls"
grep -qx 'workflow validate --path . release' "$STUB_CONDUCTOR_LOG" \
  || fail "the installed conductor wasn't asked to read the settings: $(cat "$STUB_CONDUCTOR_LOG")"
assert_eq "$origin_before" "$(git -C "$ORIGIN" rev-parse release/0.32.0)" "origin's release branch"

case_begin "release-version-checks: a conductor that reads them goes on to the version tests"
version_repo
version_checks "$NEXTEST_PASS"
assert_exit 0
assert_context_contains "6 version tests passed at 0.32.0"
grep -qx 'workflow validate --path . release' "$STUB_CONDUCTOR_LOG" \
  || fail "the installed conductor wasn't asked to read the settings: $(cat "$STUB_CONDUCTOR_LOG")"
assert_eq "nextest run --workspace --no-fail-fast release_version::" "$(cat "$STUB_LOG")" "cargo args"

case_begin "release-version-checks: a failure with nextest stops the run, names each test once and pushes nothing"
version_repo
origin_before=$(git -C "$ORIGIN" rev-parse release/0.32.0)
version_checks "$NEXTEST_FAIL" STUB_RC=100
assert_exit 1
assert_stop_contains "release not pushed: version check failed at 0.32.0: $HELP_TEST, $PLUGIN_TEST;"
assert_stop_contains '"When a version check fails" in docs/releasing.md'
assert_eq "$origin_before" "$(git -C "$ORIGIN" rev-parse release/0.32.0)" "origin's release branch"

case_begin "release-version-checks: without nextest, cargo test runs the same tests"
version_repo
version_checks "running 2 tests
test $HELP_TEST ... ok
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 900 filtered out; finished in 0.10s
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.00s
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out; finished in 0.00s" STUB_NO_NEXTEST=1
assert_exit 0
assert_context_contains "3 version tests passed at 0.32.0"
assert_eq "test --workspace --lib --bins --tests --no-fail-fast release_version::" "$(cat "$STUB_LOG")" "cargo args"
version_checks "running 2 tests
test $HELP_TEST ... FAILED
test cli_docs::tests::release_version::other ... ok
test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 900 filtered out; finished in 0.10s" \
  STUB_NO_NEXTEST=1 STUB_RC=101
assert_exit 1
assert_stop_contains "version check failed at 0.32.0: $HELP_TEST;"

case_begin "release-version-checks: a build error stops the run and names the log"
version_repo
version_checks "error[E0425]: cannot find value \`x\` in this scope" STUB_RC=101
assert_exit 1
assert_stop_contains "the version checks did not build or run at 0.32.0"
assert_stop_contains "release-version-checks.log"

case_begin "release-version-checks: a filter that matches no test stops the run"
version_repo
version_checks "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 900 filtered out; finished in 0.00s" \
  STUB_NO_NEXTEST=1
assert_exit 1
assert_stop_contains "no test in a release_version module ran"
version_checks "error: no tests to run" STUB_RC=4
assert_exit 1
assert_stop_contains "no test in a release_version module ran"

case_begin "release-version-checks: a release commit that is already there is checked too"
version_repo
git push -q origin HEAD:release/0.32.0 2>/dev/null || die "push failed"
BUMP_LOG=$(scratch_dir)/bump.log
run_script release-bump.sh VERSION=0.32.0 DRY_RUN=false BUMP_LOG="$BUMP_LOG"
assert_exit 0
assert_context_contains "already HEAD"
version_checks "$NEXTEST_PASS"
assert_exit 0
assert_context_contains "6 version tests passed"
# On origin already, so dropping it takes the force-push docs/releasing.md describes.
version_checks "$NEXTEST_FAIL" STUB_RC=100
assert_exit 1
assert_stop_contains "$HELP_TEST"
assert_stop_contains '"A change that must land after the release commit" in docs/releasing.md'
# A refusal of the settings, too.
version_checks "$NEXTEST_PASS" STUB_VALIDATE_RC=1 STUB_VALIDATE_OUT="$SETTINGS_REFUSAL"
assert_exit 1
assert_stop_contains "can't read the release commit's settings"
assert_stop_contains '"A change that must land after the release commit" in docs/releasing.md'
assert_eq "" "$(cat "$STUB_LOG")" "cargo calls"

case_begin "release-version-checks: without the release commit it stops and names the step to resume from"
new_repo
version_checks "$NEXTEST_PASS"
assert_exit 1
assert_stop_contains "--from-step workflow:hook-release-test"
assert_eq "" "$(cat "$STUB_LOG")" "cargo calls"

case_begin "release-version-checks: a dry run runs nothing"
new_repo
version_checks "$NEXTEST_PASS" DRY_RUN=true
assert_exit 0
assert_context_contains "[dry run]"
assert_eq "" "$(cat "$STUB_LOG")" "cargo calls"
assert_eq "" "$(cat "$STUB_CONDUCTOR_LOG")" "conductor calls"

case_begin "release-version-checks: a version that isn't X.Y.Z fails"
version_checks "$NEXTEST_PASS" VERSION=0.32
assert_exit 1
assert_eq "" "$(cat "$STUB_LOG")" "cargo calls"

case_begin "hook-release-version runs the version checks after the version commit"
assert_eq "release-bump release-version-checks" \
  "$(sed -n -E 's/^  script ([a-z-]+) \{$/\1/p' "$REPO_ROOT/.conductor/workflows/hook-release-version.wf" | tr '\n' ' ' | sed 's/ $//')" \
  "script steps"

# ---------------------------------------------------------------- release-test-smokes.sh

REPO_A=01KR00ESZ5ZXM4GY2SABMQ4WKV
REPO_B=01KR00ESZ5ZXM4GY2SABMQ4WKW
T7=01MA0000000000000000000007
T20=01MA0000000000000000000020
T3=01MA0000000000000000000003
TB1=01MA00000000000000000000B1
# A stub smoke-workflows.sh: records SMOKE_INPUTS, and answers like the real one would. ticket-to-pr
# and quick-fix-pr pass with a ticket_id input and skip without; resolve-base-conflict always skips.
SMOKE_STUB=$(scratch_dir)
cat > "$SMOKE_STUB/smoke.sh" <<'EOF2'
#!/usr/bin/env bash
cat > /dev/null
printf '%s' "${SMOKE_INPUTS-unset}" > "${SMOKE_STUB_LOG:?}"
case "${SMOKE_INPUTS:-}" in
  *ticket_id=*) t='{"workflow":"ticket-to-pr","reason":"changed","status":"pass","run_id":"01RUNTTP","detail":"stopped at agent step plan"},{"workflow":"quick-fix-pr","reason":"changed","status":"pass","run_id":"01RUNQFP","detail":"x"}' ;;
  *) t='{"workflow":"ticket-to-pr","reason":"changed","status":"skip","run_id":"","detail":"no value for required input ticket_id"},{"workflow":"quick-fix-pr","reason":"changed","status":"skip","run_id":"","detail":"no value for required input ticket_id"}' ;;
esac
echo "{\"smokes\":[$t,{\"workflow\":\"review-pr\",\"reason\":\"changed\",\"status\":\"pass\",\"run_id\":\"01RUNREV\",\"detail\":\"x\"},{\"workflow\":\"resolve-base-conflict\",\"reason\":\"calls x\",\"status\":\"skip\",\"run_id\":\"\",\"detail\":\"no value for required input head_sha, pr_number, base_branch, conflict_files\"}]}"
EOF2
# new_db — a scratch database with repos and tickets tables; prints its path.
new_db() {
  local db
  db="$(scratch_dir)/conductor.db"
  sqlite3 "$db" "CREATE TABLE repos (id TEXT, slug TEXT); CREATE TABLE tickets (id TEXT, repo_id TEXT, source_id TEXT, state TEXT);
    INSERT INTO repos VALUES ('$REPO_A', 'conductor-ai'), ('$REPO_B', 'other');" || die "sqlite3 failed"
  echo "$db"
}
smokes() { # [ENV=VAL...]
  SMOKE_LOG="$SMOKE_STUB/inputs"
  rm -f "$SMOKE_LOG"
  run_script release-test-smokes.sh DRY_RUN=false RELEASE_SMOKE_SCRIPT="$SMOKE_STUB/smoke.sh" SMOKE_STUB_LOG="$SMOKE_LOG" \
    REPO_NAME=conductor-ai "$@"
}

case_begin "release-test-smokes: no linked ticket smokes with the oldest open synced issue"
DB=$(new_db)
sqlite3 "$DB" "INSERT INTO tickets VALUES ('$T20', '$REPO_A', '20', 'open'), ('$T7', '$REPO_A', '7', 'open'),
  ('$T3', '$REPO_A', '3', 'closed'), ('$TB1', '$REPO_B', '1', 'open');"
smokes CONDUCTOR_DB_PATH="$DB" TICKET_ID= REPO_ID="$REPO_A"
assert_exit 0
assert_eq "ticket_id=$T7" "$(cat "$SMOKE_LOG")" "SMOKE_INPUTS"
assert_context_contains '`ticket-to-pr` pass 01RUNTTP'
assert_context_contains '`quick-fix-pr` pass 01RUNQFP'
assert_context_contains "Ticket smokes used #7, the oldest open synced issue."
assert_context_contains '`resolve-base-conflict` skip (no value for required input head_sha, pr_number, base_branch, conflict_files)'

case_begin "release-test-smokes: an empty REPO_ID falls back to the repo's slug"
smokes CONDUCTOR_DB_PATH="$DB" TICKET_ID= REPO_ID=
assert_exit 0
assert_eq "ticket_id=$T7" "$(cat "$SMOKE_LOG")" "SMOKE_INPUTS"

case_begin "release-test-smokes: no open synced issue passes nothing and the skip says so"
DB=$(new_db)
sqlite3 "$DB" "INSERT INTO tickets VALUES ('$T3', '$REPO_A', '3', 'closed'), ('$TB1', '$REPO_B', '1', 'open');"
smokes CONDUCTOR_DB_PATH="$DB" TICKET_ID= REPO_ID="$REPO_A"
assert_exit 0
assert_eq "unset" "$(cat "$SMOKE_LOG")" "SMOKE_INPUTS"
assert_context_contains '`ticket-to-pr` skip (no value for required input ticket_id: conductor-ai has no open synced issue to smoke with)'
assert_context_contains '`quick-fix-pr` skip (no value for required input ticket_id: conductor-ai has no open synced issue to smoke with)'
assert_context_contains '`resolve-base-conflict` skip (no value for required input head_sha, pr_number, base_branch, conflict_files)'
ctx=$(flow_output | jq -r '.context')
case "$ctx" in *"Ticket smokes used"*) fail "a ticket was named: $ctx" ;; esac

case_begin "release-test-smokes: a database that can't be read says so in the skip"
smokes CONDUCTOR_DB_PATH="$(scratch_dir)/missing.db" TICKET_ID= REPO_ID="$REPO_A"
assert_exit 0
assert_eq "unset" "$(cat "$SMOKE_LOG")" "SMOKE_INPUTS"
assert_context_contains '`ticket-to-pr` skip (no value for required input ticket_id: no conductor database at'

case_begin "release-test-smokes: a linked ticket passes nothing and doesn't read the database"
smokes CONDUCTOR_DB_PATH="$(scratch_dir)/missing.db" TICKET_ID="$T20" REPO_ID="$REPO_A"
assert_exit 0
assert_eq "unset" "$(cat "$SMOKE_LOG")" "SMOKE_INPUTS"
ctx=$(flow_output | jq -r '.context')
case "$ctx" in *"no conductor database"*|*"Ticket smokes used"*) fail "the database was read: $ctx" ;; esac
assert_context_contains '`ticket-to-pr` skip (no value for required input ticket_id)'

case_begin "release-test-smokes: a dry run runs nothing"
smokes DRY_RUN=true CONDUCTOR_DB_PATH="$DB" TICKET_ID= REPO_ID="$REPO_A"
assert_exit 0
assert_context_contains "[dry run] the smokes did not run."
[ ! -e "$SMOKE_LOG" ] || fail "the smokes ran in a dry run"

# ---------------------------------------------------------------- release-test-downstream.sh

case_begin "release-test-downstream: a branch that raises only runkon-queue's schema smokes on a copy"
d=$(scratch_dir)
mkdir -p "$d/bin" "$d/target/debug"
printf '#!/usr/bin/env bash\n' > "$d/target/debug/conductor"
chmod +x "$d/target/debug/conductor"
write_schema_versions_stub "$d/versions"
cat > "$d/bin/cargo" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  build*) ;;
  metadata*) jq -n --arg t "$DOWNSTREAM_STUB/target" '{target_directory: $t}' ;;
  run*"pipeline schema-versions") exec "$DOWNSTREAM_STUB/versions" ;;
  *) echo "cargo stub: unexpected call: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$d/bin/cargo"
wt=$(scratch_dir)
mkdir -p "$wt/conductor-base/src/db_base" "$wt/scripts/release"
echo 'pub const LATEST_SCHEMA_VERSION: u32 = 89;' > "$wt/conductor-base/src/db_base/migrations.rs"
cat > "$wt/scripts/release/smoke-downstream.sh" <<'EOF'
#!/usr/bin/env bash
echo "$CONDUCTOR_HOME|$(sqlite3 -readonly "$CONDUCTOR_HOME/conductor.db" "SELECT v FROM marker")" > "$DOWNSTREAM_STUB/env"
echo "1 repo passed"
EOF
cd "$wt" || die "cd failed"
home=$(scratch_conductor_home 89 7 3)
before=$(cksum < "$home/conductor.db")
run_script release-test-downstream.sh DRY_RUN=false DOWNSTREAM_STUB="$d" CONDUCTOR_HOME="$home" \
  STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3 PATH="$d/bin:$PATH"
assert_exit 0
assert_context_contains "runkon-queue schema 7 to 8"
assert_eq "real-data" "$(cut -d'|' -f2 < "$d/env")" "the copy holds the real data"
[ "$(cut -d'|' -f1 < "$d/env")" != "$home" ] || fail "the downstream smokes ran on the real home"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "real database bytes"

# ---------------------------------------------------------------- release-test-suite.sh

# A release skips nothing on the strength of an earlier result (#4364): with a verified record and
# a green CI report for this very commit at hand, every command still runs and gh is never asked.
case_begin "release-test-suite: runs every check although verify and CI passed this commit (#4364)"
d=$(scratch_repo)
mkdir -p "$d/bin" "$d/.conductor/tests"
cat > "$d/bin/cargo" <<'EOS'
#!/usr/bin/env bash
echo "cargo $*" >> "$SUITE_LOG"
EOS
cat > "$d/bin/gh" <<'EOS'
#!/usr/bin/env bash
echo "gh $*" >> "$SUITE_LOG"
case "$*" in
  *check-runs*) printf '{"check_runs":[{"name":"Test","head_sha":"%s","status":"completed","conclusion":"success"}]}\n' "$SUITE_HEAD" ;;
  *) jq -n --arg s "$SUITE_HEAD" '{headRefOid: $s, isCrossRepository: false, body: "## Verification\n\n<!-- conductor:verified-sha \($s) -->\n<!-- conductor:verified-passed [\"cargo test --workspace\"] -->"}' ;;
esac
EOS
cat > "$d/.conductor/tests/run.sh" <<'EOS'
#!/usr/bin/env bash
echo "run.sh PIPELINE_BASE_FULL=${PIPELINE_BASE_FULL:-}" >> "$SUITE_LOG"
echo "PASS  test-one.sh"
EOS
chmod +x "$d/bin/cargo" "$d/bin/gh" "$d/.conductor/tests/run.sh"
commit_file "$d" src.txt "x" "feat: something"
cd "$d" || die "cd failed"
suite_log="$TEST_TMP/suite.log"
: > "$suite_log"
run_script release-test-suite.sh DRY_RUN=false SUITE_LOG="$suite_log" SUITE_HEAD="$(git rev-parse HEAD)" \
  HEAD_SHA="$(git rev-parse HEAD)" PR_NUMBER=7 PATH="$d/bin:$PATH"
assert_exit 0
assert_eq "cargo build --workspace
cargo nextest run --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
run.sh PIPELINE_BASE_FULL=1" "$(grep -v '^cargo nextest --version$' "$suite_log")" "the commands that ran"

# After the push, hook-release-ci reads what CI ran on the release commit (#4368).
case_begin "no release step before the push takes a check's result from verify or CI (#4364)"
for wf in "$REPO_ROOT"/.conductor/workflows/*release*.wf; do
  [ "$(basename "$wf")" != hook-release-ci.wf ] || continue
  grep -E 'acceptance-checks|verified-sha|ci-check-result|release-ci-checks' "$wf" >/dev/null \
    && fail "$(basename "$wf") uses an earlier check result"
done
grep -E 'acceptance-checks|verified-sha|ci-check-result|(^|[^a-z])gh ' "$SCRIPTS/release-test-suite.sh" >/dev/null \
  && fail "release-test-suite.sh uses an earlier check result"

# steps WORKFLOW — its steps and conditions in order, on one line; a step in a block has "> ".
steps() {
  awk '/^[ \t]*(\/\/|$)/ { next }
    /^  (if|unless) / { on = 1; printf "%s%s", sep, $1 " " $2; sep = " "; next }
    /^  }/ { on = 0 }
    /^ *(script|call) / { printf "%s%s%s", sep, (on ? "> " : ""), $2; sep = " " }' "$REPO_ROOT/.conductor/workflows/$1.wf"
}

case_begin "hook-release-test: the suite runs only with local_suite, both smokes always (#4368)"
assert_eq "if local_suite > release-test-suite release-test-smokes release-test-downstream" "$(steps hook-release-test)" "steps"

case_begin "hook-release-check: the migration check always runs"
assert_eq "release-check-migration" "$(steps hook-release-check)" "steps"

case_begin "hook-release-ci: one step, whose name isn't a release test's"
assert_eq "release-ci-checks" "$(steps hook-release-ci)" "steps"

# ---------------------------------------------------------------- release-after-merge.sh

case_begin "release-after-merge: the finish.sh step, with the Release workflow run when there is one"
d=$(scratch_dir)
mkdir -p "$d/bin"
cat > "$d/bin/gh" <<'EOF'
#!/usr/bin/env bash
case "$*" in
  "run list"*) echo '[{"url": "https://github.com/o/r/actions/runs/1", "headSha": "abc", "status": "in_progress"}]' ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$d/bin/gh"
run_script release-after-merge.sh VERSION=0.32.0 REPO=o/r MERGE_COMMIT=abc PATH="$d/bin:$PATH"
assert_exit 0
assert_jq '.release_manual_step | contains("`scripts/release/finish.sh 0.32.0` from the main checkout")'
assert_jq '.release_manual_step | contains("https://github.com/o/r/actions/runs/1 (in_progress)")'
assert_jq '.release_manual_step | contains("Not from this run")'

case_begin "release-after-merge: without a Release workflow run, the step alone"
run_script release-after-merge.sh VERSION=0.32.0 REPO=o/r MERGE_COMMIT=def PATH="$d/bin:$PATH"
assert_exit 0
assert_jq '.release_manual_step | startswith("Once the Release workflow has tagged v0.32.0, run")'

cd / || true
finish

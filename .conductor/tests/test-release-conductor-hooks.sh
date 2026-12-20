#!/usr/bin/env bash
# conductor-ai's fillings of the `release` workflow's hooks (#3842): release-check-migration.sh (no
# migration in a patch release, and the gate note), release-bump.sh (bump.sh once, skipped when the
# version commit is there, its refusals as a stop, and a dry run that leaves nothing),
# release-test-smokes.sh (the ticket the smokes use, and each skip's reason, #3966),
# release-test-downstream.sh (a copied home when only a runkon schema is raised, #4110) and
# release-after-merge.sh (the finish.sh step). Not in the pipeline base, like the scripts.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

command -v cargo >/dev/null 2>&1 || die "cargo is required"

# new_repo — a scratch origin with main, and a clone on a release branch one commit ahead. Sets
# ORIGIN and WT; cds into WT.
new_repo() {
  local seed
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  seed=$(scratch_repo)
  commit_file "$seed" conductor-core/src/db/migrations/098_old.sql "-- old" "init"
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" push -q origin main 2>/dev/null || die "push failed"
  WT=$(scratch_dir)
  git clone -q -b main "$ORIGIN" "$WT" 2>/dev/null || die "clone failed"
  git -C "$WT" config commit.gpgsign false
  git -C "$WT" checkout -q -b release/0.32.0
  commit_file "$WT" src.txt "x" "feat: something"
  cd "$WT" || die "cd failed"
}

# ---------------------------------------------------------------- release-check-migration.sh

case_begin "release-check-migration: no migration passes with the note"
new_repo
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

case_begin "release-check-migration: a migration in a patch release refuses"
commit_file "$WT" conductor-core/src/db/migrations/099_new.sql "-- new" "feat: a migration"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 1
assert_stderr_contains "FLOW_STOP: release not ready: 0.32.1 is a patch release but adds a migration (099_new.sql)"

case_begin "release-check-migration: a migration in a minor release passes, with the gate note"
run_script release-check-migration.sh VERSION=0.32.0 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note | startswith("Migration: yes (099_new.sql)")'

case_begin "release-check-migration: a changed, not added, migration doesn't count"
new_repo
commit_file "$WT" conductor-core/src/db/migrations/098_old.sql "-- edited" "fix: comment"
run_script release-check-migration.sh VERSION=0.32.1 DEFAULT_BRANCH=main
assert_exit 0
assert_jq '.release_gate_note == "Migration: no."'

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
mkdir -p scripts/release a/src plugin/.claude-plugin pipeline .cargo
cp "$REPO_ROOT/scripts/release/bump.sh" scripts/release/bump.sh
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

case_begin "release-test-smokes: an unrendered REPO_ID falls back to the repo's slug"
smokes CONDUCTOR_DB_PATH="$DB" TICKET_ID='{{ticket_id}}' REPO_ID='{{repo_id}}'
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
mkdir -p "$wt/conductor-core/src/db" "$wt/scripts/release"
echo 'pub const LATEST_SCHEMA_VERSION: u32 = 89;' > "$wt/conductor-core/src/db/migrations.rs"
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

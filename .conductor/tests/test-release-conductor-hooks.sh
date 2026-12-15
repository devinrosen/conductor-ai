#!/usr/bin/env bash
# conductor-ai's fillings of the `release` workflow's hooks (#3842): release-check-migration.sh (no
# migration in a patch release, and the gate note), release-bump.sh (bump.sh once, skipped when the
# version commit is there, its refusals as a stop, and a dry run that leaves nothing) and
# release-after-merge.sh (the finish.sh step). Not in the pipeline base, like the scripts.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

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

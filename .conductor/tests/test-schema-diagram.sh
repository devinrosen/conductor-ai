#!/usr/bin/env bash
# schema-diagram.sh (#3516): regenerate the diagram only when a migration changed,
# with a stub cargo that writes $CARGO_STUB_DIR/diagram. The rebase cases (#4547) take in
# the base as rebase-worktree does, against a bare origin, and push with push-rebased.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB_DIR=$(scratch_dir)
export CARGO_STUB_DIR="$STUB_DIR"
mkdir -p "$STUB_DIR/bin"
cat > "$STUB_DIR/bin/cargo" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$CARGO_STUB_DIR/calls"
if [ -f "$CARGO_STUB_DIR/fail_gen" ]; then
  echo "error: stub generator failure"
  exit 1
fi
if [ "$1" = "run" ] && [ -f "$CARGO_STUB_DIR/count_header" ]; then
  # Like the real generator's header: the number of migration files, which CI's Count job checks.
  n=$(find conductor-base/src/db_base/migrations -name '*.sql' | wc -l | tr -d ' ')
  mkdir -p docs/diagrams
  printf '%%%% Entity-relationship diagram for conductor.db (%s migrations)\n' "$n" > docs/diagrams/database-schema.mmd
elif [ "$1" = "run" ] && [ -f "$CARGO_STUB_DIR/diagram" ]; then
  mkdir -p docs/diagrams
  cp "$CARGO_STUB_DIR/diagram" docs/diagrams/database-schema.mmd
fi
exit 0
STUB
chmod +x "$STUB_DIR/bin/cargo"
export PATH="$STUB_DIR/bin:$PATH"

MIG=conductor-base/src/db_base/migrations
DIAGRAM=docs/diagrams/database-schema.mmd

# new_repo — scratch repo with a committed diagram, on branch feature off main; cd into it.
new_repo() {
  rm -f "$STUB_DIR/calls" "$STUB_DIR/fail_gen" "$STUB_DIR/diagram" "$STUB_DIR/count_header"
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  commit_file "$repo" "$DIAGRAM" "old diagram" "init"
  commit_file "$repo" "$MIG/001_a.sql" "select 1;" "base migration"
  git checkout -q -b feature
}
commits() { git rev-list --count HEAD; }
calls() { cat "$STUB_DIR/calls" 2>/dev/null; }

header() { printf '%%%% Entity-relationship diagram for conductor.db (%s migrations)' "$1"; }

# new_rebase_case BRANCH_MIGRATION — taking in the base as rebase-worktree does (#4547): a bare
# origin, and a work clone where main has migration 001 and a header of 1, pushed. Branch feature
# adds BRANCH_MIGRATION (a .sql file, raising the header to 2) or, when it's empty, only src/x.rs,
# and is pushed. Then main adds 002_base.sql and raises the header to 2, pushed, and feature is
# rebased onto origin/main, as sync-with-base does. The stub generator writes the header from the
# number of .sql files. Sets origin, pushed_feature (feature's sha on origin before the rebase);
# leaves the work clone on feature.
new_rebase_case() {
  local root work
  rm -f "$STUB_DIR/calls" "$STUB_DIR/fail_gen" "$STUB_DIR/diagram"
  touch "$STUB_DIR/count_header"
  root=$(scratch_dir)
  origin="$root/origin.git"
  git init -q --bare "$origin" || die "init bare failed"
  git -C "$origin" symbolic-ref HEAD refs/heads/main
  work="$root/work"
  git clone -q "$origin" "$work" 2>/dev/null || die "clone failed"
  git -C "$work" config commit.gpgsign false
  git -C "$work" symbolic-ref HEAD refs/heads/main
  cd "$work" || die "cd failed"
  commit_file "$work" "$DIAGRAM" "$(header 1)" "init"
  commit_file "$work" "$MIG/001_a.sql" "select 1;" "base migration"
  git push -q origin main 2>/dev/null || die "push main failed"
  git checkout -q -b feature
  if [ -n "$1" ]; then
    commit_file "$work" "$MIG/$1" "select 2;" "feature migration"
    commit_file "$work" "$DIAGRAM" "$(header 2)" "feature: diagram"
  else
    commit_file "$work" src/x.rs "fn x() {}" "rust only"
  fi
  git push -q -u origin feature 2>/dev/null || die "push feature failed"
  pushed_feature=$(git -C "$origin" rev-parse feature)
  git checkout -q main
  commit_file "$work" "$MIG/002_base.sql" "select 3;" "base gains migration"
  commit_file "$work" "$DIAGRAM" "$(header 2)" "base: diagram"
  git push -q origin main 2>/dev/null || die "push main failed"
  git checkout -q feature
  git fetch -q origin || die "fetch failed"
  git rebase -q origin/main >/dev/null 2>&1 || die "rebase onto origin/main conflicted"
}
origin_header() { git -C "$origin" show "feature:$DIAGRAM"; }
origin_sql_count() { git -C "$origin" ls-tree --name-only feature "$MIG/" | grep -c '\.sql$'; }

case_begin "no migration changed: no cargo call, no commit, no markers"
new_repo
commit_file "$repo" src/x.rs "fn x() {}" "rust only"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "" "$(calls)" "cargo calls"
assert_eq "$before" "$(commits)" "commit count"

case_begin "migration added: diagram regenerated and committed alone"
new_repo
commit_file "$repo" "$MIG/094_x.sql" "select 2;" "add migration"
echo "new diagram" > "$STUB_DIR/diagram"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_marker diagram_updated
case "$(calls)" in *run*gen-schema-diagram*) ;; *) fail "cargo not run with gen-schema-diagram: $(calls)" ;; esac
assert_eq "$((before + 1))" "$(commits)" "commit count"
assert_eq "$DIAGRAM" "$(git show --name-only --format= HEAD)" "files in commit"
assert_eq "docs: regenerate database schema diagram" "$(git log -1 --format=%s)" "subject"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "migration changed, diagram already current: no commit"
new_repo
commit_file "$repo" "$MIG/094_x.sql" "select 2;" "add migration"
echo "old diagram" > "$STUB_DIR/diagram"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "$before" "$(commits)" "commit count"
case "$(calls)" in *gen-schema-diagram*) ;; *) fail "cargo was not called" ;; esac

case_begin "migration only on the base branch: no-op"
new_repo
commit_file "$repo" src/x.rs "fn x() {}" "rust only"
git checkout -q main
commit_file "$repo" "$MIG/095_base.sql" "select 3;" "base gains migration"
git checkout -q feature
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "" "$(calls)" "cargo calls"
assert_eq "$before" "$(commits)" "commit count"

case_begin "generator fails: exit 1, names the command, no commit"
new_repo
commit_file "$repo" "$MIG/094_x.sql" "select 2;" "add migration"
touch "$STUB_DIR/fail_gen"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 1
assert_stderr_contains "cargo run --bin gen-schema-diagram"
assert_eq "$before" "$(commits)" "commit count"

case_begin "no merge base: regenerates with a warning and commits the change"
new_repo
commit_file "$repo" src/x.rs "fn x() {}" "rust only"
echo "new diagram" > "$STUB_DIR/diagram"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=nonexistent
assert_exit 0
assert_stderr_contains "warning"
assert_marker diagram_updated
assert_eq "$((before + 1))" "$(commits)" "commit count"
case "$(calls)" in *gen-schema-diagram*) ;; *) fail "cargo was not called" ;; esac

case_begin "rebase onto a base with the same header number: the pushed header matches the migration files"
new_rebase_case 002_feature.sql
assert_eq "$(header 2)" "$(cat "$DIAGRAM")" "header after the rebase, before the hook"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_marker diagram_updated
assert_eq "$((before + 1))" "$(commits)" "commit count"
assert_eq "$DIAGRAM" "$(git show --name-only --format= HEAD)" "files in commit"
run_script push-rebased.sh FEATURE_BASE_BRANCH=main WORKTREE_BRANCH=feature GIT_PUSH_RETRY_DELAYS=""
assert_exit 0
assert_marker pulled_new_commits
assert_eq 3 "$(origin_sql_count)" "migration files on origin's feature"
assert_eq "$(header "$(origin_sql_count)")" "$(origin_header)" "header on origin's feature"

case_begin "rebase onto a base with a new migration, branch without one of its own: no generator, no commit"
new_rebase_case ""
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 0
assert_no_markers
assert_eq "" "$(calls)" "cargo calls"
assert_eq "$before" "$(commits)" "commit count"

case_begin "generator fails after the rebase: exit 1, names the command, no commit, nothing pushed"
new_rebase_case 002_feature.sql
touch "$STUB_DIR/fail_gen"
before=$(commits)
run_script schema-diagram.sh FEATURE_BASE_BRANCH=main
assert_exit 1
assert_stderr_contains "cargo run --bin gen-schema-diagram"
assert_eq "$before" "$(commits)" "commit count"
# The workflow runs no push after a failed step, so origin keeps the branch as it was.
assert_eq "$pushed_feature" "$(git -C "$origin" rev-parse feature)" "origin's feature"

# The hook must run between taking in the base and the push, and its failure must stop the push:
# no on_fail on the call. conductor-ai's filling runs this script.
case_begin "rebase-worktree calls hook-after-rebase before its push, and the hook runs schema-diagram"
wf="$REPO_ROOT/.conductor/workflows/rebase-worktree.wf"
hook="$REPO_ROOT/.conductor/workflows/hook-after-rebase.wf"
hook_re='^[[:space:]]*call workflow hook-after-rebase([[:space:]{]|$)'
assert_eq 1 "$(grep -cE "$hook_re" "$wf")" "hook calls in rebase-worktree.wf"
hook_line=$(grep -E "$hook_re" "$wf")
case "$hook_line" in *"optional = true"*) ;; *) fail "hook call is not optional: $hook_line" ;; esac
case "$hook_line" in *on_fail*) fail "hook call has on_fail: $hook_line" ;; esac
sync_n=$(grep -nE '^[[:space:]]*script sync-with-base([[:space:]{]|$)' "$wf" | cut -d: -f1)
hook_n=$(grep -nE "$hook_re" "$wf" | cut -d: -f1)
push_n=$(grep -nE '^[[:space:]]*script push([[:space:]{]|$)' "$wf" | cut -d: -f1)
if ! [ -n "$sync_n" ] || ! [ -n "$push_n" ] || ! [ "$sync_n" -lt "$hook_n" ] || ! [ "$hook_n" -lt "$push_n" ]; then
  fail "hook-after-rebase (line $hook_n) is not between sync-with-base (line $sync_n) and push (line $push_n)"
fi
[ -f "$hook" ] || fail "hook-after-rebase.wf missing"
grep -qE '^[[:space:]]*script schema-diagram([[:space:]{]|$)' "$hook" || fail "hook has no schema-diagram step"
grep -qF 'run = ".conductor/scripts/schema-diagram"' "$hook" || fail "hook does not run schema-diagram"
grep -qF 'FEATURE_BASE_BRANCH = "{{feature_base_branch}}"' "$hook" || fail "hook does not pass FEATURE_BASE_BRANCH"

finish

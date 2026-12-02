#!/usr/bin/env bash
# schema-diagram.sh (#3516): regenerate the diagram only when a migration changed,
# with a stub cargo that writes $CARGO_STUB_DIR/diagram.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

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
if [ "$1" = "run" ] && [ -f "$CARGO_STUB_DIR/diagram" ]; then
  mkdir -p docs/diagrams
  cp "$CARGO_STUB_DIR/diagram" docs/diagrams/database-schema.mmd
fi
exit 0
STUB
chmod +x "$STUB_DIR/bin/cargo"
export PATH="$STUB_DIR/bin:$PATH"

MIG=conductor-core/src/db/migrations
DIAGRAM=docs/diagrams/database-schema.mmd

# new_repo — scratch repo with a committed diagram, on branch feature off main; cd into it.
new_repo() {
  rm -f "$STUB_DIR/calls" "$STUB_DIR/fail_gen" "$STUB_DIR/diagram"
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  commit_file "$repo" "$DIAGRAM" "old diagram" "init"
  commit_file "$repo" "$MIG/001_a.sql" "select 1;" "base migration"
  git checkout -q -b feature
}
commits() { git rev-list --count HEAD; }
calls() { cat "$STUB_DIR/calls" 2>/dev/null; }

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

finish

#!/usr/bin/env bash
# detect-declared-reviewers.sh (#3899): the markers of the reviewers declared in
# [[review.reviewers]], against a scratch repo with a fake origin/main. The matching itself is
# `conductor pipeline changed` (conductor-core's pipeline::changed unit tests), run here for real:
# run.sh exports a real conductor as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.35.0 or later"

SCRIPT=detect-declared-reviewers.sh
TWO='[[review.reviewers]]
agent = "review-db-schema"
paths = ["db/**"]

[[review.reviewers]]
agent = "review-ui"
paths = ["ui/*"]'

# declared_repo CONFIG — cd to a repo with CONFIG (none for NONE) as pipeline.toml on origin/main,
# then two commits on feature: db/old/1.sql (DB_SHA), then ui/a.ts and docs/x.md (HEAD).
declared_repo() {
  local r
  r=$(scratch_repo)
  commit_file "$r" README.md base base
  [ "$1" = NONE ] || commit_file "$r" .conductor/pipeline.toml "$1" config
  git -C "$r" update-ref refs/remotes/origin/main HEAD
  git -C "$r" checkout -q -b feature
  commit_file "$r" db/old/1.sql "select 1;" db
  DB_SHA=$(git -C "$r" rev-parse HEAD)
  mkdir -p "$r/ui"
  echo x > "$r/ui/a.ts"
  commit_file "$r" docs/x.md docs "ui and docs"
  cd "$r" || die "cd failed"
}

case_begin "a full review marks each reviewer whose paths match"
declared_repo "$TWO"
run_script "$SCRIPT" BASE_BRANCH=main SCOPE=full
assert_exit 0
assert_jq '.markers == ["run_review_db_schema", "run_review_ui"]'
assert_context_contains "review-db-schema (db/old/1.sql)"
assert_context_contains "the PR diff against origin/main"

case_begin "a full review with no match sets no marker"
declared_repo '[[review.reviewers]]
agent = "review-api"
paths = ["api/**", "db/*"]'
run_script "$SCRIPT" BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "an incremental review decides from the commits since the last one"
declared_repo "$TWO"
run_script "$SCRIPT" BASE_BRANCH=main SCOPE=incremental "SINCE=$DB_SHA"
assert_exit 0
assert_jq '.markers == ["run_review_ui"]'
assert_context_contains "commits since ${DB_SHA:0:8}"

case_begin "an incremental review with no match sets no marker"
commit_file "$PWD" docs/y.md docs "docs only"
run_script "$SCRIPT" BASE_BRANCH=main SCOPE=incremental "SINCE=$(git rev-parse HEAD~1)"
assert_exit 0; assert_no_markers

case_begin "a file moved out of a declared path still marks its reviewer"
declared_repo "$TWO"
before=$(git rev-parse HEAD)
git config diff.renames true
mkdir -p lib
git mv db/old/1.sql lib/1.sql
git commit -q -m "move out of db"
for scope in "SCOPE=full" "SCOPE=incremental"; do
  # The full PR diff never had db/ on the base, so compare against the commit that did.
  git update-ref refs/remotes/origin/main "$before"
  run_script "$SCRIPT" BASE_BRANCH=main "$scope" "SINCE=$before"
  assert_exit 0
  assert_jq '.markers == ["run_review_db_schema"]'
  assert_context_contains "db/old/1.sql"
done

case_begin "ONLY_REVIEWERS runs a selected reviewer whose paths don't match, and no other"
declared_repo "$TWO"
run_script "$SCRIPT" BASE_BRANCH=main SCOPE=incremental "SINCE=$DB_SHA" \
  "ONLY_REVIEWERS=review-security,review-db-schema"
assert_exit 0
assert_jq '.markers == ["run_review_db_schema"]'

case_begin "ONLY_REVIEWERS that names no declared reviewer sets no marker"
run_script "$SCRIPT" BASE_BRANCH=main "ONLY_REVIEWERS=review-security"
assert_exit 0; assert_no_markers

case_begin "ONLY_REVIEWERS needs no diff"
run_script "$SCRIPT" BASE_BRANCH=no-such-branch "ONLY_REVIEWERS=review-ui"
assert_exit 0
assert_jq '.markers == ["run_review_ui"]'

case_begin "an empty, unfilled or unknown ONLY_REVIEWERS decides from the changed files"
for only in "" " , " '{{only_reviewers}}' "review-ui,not-a-reviewer"; do
  run_script "$SCRIPT" BASE_BRANCH=main SCOPE=incremental "SINCE=$DB_SHA" "ONLY_REVIEWERS=$only"
  assert_exit 0
  assert_jq '.markers == ["run_review_ui"]'
done
assert_stderr_contains "not-a-reviewer"

case_begin "a failed diff marks every declared reviewer"
declared_repo "$TWO"
commit_file "$PWD" docs/z.md docs "docs"
run_script "$SCRIPT" BASE_BRANCH=no-such-branch
assert_exit 0
assert_jq '.markers == ["run_review_db_schema", "run_review_ui"]'
assert_context_contains "Could not list the changed files"
assert_stderr_contains "WARNING"

case_begin "a missing BASE_BRANCH marks every declared reviewer"
run_script "$SCRIPT" BASE_BRANCH=
assert_exit 0
assert_jq '.markers == ["run_review_db_schema", "run_review_ui"]'

case_begin "no declarations: no marker, with a good diff, a failed one and a selection"
for config in NONE '[review]
warnings_block = false'; do
  declared_repo "$config"
  for args in "BASE_BRANCH=main" "BASE_BRANCH=no-such-branch" "ONLY_REVIEWERS=review-ui"; do
    run_script "$SCRIPT" "$args"
    assert_exit 0; assert_no_markers
    assert_eq "" "$STDERR" "stderr with $args"
  done
done

case_begin "the repo's declarations apply when the worktree has no .conductor"
declared_repo "$TWO"
main_repo="$PWD"
declared_repo NONE
run_script "$SCRIPT" BASE_BRANCH=main "CONDUCTOR_PIPELINE_REPO=$main_repo/.conductor"
assert_exit 0
assert_jq '.markers == ["run_review_db_schema", "run_review_ui"]'

case_begin "an invalid pipeline.toml fails the step, naming the agent"
declared_repo '[[review.reviewers]]
agent = "review-ui"
paths = []'
run_script "$SCRIPT" BASE_BRANCH=main
assert_exit_nonzero
assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "review-ui"

case_begin "an older conductor fails the step, saying so"
declared_repo "$TWO"
old=$(scratch_dir)
cat > "$old/conductor" <<'STUB'
#!/usr/bin/env bash
echo "error: unrecognized subcommand 'changed'" >&2
exit 2
STUB
chmod +x "$old/conductor"
run_script "$SCRIPT" BASE_BRANCH=main "VERIFY_CONFIG_CONDUCTOR=$old/conductor"
assert_exit_nonzero
assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "0.35.0"

finish

#!/usr/bin/env bash
# detect-file-types.sh, detect-workflow-changes.sh and lib-diff-range.sh against a scratch repo
# with a fake origin/main. The conductor-ai-only detect scripts (detect-db-migrations.sh,
# detect-engine-doc-changes.sh) are tested in test-detect-conductor-scripts.sh, which the
# pipeline base leaves out.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

repo=$(scratch_repo)
cd "$repo" || die "cd failed"
commit_file "$repo" README.md base base
git update-ref refs/remotes/origin/main HEAD
git checkout -q -b feature
commit_file "$repo" conductor-core/src/db/migrations/001_x.sql "select 1;" "A1"
commit_file "$repo" src/lib.rs "fn x() {}" "A2"
commit_file "$repo" .conductor/workflows/x.wf "workflow x" "A3"
A=$(git rev-parse HEAD)
commit_file "$repo" docs/x.md "docs" "B"
B=$(git rev-parse HEAD)
# A commit that is not an ancestor of HEAD.
git checkout -q -b side main
commit_file "$repo" side.txt side "side"
SIDE=$(git rev-parse HEAD)
git checkout -q feature

ALL="detect-file-types.sh detect-workflow-changes.sh"

case_begin "full scope sets the markers"
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains "the PR diff against origin/main"

case_begin "SCOPE=full ignores SINCE"
run_script detect-workflow-changes.sh BASE_BRANCH=main SCOPE=full "SINCE=$A"
assert_exit 0; assert_marker has_workflow_changes

case_begin "incremental since A sees only the docs commit: no markers"
for s in $ALL; do
  run_script "$s" BASE_BRANCH=main SCOPE=incremental "SINCE=$A"
  assert_exit 0; assert_no_markers; assert_context_contains "commits since ${A:0:8}"
done

case_begin "incremental since a non-ancestor falls back to the full diff"
run_script detect-workflow-changes.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$SIDE"
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains "the PR diff against origin/main"
assert_stderr_contains "not an ancestor"

case_begin "incremental with an unsubstituted {{since}} falls back to the full diff"
run_script detect-workflow-changes.sh BASE_BRANCH=main SCOPE=incremental 'SINCE={{since}}'
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains "the PR diff against origin/main"

case_begin "incremental with an empty SINCE falls back to the full diff"
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental SINCE=
assert_exit 0; assert_marker has_code_changes

# detect-workflow-changes.sh and the templates directory from .conductor/verify.toml (#3569)
cfg_repo() { # CONFIG — a repo with origin/main, that config (none for NONE) and a changed tpl/x.wft
  local r
  r=$(scratch_repo)
  commit_file "$r" README.md base base
  [ "$1" = NONE ] || commit_file "$r" .conductor/verify.toml "$1" config
  git -C "$r" update-ref refs/remotes/origin/main HEAD
  git -C "$r" checkout -q -b feature
  commit_file "$r" tpl/x.wft "template" change
  cd "$r" || die "cd failed"
}

case_begin "a change under the configured templates directory is a workflow change"
cfg_repo 'templates = "tpl/"'
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains "tpl/x.wft"

case_begin "no templates configured: the same change is not a workflow change"
cfg_repo NONE
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "a templates directory elsewhere does not match"
cfg_repo 'templates = "other"'
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "a config error reports has_workflow_changes so validate-workflows runs"
cfg_repo 'templates = nope'
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains ".conductor/verify.toml:1"

only_repo() { # FILE CONTENT — a repo with a valid verify.toml on main and only FILE changed
  local r
  r=$(scratch_repo)
  commit_file "$r" README.md base base
  commit_file "$r" .conductor/verify.toml 'templates = "tpl"' config
  git -C "$r" update-ref refs/remotes/origin/main HEAD
  git -C "$r" checkout -q -b feature
  commit_file "$r" "$1" "$2" change
  cd "$r" || die "cd failed"
}

case_begin "a valid change to .conductor/verify.toml alone is a workflow change"
only_repo .conductor/verify.toml 'conductor = "conductr"'
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains ".conductor/verify.toml"

case_begin "a change to .conductor/pipeline.toml alone is a workflow change"
only_repo .conductor/pipeline.toml 'base = "0.24.1"'
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains ".conductor/pipeline.toml"

case_begin "another .conductor/ file is still not a workflow change"
only_repo .conductor/quality-config.toml 'x = 1'
run_script detect-workflow-changes.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers
cd "$repo" || die "cd failed"

case_begin "unset BASE_BRANCH fails"
for s in $ALL; do
  run_script "$s"
  assert_exit_nonzero; assert_stderr_contains "BASE_BRANCH"
done

case_begin "a missing base ref fails instead of reading as no files"
for s in $ALL; do
  run_script "$s" BASE_BRANCH=nope
  assert_exit_nonzero
  case "$STDOUT" in *FLOW_OUTPUT*) fail "$s emitted a FLOW_OUTPUT for a failed diff" ;; esac
done

# --- detect-file-types path filters, each in its own branch off origin/main ---
filter_case() { # NAME EXPECT(code|ci|no) FILE...
  local name="$1" expect="$2"
  shift 2
  git checkout -q -B filter origin/main
  local f
  for f in "$@"; do commit_file "$repo" "$f" x "add $f"; done
  run_script detect-file-types.sh BASE_BRANCH=main
  case_begin "detect-file-types: $name"
  assert_exit 0
  case "$expect" in
    code) assert_marker has_code_changes; assert_marker has_security_changes ;;
    ci) assert_marker has_security_changes; assert_no_marker has_code_changes ;;
    *) assert_no_markers ;;
  esac
}
filter_case ".conductor/scripts/*.sh counts as code" code .conductor/scripts/x.sh
filter_case ".conductor/tests/*.sh counts as code" code .conductor/tests/t.sh
filter_case "nested .conductor/tests .sh counts as code" code .conductor/tests/sub/t.sh
filter_case "scripts/release/*.sh counts as code" code scripts/release/x.sh
filter_case "a root *.sh counts as code" code install-cli.sh
filter_case ".githooks/ files count as code" code .githooks/pre-push
filter_case "docs/examples/hooks/*.sh is not code" no docs/examples/hooks/x.sh
filter_case ".conductor/tests fixtures are not code" no .conductor/tests/fixtures/x.json
filter_case "a non-.sh file under .conductor/tests is not code" no .conductor/tests/t.rs
filter_case "root README.md is not code" no README2.md
filter_case "docs/ is not code" no docs/y.rs
filter_case ".github/workflows/*.yml gets a security review" ci .github/workflows/ci.yml
filter_case ".github/workflows/*.yaml gets a security review" ci .github/workflows/ci.yaml
filter_case ".github/actions/*/action.yml gets a security review" ci .github/actions/setup/action.yml
filter_case "other .github/ files get no review" no .github/x.js .github/ISSUE_TEMPLATE/bug.md .github/dependabot.yml
filter_case ".conductor/workflows is not code" no .conductor/workflows/y.rs
filter_case "nested .md is not a code extension" no pkg/notes.md
filter_case "Cargo.lock is code" code Cargo.lock
filter_case "code plus a workflow sets both markers" code src/lib.rs .github/workflows/ci.yml
filter_case "a file name with a space and quote yields valid JSON" code "src/we ird \"name\".rs"

finish

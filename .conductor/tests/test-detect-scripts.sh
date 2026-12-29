#!/usr/bin/env bash
# detect-file-types.sh, detect-workflow-changes.sh and lib-diff-range.sh against a scratch repo
# with a fake origin/main. The conductor-ai-only detect script (detect-engine-doc-changes.sh) is
# tested in test-detect-conductor-scripts.sh, which the pipeline base leaves out.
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

# SCOPE_PATHS limits an incremental diff to the listed files (#4211).
ORIGIN=$(git rev-parse refs/remotes/origin/main)

case_begin "incremental with SCOPE_PATHS sees only the listed files"
for s in $ALL; do
  run_script "$s" BASE_BRANCH=main SCOPE=incremental "SINCE=$ORIGIN" 'SCOPE_PATHS=["docs/x.md"]'
  assert_exit 0; assert_no_markers; assert_context_contains "in 1 PR file(s)"
done
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$ORIGIN" 'SCOPE_PATHS=["docs/x.md","src/lib.rs"]'
assert_exit 0; assert_marker has_code_changes
assert_context_contains "src/lib.rs"

case_begin "SCOPE_PATHS empty, [], a placeholder or unreadable: no limit"
for p in '' '[]' '{{scope_paths}}' 'not json'; do
  run_script detect-workflow-changes.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$ORIGIN" "SCOPE_PATHS=$p"
  assert_exit 0; assert_marker has_workflow_changes
done

case_begin "SCOPE_PATHS doesn't limit a full diff"
run_script detect-workflow-changes.sh BASE_BRANCH=main SCOPE=full 'SCOPE_PATHS=["docs/x.md"]'
assert_exit 0; assert_marker has_workflow_changes
assert_context_contains "the PR diff against origin/main"

case_begin "changed_files_to puts its options before the SCOPE_PATHS pathspec"
# shellcheck disable=SC2016  # the inner script expands its own variables
out=$(BASE_BRANCH=main SCOPE=incremental SINCE="$ORIGIN" SCOPE_PATHS='["docs/x.md"]' bash -c '
  set -euo pipefail; source "$1"; resolve_diff_range
  changed_files_to "$2" --no-renames; tr "\0" "\n" < "$2"' _ "$SCRIPTS/lib-diff-range.sh" "$(scratch_dir)/out")
assert_eq "docs/x.md" "$out" "changed files"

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

# detect-file-types.sh and the [review] table in .conductor/verify.toml (#3628)
review_repo() { # CONFIG FILE... — verify.toml CONFIG (none for NONE) on origin/main, FILEs changed
  local r cfg="$1" f
  shift
  r=$(scratch_repo)
  commit_file "$r" README.md base base
  [ "$cfg" = NONE ] || commit_file "$r" .conductor/verify.toml "$cfg" config
  git -C "$r" update-ref refs/remotes/origin/main HEAD
  git -C "$r" checkout -q -b feature
  for f in "$@"; do commit_file "$r" "$f" x "add $f"; done
  cd "$r" || die "cd failed"
}

case_begin "review: code_extensions = [swift] makes .swift code"
review_repo '[review]
code_extensions = ["swift"]' App/x.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains "App/x.swift"

case_begin "review: code_extensions replaces the defaults, so .rs is not code"
review_repo '[review]
code_extensions = ["swift"]' src/lib.rs
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "review: *.sh is still code with code_extensions = [swift]"
review_repo '[review]
code_extensions = ["swift"]' scripts/x.sh
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes

case_begin "review: without the table .swift is not code"
review_repo NONE App/x.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "review: code_names matches the base name in any directory"
review_repo '[review]
code_names = ["Package.resolved"]' Foo/Package.resolved
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains "Foo/Package.resolved"

case_begin "review: code_names replaces the defaults, so Cargo.lock is not code"
review_repo '[review]
code_names = ["Package.resolved"]' Cargo.lock
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "review: code_names leaves the default extensions"
review_repo '[review]
code_names = ["Package.resolved"]' src/lib.rs
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes

case_begin "review: code_extensions = [] counts only shell scripts and hooks"
review_repo '[review]
code_extensions = []' src/lib.rs web/x.ts
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers
review_repo '[review]
code_extensions = []' .githooks/pre-push
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes

# A code commit, then a docs commit; SINCE is the code commit.
since_repo() { # CONFIG
  review_repo "$1" src/lib.rs
  SINCE_CODE=$(git rev-parse HEAD)
  commit_file "$PWD" docs/x.md docs "docs"
}

case_begin "review: detect_diff = full decides from the PR diff on an incremental review"
since_repo '[review]
detect_diff = "full"'
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$SINCE_CODE"
assert_exit 0; assert_marker has_code_changes
assert_context_contains "the PR diff against origin/main"

case_begin "review: pick_reviewers_from = full-diff is detect_diff = full under its new name (#4605)"
since_repo '[review]
pick_reviewers_from = "full-diff"'
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$SINCE_CODE"
assert_exit 0; assert_marker has_code_changes
assert_context_contains "the PR diff against origin/main"
since_repo '[review]
pick_reviewers_from = "review-scope"'
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$SINCE_CODE"
assert_exit 0; assert_no_markers
assert_context_contains "commits since ${SINCE_CODE:0:8}"

case_begin "review: without detect_diff the same incremental review sees no code"
since_repo NONE
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$SINCE_CODE"
assert_exit 0; assert_no_markers
assert_context_contains "commits since ${SINCE_CODE:0:8}"

case_begin "review: a config error reports both markers from the full diff"
since_repo '[review]
code_extensions = swift'
run_script detect-file-types.sh BASE_BRANCH=main SCOPE=incremental "SINCE=$SINCE_CODE"
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains ".conductor/verify.toml:2"
assert_context_contains "the PR diff against origin/main"

# Deny-list mode (#3664): every changed file is code unless not_code_* excludes it.
DENY='[review]
code = "all-except"
not_code_extensions = ["md"]
not_code_globs = ["docs/**", "**/*.xcassets/**"]'

case_begin "deny-list: a file with no configured extension is code"
review_repo "$DENY" App/x.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains "App/x.swift"
assert_context_contains "every file is code unless excluded"

case_begin "deny-list: files_are_code = unless-listed is code = all-except under its new name (#4605)"
DENY_NEW='[review]
files_are_code = "unless-listed"
not_code_extensions = ["md"]
not_code_globs = ["docs/**", "**/*.xcassets/**"]'
review_repo "$DENY_NEW" App/x.swift docs/guide.md
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains "every file is code unless excluded"
assert_context_contains "Found 1 code file(s)"
review_repo "$DENY_NEW" docs/guide.md README.md
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers
review_repo '[review]
files_are_code = "if-listed"
code_extensions = ["py"]' src/x.py App/x.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains "Found 1 code file(s)"

case_begin "review: code and files_are_code together fail open, naming both (#4605)"
review_repo '[review]
code = "all-except"
files_are_code = "unless-listed"' docs/x.md
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains '`[review] code` and `[review] files_are_code` are the same setting'

case_begin "deny-list: a CI file is code"
review_repo "$DENY" .github/workflows/ci.yml
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes

case_begin "deny-list: .md at the root and nested is not code"
review_repo "$DENY" NOTES.md Sources/notes.md
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "deny-list: **/*.xcassets/** matches at any depth"
review_repo "$DENY" App/Assets.xcassets/icon.imageset/Contents.json
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "deny-list: a deny beats the *.sh rule"
review_repo "$DENY" docs/x.sh
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "deny-list: only the denied files drop out of a mixed diff"
review_repo "$DENY" docs/x.md App/y.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains "Found 1 code file(s)"
assert_context_contains "App/y.swift"

case_begin "deny-list: .conductor/ non-.sh files are skipped without include_conductor"
review_repo "$DENY" .conductor/scripts/x.py .conductor/workflows/x.wf
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers
review_repo "$DENY" .conductor/scripts/x.sh
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes

case_begin "deny-list: include_conductor = true makes .conductor/ files code"
review_repo "$DENY
include_conductor = true" .conductor/scripts/x.py
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains ".conductor/scripts/x.py"
review_repo "$DENY
include_conductor = true" .conductor/workflows/x.wf
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes

case_begin "listed mode: include_conductor = true classifies .conductor/ files by the allow-list"
review_repo '[review]
include_conductor = true
code_extensions = ["py"]' .conductor/scripts/x.py
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains ".conductor/scripts/x.py"
review_repo '[review]
include_conductor = true
code_extensions = ["py"]' .conductor/workflows/x.wf
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "listed mode: without include_conductor a .conductor/ .py stays skipped"
review_repo '[review]
code_extensions = ["py"]' .conductor/scripts/x.py
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

# A downstream iOS repo's config, which replaces its detect-file-types.sh override, with its
# not_code_globs written for the path glob rule (#4066).
IOS_APP='[review]
code = "all-except"
include_conductor = true
detect_diff = "full"
not_code_extensions = ["md", "png", "jpg", "jpeg", "gif", "heic", "webp", "svg", "pdf", "mov", "mp4"]
not_code_globs = ["docs/**", "**/*.xcassets/**"]'

case_begin "deny-list: a downstream iOS repo's config gives no markers for images, docs and asset catalogs"
review_repo "$IOS_APP" docs/guide.md docs/shot.png App/Res/icon.svg App/Assets.xcassets/AppIcon.appiconset/Contents.json CHANGES.md
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "deny-list: a downstream iOS repo's config makes a .wf change code"
review_repo "$IOS_APP" .conductor/workflows/ticket-to-pr.wf
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes

# not_code_globs follow the path glob rule of [[test_when]] (#4066): `*` stays in one folder,
# `**` crosses folders, and a pattern without a leading `**/` matches from the root only.
case_begin "deny-list: a * in not_code_globs no longer crosses /"
review_repo '[review]
code = "all-except"
not_code_globs = ["docs/*"]' docs/a.swift docs/sub/b.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains "Found 1 code file(s)"
assert_context_contains "docs/sub/b.swift"
assert_stdout_not_contains "docs/a.swift"

case_begin "deny-list: a ** in not_code_globs crosses /"
review_repo '[review]
code = "all-except"
not_code_globs = ["docs/**"]' docs/a.swift docs/sub/b.swift
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "deny-list: a pattern without a leading **/ matches from the root only"
review_repo '[review]
code = "all-except"
not_code_globs = ["*.xcassets/**"]' App/Assets.xcassets/x/Contents.json
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes
assert_context_contains "App/Assets.xcassets/x/Contents.json"
review_repo '[review]
code = "all-except"
not_code_globs = ["*.xcassets/**"]' Assets.xcassets/x/Contents.json
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_no_markers

case_begin "deny-list: every file is code when not_code_globs can't be matched"
review_repo "$DENY" docs/x.swift
failing=$(scratch_dir)
cat > "$failing/conductor" <<STUB
#!/usr/bin/env bash
if [ "\${2:-}" = changed ]; then
  echo "error: changed failed" >&2
  exit 2
fi
exec $VERIFY_CONFIG_CONDUCTOR "\$@"
STUB
chmod +x "$failing/conductor"
run_script detect-file-types.sh BASE_BRANCH=main "VERIFY_CONFIG_CONDUCTOR=$failing/conductor"
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains "pipeline changed"
assert_context_contains "changed failed"

case_begin "deny-list: a mode-mismatch config fails open"
review_repo '[review]
code = "all-except"
code_extensions = ["swift"]' docs/x.md
run_script detect-file-types.sh BASE_BRANCH=main
assert_exit 0; assert_marker has_code_changes; assert_marker has_security_changes
assert_context_contains "can't be combined with files_are_code = \"unless-listed\""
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

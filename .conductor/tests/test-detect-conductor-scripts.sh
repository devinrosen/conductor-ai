#!/usr/bin/env bash
# detect-engine-doc-changes.sh: the detect script that only conductor-ai's hook-reviewers
# workflow runs. Excluded from the pipeline base (pipeline/base.toml), with the script.
# conductor-ai's DB Migrations reviewer is declared in [[review.reviewers]] (#4069), and
# test-detect-declared-reviewers.sh covers that path. The last section runs
# detect-declared-reviewers.sh against conductor-ai's own .conductor/pipeline.toml: the paths
# declared for the Setting Names reviewer (#4500) select it, and other paths don't. It needs a real
# conductor, which run.sh exports as VERIFY_CONFIG_CONDUCTOR.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.35.0 or later"

repo=$(scratch_repo)
cd "$repo" || die "cd failed"
commit_file "$repo" README.md base base
git update-ref refs/remotes/origin/main HEAD
git checkout -q -b feature
commit_file "$repo" conductor-base/src/db_base/migrations/001_x.sql "select 1;" "A1"
commit_file "$repo" src/lib.rs "fn x() {}" "A2"
A=$(git rev-parse HEAD)
commit_file "$repo" docs/x.md "docs" "B"

ALL="detect-engine-doc-changes.sh"

case_begin "incremental since A sees only the docs commit: no markers"
for s in $ALL; do
  run_script "$s" BASE_BRANCH=main SCOPE=incremental "SINCE=$A"
  assert_exit 0; assert_no_markers; assert_context_contains "commits since ${A:0:8}"
done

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

# --- detect-engine-doc-changes (#3336) ---
# A stub cargo that only logs, and a fake CARGO_HOME, so the tests never reach
# the network or the real registry.
DOC_STUB=$(scratch_dir)
mkdir -p "$DOC_STUB/bin"
printf '#!/usr/bin/env bash\necho "$*" >> "%s/calls"\nexit 0\n' "$DOC_STUB" > "$DOC_STUB/bin/cargo"
chmod +x "$DOC_STUB/bin/cargo"
FAKE_HOME=$(scratch_dir)
mkdir -p "$FAKE_HOME/registry/src/idx/runkon-flow-1.2.3-alpha"
LOCK_BODY=$(printf '[[package]]\nname = "runkon-flow-executors"\nversion = "9.9.9"\n\n[[package]]\nname = "runkon-flow"\nversion = "1.2.3-alpha"\n')

doc_case() { # NAME EXPECT(yes|no) FILE...
  local name="$1" expect="$2"
  shift 2
  git checkout -q -B docs origin/main
  commit_file "$repo" Cargo.lock "$LOCK_BODY" "lock"
  local f
  for f in "$@"; do commit_file "$repo" "$f" x "add $f"; done
  rm -f "$DOC_STUB/calls"
  run_script detect-engine-doc-changes.sh BASE_BRANCH=main "CARGO_HOME=$FAKE_HOME" "PATH=$DOC_STUB/bin:$PATH"
  case_begin "detect-engine-doc-changes: $name"
  assert_exit 0
  if [ "$expect" = yes ]; then
    assert_marker has_engine_doc_changes
    assert_jq '.runkon_version == "1.2.3-alpha"'
    assert_jq ".runkon_src == \"$FAKE_HOME/registry/src/idx\""
  else
    assert_no_markers
    assert_jq '.runkon_version == "" and .runkon_src == ""'
  fi
}
doc_case "docs/workflow/language.md triggers" yes docs/workflow/language.md
doc_case "a nested docs/workflow file triggers" yes docs/workflow/sub/x.md
doc_case "the Workflow Semantics brief triggers" yes .conductor/agents/review-workflow-semantics.md
doc_case "another agent brief does not" no .conductor/agents/review-security.md
doc_case "docs/VISION.md does not" no docs/VISION.md
doc_case "README.md does not" no README.md

case_begin "detect-engine-doc-changes: the locked version is used, not another package's"
git checkout -q -B docs origin/main
commit_file "$repo" Cargo.lock "$LOCK_BODY" "lock"
commit_file "$repo" docs/workflow/language.md x "doc"
run_script detect-engine-doc-changes.sh BASE_BRANCH=main "CARGO_HOME=$FAKE_HOME" "PATH=$DOC_STUB/bin:$PATH"
assert_jq '.runkon_version == "1.2.3-alpha"'
[ ! -f "$DOC_STUB/calls" ] || fail "cargo ran although the source was present"

case_begin "detect-engine-doc-changes: a missing source still emits the marker, after cargo fetch"
EMPTY_HOME=$(scratch_dir)
mkdir -p "$EMPTY_HOME/registry/src/idx"
rm -f "$DOC_STUB/calls"
run_script detect-engine-doc-changes.sh BASE_BRANCH=main "CARGO_HOME=$EMPTY_HOME" "PATH=$DOC_STUB/bin:$PATH"
assert_exit 0; assert_marker has_engine_doc_changes
assert_jq '.runkon_version == "1.2.3-alpha" and .runkon_src == ""'
assert_stderr_contains "not found"
grep -q '^fetch' "$DOC_STUB/calls" 2>/dev/null || fail "cargo fetch was not called"

case_begin "detect-engine-doc-changes: no Cargo.lock gives an empty version and still exits 0"
git checkout -q -B docs origin/main
commit_file "$repo" docs/workflow/language.md x "doc"
run_script detect-engine-doc-changes.sh BASE_BRANCH=main "CARGO_HOME=$FAKE_HOME" "PATH=$DOC_STUB/bin:$PATH"
assert_exit 0; assert_marker has_engine_doc_changes
assert_jq '.runkon_version == "" and .runkon_src == ""'

case_begin "detect-engine-doc-changes: a malformed Cargo.lock version is dropped, the marker still fires"
git checkout -q -B docs origin/main
BAD_VERSION='../../x 1.0 0 injected'
commit_file "$repo" Cargo.lock "$(printf '[[package]]\nname = "runkon-flow"\nversion = "%s"\n' "$BAD_VERSION")" "lock"
commit_file "$repo" docs/workflow/language.md x "doc"
rm -f "$DOC_STUB/calls"
run_script detect-engine-doc-changes.sh BASE_BRANCH=main "CARGO_HOME=$FAKE_HOME" "PATH=$DOC_STUB/bin:$PATH"
assert_exit 0; assert_marker has_engine_doc_changes
assert_jq '.runkon_version == "" and .runkon_src == ""'
assert_stdout_not_contains "injected"
assert_stdout_not_contains "../../x"
assert_stderr_contains "malformed"

# --- review-setting-names, declared in conductor-ai's pipeline.toml (#4500) ---
# A scratch repo whose origin/main holds a copy of the real .conductor/pipeline.toml, so an edit to
# the declared paths is tested, not a copy of them.
names_repo=$(scratch_repo)
commit_file "$names_repo" README.md base base
commit_file "$names_repo" .conductor/pipeline.toml "$(cat "$REPO_ROOT/.conductor/pipeline.toml")" config
git -C "$names_repo" update-ref refs/remotes/origin/main HEAD
cd "$names_repo" || die "cd failed"

names_case() { # FILE...: a feature branch that commits only these files, reviewed in full
  git checkout -q -B names origin/main
  local f
  for f in "$@"; do commit_file "$names_repo" "$f" x "add $f"; done
  run_script detect-declared-reviewers.sh BASE_BRANCH=main SCOPE=full
}

for f in \
  conductor-base/src/config.rs \
  conductor-core/src/pipeline/review_state/x.rs \
  conductor-verify/src/pipeline/verify_config.rs \
  conductor-base/src/queue_settings.rs \
  conductor-base/src/watch_modes.rs \
  .conductor/scripts/lib-verify-config.sh; do
  case_begin "review-setting-names: a diff touching $f selects it"
  names_case "$f"
  assert_exit 0
  assert_marker run_review_setting_names
  assert_context_contains "review-setting-names ($f)"
done

case_begin "review-setting-names: a diff touching none of its paths doesn't select it"
names_case conductor-core/src/queue/watch/other.rs conductor-base/src/configs.rs docs/setting-names.md
assert_exit 0
assert_no_marker run_review_setting_names

finish

#!/usr/bin/env bash
# scripts/release/bump.sh against a scratch repo holding a dependency-free Cargo workspace.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v cargo >/dev/null 2>&1 || die "cargo is required"

PLUGIN=plugin/.claude-plugin/plugin.json
BASE=pipeline/base.toml
BUMP="$REPO_ROOT/scripts/release/bump.sh"

# new_workspace — scratch repo at 0.1.0 with one commit; cd into it.
new_workspace() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  printf '[workspace]\nmembers = ["a"]\nresolver = "2"\n\n[workspace.package]\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
  mkdir -p a/src "$(dirname "$PLUGIN")" pipeline
  printf '# the base\nversion = "0.1.0"\nexclude = []\n' > "$BASE"
  printf '[package]\nname = "a"\nversion.workspace = true\nedition.workspace = true\n' > a/Cargo.toml
  : > a/src/lib.rs
  printf '{\n  "name": "scratch",\n  "version": "0.1.0"\n}\n' > "$PLUGIN"
  printf 'target\n' > .gitignore
  cargo generate-lockfile --offline >/dev/null 2>&1 || die "cargo generate-lockfile failed"
  printf 'other\n' > other.txt
  git add -A
  git commit -q -m init
}

run_bump() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(bash "$BUMP" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

EXPECTED_FILES=$(printf '%s\n' Cargo.lock Cargo.toml "$PLUGIN" "$BASE" | LC_ALL=C sort)

case_begin "commits only the four files as 'release: X.Y.Z' and prints the push command"
new_workspace
run_bump 0.2.0
assert_exit 0
assert_eq "release: 0.2.0" "$(git log -1 --format=%s)" "subject"
assert_eq "$EXPECTED_FILES" "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"
assert_eq "" "$(git status --porcelain)" "tree status"
assert_stdout_contains "git push origin HEAD:release/0.2.0"
assert_eq 'version = "0.2.0"' "$(grep '^version' "$BASE")" "pipeline base version"
assert_eq "# the base" "$(head -1 "$BASE")" "base.toml comment kept"

case_begin "a workspace crate another one uses by path: both get the new version in Cargo.lock (#4709)"
new_workspace
mkdir -p b/src
printf '[package]\nname = "b"\nversion.workspace = true\nedition.workspace = true\n' > b/Cargo.toml
: > b/src/lib.rs
printf '\n[dependencies]\nb = { path = "../b" }\n' >> a/Cargo.toml
sed 's/members = \["a"\]/members = ["a", "b"]/' Cargo.toml > Cargo.toml.new && mv Cargo.toml.new Cargo.toml
cargo generate-lockfile --offline >/dev/null 2>&1 || die "cargo generate-lockfile failed"
git add -A
git commit -q -m "a second crate"
assert_eq "a 0.1.0 b 0.1.0" "$(awk -F'"' '/^(name|version) = / { print $2 }' Cargo.lock | xargs)" "versions before"
run_bump 0.2.0
assert_exit 0
assert_eq "a 0.2.0 b 0.2.0" "$(awk -F'"' '/^(name|version) = / { print $2 }' Cargo.lock | xargs)" "versions after"
assert_eq "$EXPECTED_FILES" "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"

case_begin "--no-commit leaves HEAD alone and prints the commit command"
new_workspace
head=$(git rev-parse HEAD)
run_bump --no-commit 0.2.0
assert_exit 0
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "$EXPECTED_FILES" "$(git diff --name-only | LC_ALL=C sort)" "modified files"
assert_eq "" "$(git diff --cached --name-only)" "staged files"
assert_stdout_contains 'git commit -m "release: 0.2.0"'

case_begin "--no-commit after the version works too"
new_workspace
head=$(git rev-parse HEAD)
run_bump 0.2.0 --no-commit
assert_exit 0
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"

case_begin "something staged: exit 1, names the file, nothing edited"
new_workspace
head=$(git rev-parse HEAD)
echo change >> other.txt
git add other.txt
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "other.txt"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git diff --name-only)" "unstaged edits"

case_begin "unstaged change to another file stays out of the commit"
new_workspace
echo change >> other.txt
run_bump 0.2.0
assert_exit 0
assert_eq "$EXPECTED_FILES" "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"
assert_eq " M other.txt" "$(git status --porcelain)" "tree status"

case_begin "pipeline/base.toml at another version: exit 1, nothing edited"
new_workspace
printf 'version = "0.0.9"\n' > "$BASE"
git commit -q -am "base drift"
head=$(git rev-parse HEAD)
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "$BASE"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "--remake is gone: exit 2, says why"
new_workspace
run_bump 0.2.0
head=$(git rev-parse HEAD)
run_bump --remake 0.2.0
assert_exit 2
assert_stderr_contains "--remake was removed"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"

case_begin "at the current version after a late change: exit 1, prints the redo steps, and they work"
new_workspace
run_bump 0.2.0
release=$(git rev-parse --short HEAD)
echo late >> other.txt
git commit -q -am "late change"
head=$(git rev-parse HEAD)
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "already at 0.2.0"
assert_stderr_contains "git rebase --onto $release~1 $release"
assert_stderr_contains "git push --force-with-lease origin HEAD:release/0.2.0"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
git rebase -q --onto "$release~1" "$release" >/dev/null 2>&1 || fail "the printed rebase failed"
run_bump 0.2.0
assert_exit 0
assert_eq "release: 0.2.0" "$(git log -1 --format=%s)" "subject"
assert_eq "late change" "$(git log -1 --format=%s HEAD~1)" "late change kept, before the release commit"
assert_eq "1" "$(git log --format=%s | grep -cxF 'release: 0.2.0')" "release commits"

case_begin "at the current version with HEAD the release commit: exit 1, no redo steps"
new_workspace
run_bump 0.2.0
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "already at 0.2.0"
case "$STDERR" in *"git rebase"*) fail "stderr has redo steps: $STDERR" ;; esac

RAISE_LINE='# Raise it to "0.2.0" with the 0.2.0 release: a script calls a new subcommand.'
RAISED_LINE='# Set to "0.2.0" since the 0.2.0 release: a script calls a new subcommand.'

case_begin "base.toml asks for min_conductor at this version: the release commit raises it and rewords the line"
new_workspace
printf '%s\nmin_conductor = "0.1.0"\n' "$RAISE_LINE" >> "$BASE"
git commit -q -am "note"
count=$(git rev-list --count HEAD)
run_bump 0.2.0
assert_exit 0
assert_eq "$((count + 1))" "$(git rev-list --count HEAD)" "one new commit"
assert_eq "release: 0.2.0" "$(git log -1 --format=%s)" "subject"
assert_eq "$EXPECTED_FILES" "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"
assert_eq "" "$(git status --porcelain)" "tree status"
assert_eq 'version = "0.2.0"' "$(grep '^version' "$BASE")" "pipeline base version"
assert_eq 'min_conductor = "0.2.0"' "$(grep '^min_conductor' "$BASE")" "min_conductor"
assert_eq "$RAISED_LINE" "$(grep 'since the 0.2.0 release' "$BASE")" "reworded line"
assert_eq "0" "$(grep -c 'Raise it to' "$BASE")" "no raise line left"
assert_stdout_contains "raised min_conductor 0.1.0 -> 0.2.0"

case_begin "--no-commit with a raise: the edits land in the tree, HEAD stays"
new_workspace
printf '%s\nmin_conductor = "0.1.0"\n' "$RAISE_LINE" >> "$BASE"
git commit -q -am "note"
head=$(git rev-parse HEAD)
run_bump --no-commit 0.2.0
assert_exit 0
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "$EXPECTED_FILES" "$(git diff --name-only | LC_ALL=C sort)" "modified files"
assert_eq 'min_conductor = "0.2.0"' "$(grep '^min_conductor' "$BASE")" "min_conductor"
assert_eq "$RAISED_LINE" "$(grep 'since the 0.2.0 release' "$BASE")" "reworded line"

# waiting VERSION — verify.toml with a setting that waits for VERSION, committed.
VERIFY=.conductor/verify.toml
PIPELINE=.conductor/pipeline.toml
waiting() {
  mkdir -p .conductor
  printf 'crates = ["a"]\n# Needs a newer conductor.\n# Turn it on with the %s release: after_review = "quick"\n\n[features]\n' "$1" > "$VERIFY"
  git add -A
  git commit -q -m "a waiting setting"
}

case_begin "verify.toml has a setting for this version: the release commit turns it on (#4367)"
new_workspace
waiting 0.2.0
run_bump 0.2.0
assert_exit 0
assert_eq "$(printf '%s\n' "$EXPECTED_FILES" "$VERIFY" | LC_ALL=C sort)" \
  "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"
assert_eq "$(printf 'crates = ["a"]\n# Needs a newer conductor.\nafter_review = "quick"\n\n[features]')" "$(cat "$VERIFY")" "verify.toml"
assert_eq "" "$(git status --porcelain)" "tree status"
assert_stdout_contains 'turned on in .conductor/verify.toml: after_review = "quick"'

case_begin "verify.toml has a setting for another version: it stays off and out of the commit (#4367)"
for v in 0.3.0 0.2.0-rc.1 0.2.01; do
  new_workspace
  waiting "$v"
  before=$(cat "$VERIFY")
  run_bump 0.2.0
  assert_exit 0
  assert_eq "$EXPECTED_FILES" "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files ($v)"
  assert_eq "$before" "$(cat "$VERIFY")" "verify.toml ($v)"
done

case_begin "a waiting setting with an uncommitted verify.toml edit: exit 1, nothing else changes (#4367)"
new_workspace
waiting 0.2.0
echo "# edit" >> "$VERIFY"
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "uncommitted changes"
assert_eq " M $VERIFY" "$(git status --porcelain)" "tree status"

# renaming VERSION — verify.toml with a setting that gets its new name with VERSION, committed.
renaming() {
  mkdir -p .conductor
  printf 'crates = ["a"]\n# New name.\n# Rename it with the %s release: checks_after_review = "quick"\nafter_review = "quick"\n\n[features]\n' "$1" > "$VERIFY"
  git add -A
  git commit -q -m "a setting to rename"
}

case_begin "verify.toml has a rename for this version: the release commit replaces the old line (#4605)"
new_workspace
renaming 0.2.0
run_bump 0.2.0
assert_exit 0
assert_eq "$(printf '%s\n' "$EXPECTED_FILES" "$VERIFY" | LC_ALL=C sort)" \
  "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"
assert_eq "$(printf 'crates = ["a"]\n# New name.\nchecks_after_review = "quick"\n\n[features]')" "$(cat "$VERIFY")" "verify.toml"
assert_eq "" "$(git status --porcelain)" "tree status"
assert_stdout_contains 'renamed in .conductor/verify.toml: checks_after_review = "quick"'

case_begin "verify.toml has a rename and a setting to turn on for this version: both happen (#4605)"
new_workspace
mkdir -p .conductor
printf '# Turn it on with the 0.2.0 release: templates = "t"\n# Rename it with the 0.2.0 release: checks_after_review = "full"\nafter_review = "full"\n' > "$VERIFY"
git add -A && git commit -q -m both
run_bump 0.2.0
assert_exit 0
assert_eq "$(printf 'templates = "t"\nchecks_after_review = "full"')" "$(cat "$VERIFY")" "verify.toml"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "verify.toml has a rename for another version: the old line stays, out of the commit (#4605)"
for v in 0.3.0 0.2.0-rc.1; do
  new_workspace
  renaming "$v"
  before=$(cat "$VERIFY")
  run_bump 0.2.0
  assert_exit 0
  assert_eq "$EXPECTED_FILES" "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files ($v)"
  assert_eq "$before" "$(cat "$VERIFY")" "verify.toml ($v)"
done

case_begin "a rename marker with no setting under it: exit 1, nothing edited (#4605)"
for after in '' '\n' '\n\nafter_review = "quick"' '\n# a comment\nafter_review = "quick"' '\n[features]\nafter_review = "quick"'; do
  new_workspace
  mkdir -p .conductor
  printf "crates = [\"a\"]\n# Rename it with the 0.2.0 release: checks_after_review = \"quick\"${after}" > "$VERIFY"
  git add -A && git commit -q -m "a marker"
  head_before=$(git rev-parse HEAD)
  run_bump 0.2.0
  assert_exit 1
  assert_stderr_contains "must be directly above the setting it renames; nothing edited"
  assert_eq "" "$(git status --porcelain)" "tree status ($after)"
  assert_eq "$head_before" "$(git rev-parse HEAD)" "HEAD ($after)"
done

case_begin "pipeline.toml has a rename of two lines for this version: both become the setting (#4629)"
new_workspace
mkdir -p .conductor
printf '[queue.agent]\nretry = true\n# Rename it with the 0.2.0 release: fixes = { attempts = 1, longest = "1h" }\nfix_attempts = 1\nfix_hours = 1\n\n[ci]\nruns_on_prs = false\n' > "$PIPELINE"
git add -A && git commit -q -m "a setting to rename"
run_bump 0.2.0
assert_exit 0
assert_eq "$(printf '%s\n' "$EXPECTED_FILES" "$PIPELINE" | LC_ALL=C sort)" \
  "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"
assert_eq "$(printf '[queue.agent]\nretry = true\nfixes = { attempts = 1, longest = "1h" }\n\n[ci]\nruns_on_prs = false')" "$(cat "$PIPELINE")" "pipeline.toml"
assert_eq "" "$(git status --porcelain)" "tree status"
assert_stdout_contains 'renamed in .conductor/pipeline.toml: fixes = { attempts = 1, longest = "1h" }'

case_begin "a rename marker over lines that end at a table header or the end of the file: only those go (#4629)"
new_workspace
mkdir -p .conductor
printf '[a]\n# Rename it with the 0.2.0 release: x = 1\ny = 1\nz = 1\n[b]\nw = 1\n# Rename it with the 0.2.0 release: v = 2\nu = 2\n' > "$PIPELINE"
printf '# Rename it with the 0.2.0 release: checks_after_review = "quick"\nafter_review = "quick"\n' > "$VERIFY"
git add -A && git commit -q -m "settings to rename"
run_bump 0.2.0
assert_exit 0
assert_eq "$(printf '[a]\nx = 1\n[b]\nw = 1\nv = 2')" "$(cat "$PIPELINE")" "pipeline.toml"
assert_eq 'checks_after_review = "quick"' "$(cat "$VERIFY")" "verify.toml"
assert_eq "$(printf '%s\n' "$EXPECTED_FILES" "$PIPELINE" "$VERIFY" | LC_ALL=C sort)" \
  "$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)" "files"

case_begin "a pipeline.toml rename marker with no setting under it: exit 1, nothing edited (#4629)"
new_workspace
mkdir -p .conductor
printf '[queue.agent]\n# Rename it with the 0.2.0 release: fixes = "none"\n\nretry = true\n' > "$PIPELINE"
git add -A && git commit -q -m "a marker"
head_before=$(git rev-parse HEAD)
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "in .conductor/pipeline.toml must be directly above the setting it renames; nothing edited"
assert_eq "" "$(git status --porcelain)" "tree status"
assert_eq "$head_before" "$(git rev-parse HEAD)" "HEAD"

case_begin "min_conductor already at the new version with the line: exit 0, the line is reworded"
new_workspace
printf '%s\nmin_conductor = "0.2.0"\n' "$RAISE_LINE" >> "$BASE"
git commit -q -am "note"
run_bump 0.2.0
assert_exit 0
assert_eq "release: 0.2.0" "$(git log -1 --format=%s)" "subject"
assert_eq 'min_conductor = "0.2.0"' "$(grep '^min_conductor' "$BASE")" "min_conductor"
assert_eq "$RAISED_LINE" "$(grep 'since the 0.2.0 release' "$BASE")" "reworded line"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "min_conductor above the new version, no line: exit 1, nothing edited"
new_workspace
printf 'min_conductor = "0.3.0"\n' >> "$BASE"
git commit -q -am "min"
head=$(git rev-parse HEAD)
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "min_conductor 0.3.0 is above 0.2.0"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "min_conductor above the new version, with its own raise line: exit 1, nothing edited"
new_workspace
printf '# Raise it to "0.3.0" with the 0.3.0 release.\nmin_conductor = "0.3.0"\n' >> "$BASE"
git commit -q -am "min"
head=$(git rev-parse HEAD)
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "min_conductor 0.3.0 is above 0.2.0"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "min_conductor compares per component: 0.10.0 is above 0.9.0"
new_workspace
printf 'min_conductor = "0.10.0"\n' >> "$BASE"
git commit -q -am "min"
head=$(git rev-parse HEAD)
run_bump 0.9.0
assert_exit 1
assert_stderr_contains "min_conductor 0.10.0 is above 0.9.0"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "min_conductor compares the whole version: 0.24.0 is above 0.24.0-alpha (#4294)"
new_workspace
printf 'min_conductor = "0.24.0"\n' >> "$BASE"
git commit -q -am "min"
head=$(git rev-parse HEAD)
run_bump 0.24.0-alpha
assert_exit 1
assert_stderr_contains "min_conductor 0.24.0 is above 0.24.0-alpha"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "min_conductor below a pre-release: 0.23.0 lets 0.24.0-alpha through (#4294)"
new_workspace
printf 'min_conductor = "0.23.0"\n' >> "$BASE"
git commit -q -am "min"
run_bump 0.24.0-alpha
assert_exit 0
assert_eq "release: 0.24.0-alpha" "$(git log -1 --format=%s)" "subject"
assert_eq 'version = "0.24.0-alpha"' "$(grep '^version' "$BASE")" "pipeline base version keeps the suffix"

case_begin "a raise line with an uncommitted base.toml edit: exit 1, nothing else changes"
new_workspace
printf '%s\nmin_conductor = "0.1.0"\n' "$RAISE_LINE" >> "$BASE"
git commit -q -am "note"
head=$(git rev-parse HEAD)
echo '# local edit' >> "$BASE"
before=$(cat "$BASE")
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "uncommitted changes"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "$before" "$(cat "$BASE")" "base.toml untouched"
assert_eq " M $BASE" "$(git status --porcelain)" "tree status"

case_begin "a raise line with no min_conductor: exit 1, nothing edited"
new_workspace
printf '%s\n' "$RAISE_LINE" >> "$BASE"
git commit -q -am "note"
head=$(git rev-parse HEAD)
run_bump 0.2.0
assert_exit 1
assert_stderr_contains "no min_conductor"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq "" "$(git status --porcelain)" "tree status"

case_begin "a min_conductor note for another version doesn't stop the bump"
new_workspace
printf '# Raise it to "0.3.0" with the 0.3.0 release.\nmin_conductor = "0.1.0"\n' >> "$BASE"
git commit -q -am "note"
run_bump 0.2.0
assert_exit 0
assert_eq '# Raise it to "0.3.0" with the 0.3.0 release.' "$(grep 'Raise it to' "$BASE")" "line unchanged"
assert_eq 'min_conductor = "0.1.0"' "$(grep '^min_conductor' "$BASE")" "min_conductor unchanged"

# expect_unpublished ENTRY... — commit the fixture, bump, and check the refusal: every ENTRY on the
# one `error:` line, and nothing committed or edited.
expect_unpublished() {
  local head entry line
  git add -A
  git commit -q -m "fixture"
  head=$(git rev-parse HEAD)
  run_bump 0.2.0
  assert_exit 1
  assert_eq "1" "$(printf '%s\n' "$STDERR" | grep -c '^error:')" "error lines"
  line=$(printf '%s\n' "$STDERR" | grep '^error:')
  for entry in "$@" "Move onto published crates first"; do
    case "$line" in
      *"$entry"*) ;;
      *) fail "the error line does not contain [$entry]; stderr: $STDERR" ;;
    esac
  done
  assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
  assert_eq "" "$(git status --porcelain)" "tree status"
}

# Nothing is fetched before the refusal, so the URL needn't resolve.
GIT_URL=https://example.invalid/runkon

case_begin "a [patch.crates-io] in Cargo.toml: exit 1, names the entry, nothing edited"
new_workspace
printf '\n[patch.crates-io]\nrunkon-flow = { git = "%s", branch = "next", features = [\n  "x",\n] }\n' "$GIT_URL" >> Cargo.toml
expect_unpublished "[patch.crates-io] runkon-flow in Cargo.toml"

case_begin "a [patch.crates-io.NAME] table in Cargo.toml: exit 1, names the table"
new_workspace
printf '\n[patch.crates-io.runkon-flow]\ngit = "%s"\nbranch = "next"\n' "$GIT_URL" >> Cargo.toml
expect_unpublished "[patch.crates-io.runkon-flow] in Cargo.toml"

case_begin "a [patch.crates-io] in .cargo/config.toml: exit 1, names the entry, nothing edited"
new_workspace
mkdir -p .cargo
printf '[patch.crates-io]\nrunkon-flow = { git = "%s", branch = "next" }\n' "$GIT_URL" > .cargo/config.toml
expect_unpublished "[patch.crates-io] runkon-flow in .cargo/config.toml"

case_begin "a git dependency on a branch, in a table over several lines: exit 1, names it"
new_workspace
printf '\n[dependencies.runkon-flow]\ngit = "%s"\ndefault-features = false\nbranch = "release/next"\n' "$GIT_URL" >> a/Cargo.toml
expect_unpublished "runkon-flow (git $GIT_URL, branch release/next) in a/Cargo.toml"

case_begin "a git dependency with no pin: exit 1, names it, nothing edited"
new_workspace
printf '\n[dev-dependencies]\nrunkon-flow = { git = "%s" }\n' "$GIT_URL" >> a/Cargo.toml
expect_unpublished "runkon-flow (git $GIT_URL, no tag or rev, so its default branch) in a/Cargo.toml"

case_begin "several unpublished crates: all on one error line, without the pinned one"
new_workspace
mkdir -p .cargo
printf '\n[patch.crates-io]\np1 = { git = "%s" }\n' "$GIT_URL" >> Cargo.toml
printf '[patch.crates-io]\np2 = { git = "%s" }\n' "$GIT_URL" > .cargo/config.toml
printf '\n[dependencies]\nd1 = { git = "%s", branch = "next" }\nd2 = { git = "%s" }\npinned = { git = "%s", tag = "v1" }\n' \
  "$GIT_URL" "$GIT_URL" "$GIT_URL" >> a/Cargo.toml
expect_unpublished "[patch.crates-io] p1 in Cargo.toml" "[patch.crates-io] p2 in .cargo/config.toml" \
  "d1 (git $GIT_URL, branch next) in a/Cargo.toml" \
  "d2 (git $GIT_URL, no tag or rev, so its default branch) in a/Cargo.toml"
case "$STDERR" in *pinned\ \(git*) fail "the tag-pinned dependency is refused: $STDERR" ;; esac

# The bump goes on to refresh the lockfile for a pinned dependency, so this one must resolve: a
# crate in a local git repo, fetched into a scratch CARGO_HOME.
PIN_REPO=$(scratch_repo)
mkdir -p "$PIN_REPO/src"
: > "$PIN_REPO/src/lib.rs"
commit_file "$PIN_REPO" Cargo.toml "$(printf '[package]\nname = "pinned"\nversion = "1.0.0"\nedition = "2021"')" "init"
git -C "$PIN_REPO" tag --no-sign v1 || die "git tag failed"
PIN_REV=$(git -C "$PIN_REPO" rev-parse HEAD)
PIN_CARGO_HOME=$(scratch_dir)

for pin in "tag = \"v1\"" "rev = \"$PIN_REV\""; do
  case_begin "a git dependency pinned with ${pin%% *}: the bump goes through"
  new_workspace
  printf '\n[dependencies]\npinned = { git = "file://%s", %s }\n' "$PIN_REPO" "$pin" >> a/Cargo.toml
  CARGO_HOME="$PIN_CARGO_HOME" cargo generate-lockfile >/dev/null 2>&1 || die "cargo generate-lockfile failed"
  git add -A
  git commit -q -m "pinned dependency"
  CARGO_HOME="$PIN_CARGO_HOME" run_bump 0.2.0
  assert_exit 0
  assert_eq "release: 0.2.0" "$(git log -1 --format=%s)" "subject"
  assert_eq "" "$(git status --porcelain)" "tree status"
done

case_begin "bad flag: exit 2"
new_workspace
run_bump --bogus 0.2.0
assert_exit 2

case_begin "missing version: exit 2"
new_workspace
run_bump --no-commit
assert_exit 2

case_begin "two versions: exit 2"
new_workspace
run_bump 0.2.0 0.3.0
assert_exit 2

finish

#!/usr/bin/env bash
# Version bump and the `release: X.Y.Z` commit.
#
# Usage:
#   scripts/release/bump.sh [--no-commit] [--remake] <version>
#     e.g. scripts/release/bump.sh 0.18.1
#
# Edits `[workspace.package] version` in the root Cargo.toml and `"version"` in
# plugin/.claude-plugin/plugin.json (plugin_tests fails when the two differ) and `version`
# in pipeline/base.toml (the pipeline base's version, packaged by the Release workflow), then
# runs `cargo update -w --offline` to refresh Cargo.lock. Then it checks:
#   1. Cargo.lock equals the old lockfile with only the `version` line of each workspace
#      package (a [[package]] with no `source`) changed. Any other change, such as a
#      third-party dependency moving, fails the script.
#   2. Neither Cargo.toml's [workspace.package], plugin.json nor pipeline/base.toml still has
#      the old version.
#
# When the checks pass it commits exactly those four files (Cargo.toml, Cargo.lock,
# plugin.json, pipeline/base.toml) as `release: X.Y.Z`, verifies the commit's subject and file list (finish.sh
# and the Release workflow key on the subject), and prints
# `git push origin HEAD:release/X.Y.Z` without running it. --no-commit stops before the
# commit, leaving the edits in the working tree, and prints the commit command.
#
# Refuses to run if the files it edits have uncommitted changes, or if anything is staged.
# Unstaged changes to other files are fine; they stay out of the commit. If a check fails
# the edits are left in place for inspection and the undo command is printed.
#
# --remake X.Y.Z re-stamps a release after a change landed on top of its `release: X.Y.Z`
# commit, so the release commit is the branch's last again without a revert or force push.
# It requires Cargo.toml's [workspace.package], plugin.json and pipeline/base.toml to be at
# X.Y.Z already, an earlier `release: X.Y.Z` commit in HEAD's history (one this script
# validated), HEAD not to be that commit, and nothing staged. It then makes an empty
# `release: X.Y.Z` commit: the version files are already right, and finish.sh and the
# Release workflow match on the subject and use the newest such commit. It edits nothing and
# does not run cargo update. --no-commit prints the commit command instead.
# Ported from runkon/runkon's scripts/release/bump.sh.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

usage() {
  echo "usage: $0 [--no-commit] [--remake] <version>   (e.g. 0.18.1)" >&2
  exit 2
}

commit=1
remake=0
new=""
for arg in "$@"; do
  case $arg in
    --no-commit) commit=0 ;;
    --remake) remake=1 ;;
    -*) usage ;;
    *) [[ -z $new ]] || usage; new=$arg ;;
  esac
done
[[ -n $new ]] || usage
if [[ ! $new =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "invalid version '$new': expected X.Y.Z or X.Y.Z-suffix (e.g. 0.18.1)" >&2
  exit 2
fi

plugin=plugin/.claude-plugin/plugin.json
base=pipeline/base.toml

old=$(awk '
  /^\[/ { in_pkg = ($0 == "[workspace.package]"); next }
  in_pkg && /^version = "/ { v = $0; sub(/^version = "/, "", v); sub(/".*$/, "", v); print v; exit }
' Cargo.toml)
[[ -n $old ]] || { echo "error: no version found in [workspace.package] of Cargo.toml" >&2; exit 1; }
plugin_old=$(jq -r .version "$plugin")
base_old=$(sed -n 's/^version = "\(.*\)"[[:space:]]*$/\1/p' "$base" | head -1)

if [[ $remake -eq 1 ]]; then
  # A remake re-stamps a release whose files are all at X.Y.Z already.
  stale=0
  for pair in "Cargo.toml:$old" "$plugin:$plugin_old" "$base:$base_old"; do
    if [[ ${pair#*:} != "$new" ]]; then
      echo "error: ${pair%%:*} is at '${pair#*:}', not $new; --remake needs every version file at $new" >&2
      stale=1
    fi
  done
  if [[ $stale -eq 1 ]]; then
    echo "       a version still below $new needs a normal bump first: $0 $new" >&2
    exit 1
  fi
else
  if [[ $old == "$new" ]]; then
    echo "error: already at $new" >&2
    echo "       if a change landed after the release commit, remake it with --remake $new" >&2
    exit 1
  fi

  if [[ $plugin_old != "$old" ]]; then
    echo "error: $plugin is at $plugin_old but Cargo.toml is at $old; fix that first" >&2
    exit 1
  fi

  if [[ $base_old != "$old" ]]; then
    echo "error: $base is at '$base_old' but Cargo.toml is at $old; fix that first" >&2
    exit 1
  fi
fi

files=(Cargo.toml Cargo.lock "$plugin" "$base")
if ! git diff --quiet HEAD -- "${files[@]}"; then
  echo "error: uncommitted changes in files this script edits; commit or revert them first:" >&2
  git diff --name-only HEAD -- "${files[@]}" | sed 's/^/  /' >&2
  exit 1
fi

if ! git diff --cached --quiet; then
  echo "error: changes are staged; commit or unstage them first (the release commit holds only the version files):" >&2
  git diff --cached --name-only | sed 's/^/  /' >&2
  exit 1
fi

if [[ $remake -eq 1 ]]; then
  # Read git log to the end (awk, not grep -q / head) so pipefail never sees a SIGPIPE.
  previous=$(git log --format='%h %s' HEAD | awk -v s="release: $new" '
    !found { h = $1; sub(/^[^ ]* /, ""); if ($0 == s) { found = 1; print h } }
  ')
  if [[ -z $previous ]]; then
    echo "error: no 'release: $new' commit in HEAD's history; nothing to remake (run a normal bump: $0 $new)" >&2
    exit 1
  fi
  if [[ $(git log -1 --format=%s) == "release: $new" ]]; then
    echo "error: HEAD is already the release commit 'release: $new'; nothing to remake" >&2
    exit 1
  fi

  if [[ $commit -eq 0 ]]; then
    echo "commit: git commit --allow-empty -m \"release: $new\""
    exit 0
  fi

  if ! git commit -q --allow-empty -m "release: $new"; then
    echo "error: git commit failed" >&2
    exit 1
  fi

  # The Release workflow and finish.sh match on the subject; check what was committed.
  subject=$(git log -1 --format=%s)
  committed=$(git diff-tree --no-commit-id --name-only -r HEAD)
  if [[ $subject != "release: $new" || -n $committed ]]; then
    echo "error: HEAD is not the expected empty release commit (subject: '$subject'; files: $(echo $committed))" >&2
    echo "undo: git reset --soft HEAD~1" >&2
    exit 1
  fi

  git show --stat --format='%h %s' HEAD
  echo "remade release commit $new (previous: $previous)"
  echo "next: git push origin HEAD:release/$new"
  exit 0
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cp Cargo.lock "$tmp/Cargo.lock.orig"
undo="git checkout -- ${files[*]}"
undo_staged="git reset -q -- ${files[*]} && git checkout -- ${files[*]}"

# Cargo.toml: only the [workspace.package] version line.
awk -v old="$old" -v new="$new" '
  /^\[/ { sect = $0 }
  { if (sect == "[workspace.package]" && $0 == "version = \"" old "\"") $0 = "version = \"" new "\""; print }
' Cargo.toml > "$tmp/out"
cat "$tmp/out" > Cargo.toml   # keeps the file's mode
if ! grep -qxF "version = \"$new\"" Cargo.toml; then
  echo "error: failed to rewrite [workspace.package] version in Cargo.toml" >&2
  echo "undo: $undo" >&2
  exit 1
fi

# plugin.json: only the top-level "version" line, keeping the file's formatting.
awk -v old="$old" -v new="$new" '
  !done && $0 ~ "^  \"version\": \"" old "\"" { sub("\"" old "\"", "\"" new "\""); done = 1 }
  { print }
' "$plugin" > "$tmp/out"
cat "$tmp/out" > "$plugin"
if [[ $(jq -r .version "$plugin") != "$new" ]]; then
  echo "error: failed to rewrite \"version\" in $plugin" >&2
  echo "undo: $undo" >&2
  exit 1
fi

# pipeline/base.toml: only the top-level `version` line.
awk -v old="$old" -v new="$new" '
  !done && $0 == "version = \"" old "\"" { $0 = "version = \"" new "\""; done = 1 }
  { print }
' "$base" > "$tmp/out"
cat "$tmp/out" > "$base"
if ! grep -qxF "version = \"$new\"" "$base"; then
  echo "error: failed to rewrite version in $base" >&2
  echo "undo: $undo" >&2
  exit 1
fi

if ! cargo update -w --offline > "$tmp/cargo.log" 2>&1; then
  cat "$tmp/cargo.log" >&2
  echo "error: cargo update -w --offline failed (--offline needs the crates.io index cached; any earlier build fills it)" >&2
  echo "undo: $undo" >&2
  exit 1
fi

# Check 1: Cargo.lock == old lockfile with only workspace packages' versions bumped.
awk -v old="$old" -v new="$new" '
  function flush(   i) {
    for (i = 1; i <= n; i++) {
      if (!has_source && buf[i] == "version = \"" old "\"") buf[i] = "version = \"" new "\""
      print buf[i]
    }
    n = 0; has_source = 0
  }
  /^\[\[package\]\]$/ { flush() }
  { buf[++n] = $0; if ($0 ~ /^source = /) has_source = 1 }
  END { flush() }
' "$tmp/Cargo.lock.orig" > "$tmp/Cargo.lock.expected"

if ! diff -u "$tmp/Cargo.lock.expected" Cargo.lock > "$tmp/lock.diff"; then
  cat "$tmp/lock.diff" >&2
  echo "error: Cargo.lock changed beyond the workspace crates' own version lines (diff above, expected -> actual)." >&2
  echo "       Most likely a third-party dependency moved. Packages involved:" >&2
  awk '
    /^[-+ ]name = / { gsub(/^[-+ ]name = "|"$/, ""); last = $0 }
    /^[-+][^-+]/ || /^[-+]$/ { if (last != "" && !(last in seen)) { seen[last] = 1; print "  " last } }
  ' "$tmp/lock.diff" >&2
  echo "undo: $undo" >&2
  exit 1
fi

# Check 2: no stale old version where the bump owns it.
if awk -v old="$old" '/^\[/ { p = ($0 == "[workspace.package]") } p && $0 == "version = \"" old "\""' Cargo.toml | grep -q . \
  || [[ $(jq -r .version "$plugin") == "$old" ]] \
  || grep -qxF "version = \"$old\"" "$base"; then
  echo "error: Cargo.toml [workspace.package], $plugin or $base still has $old" >&2
  echo "undo: $undo" >&2
  exit 1
fi

echo "bumped $old -> $new"

if [[ $commit -eq 0 ]]; then
  git diff --stat HEAD -- "${files[@]}"
  echo "commit: git add -- ${files[*]} && git commit -m \"release: $new\""
  exit 0
fi

git add -- "${files[@]}"
if ! git commit -q -m "release: $new"; then
  echo "error: git commit failed" >&2
  echo "undo: $undo_staged" >&2
  exit 1
fi

# The Release workflow and finish.sh match on the subject; check what was committed.
subject=$(git log -1 --format=%s)
committed=$(git diff-tree --no-commit-id --name-only -r HEAD | LC_ALL=C sort)
expected=$(printf '%s\n' "${files[@]}" | LC_ALL=C sort)
if [[ $subject != "release: $new" || $committed != "$expected" ]]; then
  echo "error: HEAD is not the expected release commit (subject: '$subject'; files: $(echo $committed))" >&2
  echo "undo: git reset --soft HEAD~1, then $undo_staged" >&2
  exit 1
fi

git show --stat --format='%h %s' HEAD
echo "next: git push origin HEAD:release/$new"

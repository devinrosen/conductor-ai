#!/usr/bin/env bash
# Version bump and the `release: X.Y.Z` commit.
#
# Usage:
#   scripts/release/bump.sh [--no-commit] <version>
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
# A change that must land after the release commit: drop the release commit (keeping the
# change), then run this script again, and force-push the release branch before its PR
# merges. A plain run at the version the files already have says how. There is no empty
# re-stamp commit: GitHub's rebase-merge drops empty commits, so the Release workflow
# would not run (#3885).
#
# pipeline/base.toml can ask for `min_conductor` to go up with a release, with a comment
# line `Raise it to "X.Y.Z" with the X.Y.Z release` (the phrase on one line). A bump to X.Y.Z
# then makes the raise in the release commit: it sets `min_conductor = "X.Y.Z"` and rewords
# the phrase to `Set to "X.Y.Z" since the X.Y.Z release`, keeping the rest of the line (the
# reason). Raising it in an earlier commit would fail the release tests, which package the
# base before the bump, since package-base.sh refuses a min_conductor above `version` (#4013).
# A line naming another version is left as it is. A min_conductor above X.Y.Z refuses, with
# or without the line.
# Ported from runkon/runkon's scripts/release/bump.sh.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

usage() {
  echo "usage: $0 [--no-commit] <version>   (e.g. 0.18.1)" >&2
  exit 2
}

commit=1
new=""
for arg in "$@"; do
  case $arg in
    --no-commit) commit=0 ;;
    --remake)
      echo "error: --remake was removed (#3885): its empty commit is dropped by the release PR's rebase-merge." >&2
      echo "       Drop the release commit and bump again: run $0 <version> for the steps." >&2
      exit 2 ;;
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

if [[ $old == "$new" ]]; then
  echo "error: already at $new" >&2
  # Read git log to the end (awk, not grep -q / head) so pipefail never sees a SIGPIPE.
  previous=$(git log --format='%h %s' HEAD | awk -v s="release: $new" '
    !found { h = $1; sub(/^[^ ]* /, ""); if ($0 == s) { found = 1; print h } }
  ')
  if [[ -n $previous && $(git log -1 --format=%s) != "release: $new" ]]; then
    echo "       A change landed after the release commit $previous. To make the release commit last again:" >&2
    echo "         git rebase --onto $previous~1 $previous   # drop it, keep the later commits" >&2
    echo "         $0 $new" >&2
    echo "         git push --force-with-lease origin HEAD:release/$new   # before the release PR merges" >&2
  fi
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

# min_conductor: never above the new version (package-base.sh refuses that), and raised by
# this commit when base.toml asks for it (#3885, #4013). Read-only; nothing is edited yet.
min_now=$(sed -n 's/^min_conductor = "\(.*\)"[[:space:]]*$/\1/p' "$base" | head -1)
if [[ -n $min_now ]]; then
  if [[ ! $min_now =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "error: invalid min_conductor '$min_now' in $base: expected X.Y.Z" >&2
    exit 1
  fi
  # Numeric, per-component comparison with the X.Y.Z core of the new version, as in
  # package-base.sh (sort -V differs between GNU and BSD).
  IFS=. read -r min_a min_b min_c <<< "$min_now"
  IFS=. read -r new_a new_b new_c <<< "${new%%-*}"
  above=
  if (( 10#$min_a != 10#$new_a )); then
    (( 10#$min_a > 10#$new_a )) && above=1
  elif (( 10#$min_b != 10#$new_b )); then
    (( 10#$min_b > 10#$new_b )) && above=1
  elif (( 10#$min_c > 10#$new_c )); then
    above=1
  fi
  if [[ -n $above ]]; then
    echo "error: $base's min_conductor $min_now is above $new; lower it or bump to a later version" >&2
    exit 1
  fi
fi
raise_phrase="Raise it to \"$new\" with the $new release"
raised_phrase="Set to \"$new\" since the $new release"
raise=0
if grep -qF "$raise_phrase" "$base"; then
  if [[ -z $min_now ]]; then
    echo "error: $base says to raise min_conductor to $new with this release, but has no min_conductor = \"X.Y.Z\" line; add one first" >&2
    exit 1
  fi
  raise=1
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

# pipeline/base.toml, when it asks for the raise: the top-level min_conductor line, and the
# phrase reworded in place (index/substr, since the version's dots would be regex wildcards).
if [[ $raise -eq 1 ]]; then
  awk -v new="$new" -v from="$raise_phrase" -v to="$raised_phrase" '
    !done && /^min_conductor = "/ { $0 = "min_conductor = \"" new "\""; done = 1 }
    {
      out = ""; rest = $0
      while ((i = index(rest, from)) > 0) {
        out = out substr(rest, 1, i - 1) to
        rest = substr(rest, i + length(from))
      }
      print out rest
    }
  ' "$base" > "$tmp/out"
  cat "$tmp/out" > "$base"
  if ! grep -qxF "min_conductor = \"$new\"" "$base" || grep -qF "$raise_phrase" "$base"; then
    echo "error: failed to raise min_conductor to $new in $base" >&2
    echo "undo: $undo" >&2
    exit 1
  fi
  echo "raised min_conductor $min_now -> $new"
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

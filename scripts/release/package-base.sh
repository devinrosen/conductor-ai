#!/usr/bin/env bash
# Package the pipeline base (see pipeline/README.md).
#
# Usage:
#   scripts/release/package-base.sh [--ref <git-ref>] <version> <out-dir>
#     e.g. scripts/release/package-base.sh 0.24.0 dist
#
# Lists the files tracked at <git-ref> (default HEAD, so committed content and not the
# working tree) under .conductor/{workflows,scripts,agents,prompts,schemas,tests}, drops the
# paths in pipeline/base.toml's `exclude`, applies the overlay below, stamps .conductor/pipeline-base.toml with the
# version, the commit and, when pipeline/base.toml sets one, `min_conductor` (the oldest
# conductor that can run the base, #3704), and writes into <out-dir>:
#   conductor-pipeline-base-<version>.tar.gz
#   conductor-pipeline-base-<version>.tar.gz.sha256   (`sha256sum` format)
#
# Overlay: each file tracked at <git-ref> under pipeline/base-overrides/<dir>/<rest> (<dir>
# one of the six above) replaces or adds .conductor/<dir>/<rest> in the package, after the
# excludes, so a path may be both excluded and overridden. This lets the base ship a neutral
# version of a file (prompts/repo-context.md) while conductor-ai's own tree keeps its own.
#
# Fails when pipeline/base.toml's version differs from <version>, when its min_conductor
# isn't X.Y.Z or is above <version>, when an exclude entry matches no file, or when nothing is left to package. Works with GNU and BSD tar, and
# with sha256sum or shasum. bash 3.2 compatible.
set -euo pipefail

usage() {
  echo "usage: $0 [--ref <git-ref>] <version> <out-dir>" >&2
  exit 2
}

ref=HEAD
args=()
while [[ $# -gt 0 ]]; do
  case $1 in
    --ref) [[ $# -ge 2 ]] || usage; ref=$2; shift 2 ;;
    -*) usage ;;
    *) args+=("$1"); shift ;;
  esac
done
[[ ${#args[@]} -eq 2 ]] || usage
version=${args[0]}
outdir=${args[1]}
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "invalid version '$version': expected X.Y.Z" >&2
  exit 2
fi

cd "$(git rev-parse --show-toplevel)"
commit=$(git rev-parse --verify "$ref^{commit}") || { echo "error: unknown ref '$ref'" >&2; exit 1; }

dirs="workflows scripts agents prompts schemas tests"

manifest=$(git show "$ref:pipeline/base.toml") || { echo "error: no pipeline/base.toml at $ref" >&2; exit 1; }
base_version=$(printf '%s\n' "$manifest" | sed -n 's/^version = "\(.*\)"[[:space:]]*$/\1/p' | head -1)
if [[ $base_version != "$version" ]]; then
  echo "error: pipeline/base.toml is at '$base_version', not $version (scripts/release/bump.sh keeps it in step)" >&2
  exit 1
fi
# Optional: the oldest conductor that can run this base. Never above the base's own version.
min_conductor=$(printf '%s\n' "$manifest" | sed -n 's/^min_conductor = "\(.*\)"[[:space:]]*$/\1/p' | head -1)
if [[ -z $min_conductor ]] && printf '%s\n' "$manifest" | grep -q '^min_conductor[[:space:]]*='; then
  echo "error: pipeline/base.toml's min_conductor must be a quoted X.Y.Z, for example min_conductor = \"0.29.0\"" >&2
  exit 1
fi
if [[ -n $min_conductor ]]; then
  if [[ ! $min_conductor =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "error: invalid min_conductor '$min_conductor' in pipeline/base.toml: expected X.Y.Z" >&2
    exit 1
  fi
  # Numeric, per-component comparison (sort -V differs between GNU and BSD).
  IFS=. read -r min_a min_b min_c <<< "$min_conductor"
  IFS=. read -r ver_a ver_b ver_c <<< "$version"
  above=
  if (( 10#$min_a != 10#$ver_a )); then
    (( 10#$min_a > 10#$ver_a )) && above=1
  elif (( 10#$min_b != 10#$ver_b )); then
    (( 10#$min_b > 10#$ver_b )) && above=1
  elif (( 10#$min_c > 10#$ver_c )); then
    above=1
  fi
  if [[ -n $above ]]; then
    echo "error: pipeline/base.toml's min_conductor $min_conductor is above the base's version $version" >&2
    exit 1
  fi
fi
# The quoted strings inside the exclude = [ ... ] array.
excludes=$(printf '%s\n' "$manifest" | awk '
  /^exclude[[:space:]]*=[[:space:]]*\[/ { in_arr = 1; next }
  in_arr && /^\]/ { in_arr = 0 }
  in_arr { sub(/^[[:space:]]*#.*/, ""); if (match($0, /"[^"]*"/)) print substr($0, RSTART + 1, RLENGTH - 2) }
')

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

paths=()
for d in $dirs; do paths+=(".conductor/$d"); done
git ls-tree -r --name-only "$ref" -- "${paths[@]}" | LC_ALL=C sort > "$tmp/all"

cp "$tmp/all" "$tmp/kept"
while IFS= read -r ex; do
  [[ -n $ex ]] || continue
  if ! grep -qxF ".conductor/$ex" "$tmp/all"; then
    echo "error: exclude entry '$ex' in pipeline/base.toml matches no file at $ref" >&2
    exit 1
  fi
  grep -vxF ".conductor/$ex" "$tmp/kept" > "$tmp/kept.next" || true
  mv "$tmp/kept.next" "$tmp/kept"
done <<< "$excludes"
[[ -s $tmp/kept ]] || { echo "error: no files to package at $ref" >&2; exit 1; }

# Stage the kept files as committed, with their modes. `git archive` reads objects, so a
# dirty working tree can't leak in. (File names in the base have no whitespace.)
mkdir "$tmp/stage"
# shellcheck disable=SC2046
git archive --format=tar "$ref" -- $(cat "$tmp/kept") | tar -xf - -C "$tmp/stage"

# Overlay: pipeline/base-overrides/<dir>/<rest> -> .conductor/<dir>/<rest>, read from <ref> too.
git ls-tree -r --name-only "$ref" -- pipeline/base-overrides | LC_ALL=C sort > "$tmp/overrides"
if [[ -s $tmp/overrides ]]; then
  while IFS= read -r ov; do
    rest=${ov#pipeline/base-overrides/}
    top=${rest%%/*}
    ok=
    for d in $dirs; do [[ $top == "$d" && $rest == */* ]] && ok=1; done
    if [[ -z $ok ]]; then
      echo "error: base override '$ov' is outside workflows|scripts|agents|prompts|schemas|tests" >&2
      exit 1
    fi
  done < "$tmp/overrides"
  mkdir "$tmp/ov"
  # shellcheck disable=SC2046
  git archive --format=tar "$ref" -- $(cat "$tmp/overrides") | tar -xf - -C "$tmp/ov"
  while IFS= read -r ov; do
    rest=${ov#pipeline/base-overrides/}
    mkdir -p "$(dirname "$tmp/stage/.conductor/$rest")"
    cp -p "$tmp/ov/$ov" "$tmp/stage/.conductor/$rest"
  done < "$tmp/overrides"
fi

printf 'version = "%s"\ncommit = "%s"\n' "$version" "$commit" > "$tmp/stage/.conductor/pipeline-base.toml"
if [[ -n $min_conductor ]]; then
  printf 'min_conductor = "%s"\n' "$min_conductor" >> "$tmp/stage/.conductor/pipeline-base.toml"
fi

mkdir -p "$outdir"
name="conductor-pipeline-base-$version.tar.gz"
# COPYFILE_DISABLE stops macOS tar from adding AppleDouble (._*) entries, which the fetch
# would refuse. `gzip -n` leaves the file name and time out of the header.
COPYFILE_DISABLE=1 tar -cf - -C "$tmp/stage" .conductor | gzip -n > "$outdir/$name"

if command -v sha256sum >/dev/null 2>&1; then
  sum=$(sha256sum "$outdir/$name" | awk '{print $1}')
else
  sum=$(shasum -a 256 "$outdir/$name" | awk '{print $1}')
fi
printf '%s  %s\n' "$sum" "$name" > "$outdir/$name.sha256"

echo "packaged $(find "$tmp/stage/.conductor" -type f | wc -l | tr -d ' ') files from $commit"
echo "  $outdir/$name"
echo "  $outdir/$name.sha256"

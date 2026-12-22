#!/usr/bin/env bash
# fetch-pipeline-base.sh — download, verify and unpack the pinned pipeline base for CI.
# Run by the fetch-pipeline-base composite action; see pipeline/README.md ("In CI").
#
# Environment:
#   PIPELINE_TOML                    pin file (default .conductor/pipeline.toml); its `base = "X.Y.Z"` line
#   PIPELINE_BASE_VERSION            overrides the pin
#   CONDUCTOR_PIPELINE_RELEASE_URL   release download root (default the conductor-ai releases)
#   PIPELINE_BASE_DEST               where to unpack (default $RUNNER_TEMP/conductor-pipeline-base/<version>)
#   GITHUB_ENV / GITHUB_OUTPUT       when set, CONDUCTOR_PIPELINE_BASE / path and version are written there
# Prints the unpacked `.conductor` path on stdout. bash 3.2 compatible; needs curl, tar and
# sha256sum or shasum.
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }

toml="${PIPELINE_TOML:-.conductor/pipeline.toml}"
release_url="${CONDUCTOR_PIPELINE_RELEASE_URL:-https://github.com/devinrosen/conductor-ai/releases/download}"
release_url="${release_url%/}"

version="${PIPELINE_BASE_VERSION:-}"
if [ -z "$version" ]; then
  [ -f "$toml" ] || die "$toml not found; pin a base there (base = \"X.Y.Z\") or pass a version"
  version=$(sed -n 's/^[[:space:]]*base[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$toml" | head -n 1)
  [ -n "$version" ] || die "$toml has no base = \"X.Y.Z\" line"
fi
if ! printf '%s' "$version" | grep -Eq '^[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}$'; then
  die "invalid pipeline base version '$version' (expected X.Y.Z)"
fi

asset="conductor-pipeline-base-$version.tar.gz"
dest="${PIPELINE_BASE_DEST:-${RUNNER_TEMP:-${TMPDIR:-/tmp}}/conductor-pipeline-base/$version}"

work=$(mktemp -d "${TMPDIR:-/tmp}/fetch-pipeline-base.XXXXXX")
stage=""
cleanup() { rm -rf "$work"; [ -z "$stage" ] || rm -rf "$stage"; }
trap cleanup EXIT

download() {
  local url="$1" out="$2" auth=()
  [ -z "${GH_TOKEN:-}" ] || auth=(-H "Authorization: Bearer $GH_TOKEN")
  curl -fsSL --retry 3 ${auth[@]+"${auth[@]}"} -o "$out" "$url" \
    || die "could not download $url (is the release published?)"
}
download "$release_url/v$version/$asset" "$work/$asset"
download "$release_url/v$version/$asset.sha256" "$work/$asset.sha256"

expected=$(awk 'NR==1 {print $1}' "$work/$asset.sha256")
[ -n "$expected" ] || die "$asset.sha256 is empty"
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$work/$asset" | awk '{print $1}')
else
  actual=$(shasum -a 256 "$work/$asset" | awk '{print $1}')
fi
[ "$expected" = "$actual" ] \
  || die "checksum mismatch for $asset: expected $expected, got $actual; nothing was unpacked"

# Refuse unsafe entries before extracting anything.
names=$(tar -tzf "$work/$asset") || die "$asset is not a readable archive"
while IFS= read -r n; do
  [ -n "$n" ] || continue
  case "$n" in
    /*) die "$asset has an absolute path entry: $n" ;;
  esac
  case "/$n/" in
    */../*) die "$asset has a '..' path entry: $n" ;;
  esac
  case "$n" in
    .conductor | .conductor/* | ./.conductor | ./.conductor/*) ;;
    *) die "$asset has an entry outside .conductor/: $n" ;;
  esac
done <<EOF_NAMES
$names
EOF_NAMES
# Links: the first character of a verbose listing line is the entry type.
# Capture the listing first: a `grep -q` reader that exits early can SIGPIPE tar,
# and under pipefail that would skip this refusal.
listing=$(tar -tzvf "$work/$asset") || die "$asset is not a readable archive"
if grep -Eq '^[lh]' <<EOF_LISTING
$listing
EOF_LISTING
then
  die "$asset contains a symlink or hard link entry"
fi

mkdir -p "$(dirname "$dest")"
stage=$(mktemp -d "$(dirname "$dest")/.fetch.XXXXXX")
tar -xzf "$work/$asset" -C "$stage"
[ -f "$stage/.conductor/pipeline-base.toml" ] || die "$asset has no .conductor/pipeline-base.toml"
[ -f "$stage/.conductor/scripts/lib-path.sh" ] || die "$asset has no .conductor/scripts/lib-path.sh"
rm -rf "$dest"
mv "$stage" "$dest"
stage=""

base_dir="$dest/.conductor"
echo "$base_dir"
if [ -n "${GITHUB_ENV:-}" ]; then
  echo "CONDUCTOR_PIPELINE_BASE=$base_dir" >> "$GITHUB_ENV"
fi
if [ -n "${GITHUB_OUTPUT:-}" ]; then
  { echo "path=$base_dir"; echo "version=$version"; } >> "$GITHUB_OUTPUT"
fi

#!/usr/bin/env bash
# Smoke the registered downstream repos against the pipeline base built from a branch, before
# releasing it (#3594; see pipeline/README.md, "Testing an unreleased base").
#
# Usage:
#   scripts/release/smoke-downstream.sh [--ref <git-ref>] [--repo <slug>]... [--keep <dir>]
#     e.g. CONDUCTOR_BIN=target/debug/conductor scripts/release/smoke-downstream.sh
#
# Packages the base from <git-ref> (default HEAD) with package-base.sh, at the version
# pipeline/base.toml holds there (before the release commit that is still the previous
# release's number; the manifest's commit identifies the build), unpacks it and runs
# `conductor pipeline smoke --base-dir <unpacked> [--repo <slug>]...`: `workflow validate
# --all` and the dry-run smokes in each registered repo that pins a base (or each --repo),
# in throwaway worktrees, against that package. Exits with that command's status: 0 when
# every check passed or was skipped, 1 when one failed.
#
# CONDUCTOR_BIN names the conductor binary (default `conductor` on PATH); before a release,
# use the one built from the release branch. The package goes to a temp dir removed on exit,
# or to <dir> with --keep (which must be empty or missing), left in place. bash 3.2 compatible.
set -euo pipefail

usage() {
  echo "usage: $0 [--ref <git-ref>] [--repo <slug>]... [--keep <dir>]" >&2
  exit 2
}

ref=HEAD
repos=()
keep=
while [[ $# -gt 0 ]]; do
  case $1 in
    --ref) [[ $# -ge 2 ]] || usage; ref=$2; shift 2 ;;
    --repo) [[ $# -ge 2 ]] || usage; repos+=("$2"); shift 2 ;;
    --keep) [[ $# -ge 2 ]] || usage; keep=$2; shift 2 ;;
    *) usage ;;
  esac
done

here=$(cd "$(dirname "$0")" && pwd)
conductor=${CONDUCTOR_BIN:-conductor}
if ! command -v "$conductor" >/dev/null 2>&1; then
  echo "error: no conductor binary '$conductor'; set CONDUCTOR_BIN to the one built from this branch" >&2
  exit 1
fi
# A relative CONDUCTOR_BIN keeps working after the cd below.
case $conductor in
  */*) conductor=$(cd "$(dirname "$conductor")" && pwd)/$(basename "$conductor") ;;
esac

cd "$(git rev-parse --show-toplevel)"
git rev-parse --verify -q "$ref^{commit}" >/dev/null || { echo "error: unknown ref '$ref'" >&2; exit 1; }
version=$(git show "$ref:pipeline/base.toml" 2>/dev/null \
  | sed -n 's/^version = "\(.*\)"[[:space:]]*$/\1/p' | head -1) || true
if [[ -z $version ]]; then
  echo "error: no version in pipeline/base.toml at $ref" >&2
  exit 1
fi

if [[ -n $keep ]]; then
  if [[ -e $keep && -n $(ls -A "$keep" 2>/dev/null) ]]; then
    echo "error: --keep $keep is not empty" >&2
    exit 1
  fi
  mkdir -p "$keep"
  work=$(cd "$keep" && pwd)
else
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
fi

bash "$here/package-base.sh" --ref "$ref" "$version" "$work/dist" >&2
mkdir "$work/base"
tar -xzf "$work/dist/conductor-pipeline-base-$version.tar.gz" -C "$work/base"

args=(pipeline smoke --base-dir "$work/base")
for r in ${repos[@]+"${repos[@]}"}; do
  args+=(--repo "$r")
done

rc=0
"$conductor" "${args[@]}" || rc=$?
if [[ -n $keep ]]; then
  echo "kept the package in $work (unpacked: $work/base)" >&2
fi
exit "$rc"

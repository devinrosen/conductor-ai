#!/usr/bin/env bash
# verified-sha.sh — read the commit verify tested from a PR body's `## Verification` section
# and say whether a check that already passed there may be skipped (#4022).
#
# ticket-to-pr writes the section when it opens the PR, and update-pr-smokes.sh rewrites it
# after each iterate-pr and quick-fix-pr push. When verify recorded the commit it tested, the
# section carries two HTML comments:
#   <!-- conductor:verified-sha <full sha> -->
#   <!-- conductor:verified-passed <JSON array of the names of the checks that passed> -->
# Only the comments inside `## Verification` (its heading to the next `## ` heading or a
# `Closes|Fixes|Resolves #N` line) count; the same text anywhere else in the body is ignored.
#
# The skip rule: skip a check only when the recorded SHA equals the head being merged AND the
# check is listed as passed. A `[[test_when]]` suite verify skipped (no change under its paths)
# is not in the passed list, so it never counts. `--head` must be the commit being merged:
# after a base merge (verify-and-merge's sync-base, the queue's base check) that is the merge
# commit, which never equals the recorded SHA, so nothing is skipped. No record (an older
# verify or conductor, a dirty tree at verify time, a person who edited the comments out)
# never skips.
#
# Usage:
#   verified-sha.sh (--pr N | --body-file FILE) [--head SHA] [--check NAME]...
#     --pr N          read the body and headRefOid of PR N with gh
#     --body-file F   read the body from F (`-`: stdin)
#     --head SHA      the head being merged (default: the PR's headRefOid with --pr, else
#                     this checkout's HEAD)
#     --check NAME    a check to skip, as verify names it (`test_when: <run>` for a
#                     [[test_when]] suite); repeatable. Without one, skip means only that the
#                     SHA matches.
#
# Prints one JSON line:
#   {"verified_sha": "<sha>"|"", "head": "<sha>", "match": bool,
#    "checks": {"<name>": bool, ...}, "skip": bool}
# where checks says whether each --check is in the passed list. Exit status: 0 when skip is
# true, 1 when it isn't (no record, a different head, or a check not listed as passed), 2 on a
# usage, gh or git error (with the reason on stderr, and no JSON).
#
# Needs bash, jq and, for --pr, gh. Calls no conductor subcommand.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 2

usage() {
  echo "usage: verified-sha.sh (--pr N | --body-file FILE) [--head SHA] [--check NAME]..." >&2
  [ -z "${1:-}" ] || echo "verified-sha.sh: $1" >&2
  exit 2
}

pr=""
body_file=""
head=""
checks_json='[]'
while [ "$#" -gt 0 ]; do
  case "$1" in
    --pr)
      [ "$#" -ge 2 ] || usage "--pr needs a value"
      pr=$2
      shift 2
      ;;
    --body-file)
      [ "$#" -ge 2 ] || usage "--body-file needs a value"
      body_file=$2
      shift 2
      ;;
    --head)
      [ "$#" -ge 2 ] || usage "--head needs a value"
      head=$2
      shift 2
      ;;
    --check)
      [ "$#" -ge 2 ] || usage "--check needs a value"
      checks_json=$(jq -c --arg n "$2" '. + [$n]' <<< "${checks_json}")
      shift 2
      ;;
    -h | --help) usage ;;
    *) usage "unknown argument: $1" ;;
  esac
done
if [ -n "${pr}" ] && [ -n "${body_file}" ]; then
  usage "give --pr or --body-file, not both"
fi
[ -n "${pr}" ] || [ -n "${body_file}" ] || usage "give --pr or --body-file"
case "${pr}" in
  '' | *[!0-9]*) [ -z "${pr}" ] || usage "--pr must be a PR number: ${pr}" ;;
esac

if [ -n "${pr}" ]; then
  if ! view=$(gh_retry gh pr view "${pr}" --json body,headRefOid); then
    echo "verified-sha.sh: could not read PR #${pr}" >&2
    exit 2
  fi
  if ! body=$(jq -r '.body // ""' <<< "${view}") \
     || ! pr_head=$(jq -r '.headRefOid // ""' <<< "${view}"); then
    echo "verified-sha.sh: gh printed something other than JSON for PR #${pr}" >&2
    exit 2
  fi
  [ -n "${head}" ] || head="${pr_head}"
else
  if [ "${body_file}" = "-" ]; then
    body=$(cat)
  elif [ -r "${body_file}" ]; then
    body=$(cat "${body_file}")
  else
    echo "verified-sha.sh: can't read ${body_file}" >&2
    exit 2
  fi
fi
if [ -z "${head}" ] && ! head=$(git rev-parse HEAD 2>/dev/null); then
  echo "verified-sha.sh: no --head given and git can't read HEAD" >&2
  exit 2
fi
head=$(printf '%s' "${head}" | tr 'A-F' 'a-f')
[ -n "${head}" ] || usage "--head is empty"

# The `## Verification` section only: its heading to the next `## ` heading or Closes line.
section=$(printf '%s\n' "${body}" | tr -d '\r' | awk '
  /^## Verification[[:space:]]*$/ { inside = 1; next }
  inside && (/^## / || /^(Closes|Fixes|Resolves) #[0-9]/) { inside = 0 }
  inside { print }')

# The first record of each kind in it.
sha=$(printf '%s\n' "${section}" \
  | sed -n -E 's/^[[:space:]]*<!-- conductor:verified-sha ([0-9a-fA-F]+) -->[[:space:]]*$/\1/p' \
  | awk 'NR == 1' | tr 'A-F' 'a-f')
case "${#sha}" in
  40 | 64) ;;
  *) sha="" ;;
esac
passed=$(printf '%s\n' "${section}" \
  | sed -n -E 's/^[[:space:]]*<!-- conductor:verified-passed (.*) -->[[:space:]]*$/\1/p' \
  | awk 'NR == 1')
# A list that isn't a JSON array of strings counts as no passed checks.
passed=$(jq -c 'if type == "array" then map(select(type == "string")) else [] end' \
  <<< "${passed:-[]}" 2>/dev/null) || passed='[]'
[ -n "${passed}" ] || passed='[]'
# Without a SHA the passed list belongs to no commit.
[ -n "${sha}" ] || passed='[]'

out=$(jq -cn --arg sha "${sha}" --arg head "${head}" --argjson passed "${passed}" \
  --argjson checks "${checks_json}" '
  ($sha != "" and $sha == $head) as $match
  | (reduce $checks[] as $c ({}; . + {($c): ($passed | any(.[]; . == $c))})) as $ck
  | {verified_sha: $sha, head: $head, match: $match, checks: $ck,
     skip: ($match and ($ck | all(.[]; .)))}') || {
  echo "verified-sha.sh: jq failed" >&2
  exit 2
}
printf '%s\n' "${out}"
if [ "$(jq -r .skip <<< "${out}")" = "true" ]; then
  exit 0
fi
exit 1

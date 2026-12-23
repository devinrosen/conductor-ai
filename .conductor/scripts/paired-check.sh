#!/usr/bin/env bash
# paired-check.sh — first step of `paired-release` (#4288), check-pairing: refuses to release a
# library milestone together with a host milestone that isn't ready or doesn't use it.
#
# Every reason is collected before it refuses, and a failed gh call is a reason, never a pass:
#   1. The run's base branch is release/<host version>, and HOST_VERSION, when given, equals it.
#      The run isn't in chore-release-<host version>, the worktree host-release needs for the
#      host's own `release` run (a worktree holds one run at a time).
#   2. The host milestone exists, has no open issue, and its description says
#      `Pairs with <library> <library version>`, which the library's own release check looks for.
#   3. No PR is open into the host's release branch.
#   4. Every issue of the library milestone, open or closed, blocks (GitHub's own blocked-by link)
#      an issue of the host milestone. One labelled no-host-use, or named in ALLOW_UNVALIDATED,
#      is exempt. ALLOW_UNVALIDATED never excuses 2 or 3, and a number in it that isn't in the
#      library milestone is a reason.
# An open library issue is only a warning: the library's own release refuses it.
#
# Read-only, so it is the same in a dry run. Not in the pipeline base.
#
# Env: LIBRARY (the library's conductor repo slug), LIBRARY_VERSION, HOST_VERSION ("" for the
#      branch's), ALLOW_UNVALIDATED (issue numbers, separated by whitespace or commas, `#`
#      optional), BASE_BRANCH ({{feature_base_branch}}).
# Emits: paired_library, paired_library_version, paired_library_repo (owner/name),
#   paired_library_path (its checkout), paired_host_version, paired_host_repo and paired_allow (the
#   issue numbers, space-separated).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-version.sh
source "$(lib_path lib-version.sh)" || exit 1
# shellcheck source=lib-branch-home.sh
source "$(lib_path lib-branch-home.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
[ -n "${LIBRARY}" ] || LIBRARY=runkon
LIBRARY_VERSION=$(paired_clean LIBRARY_VERSION)
HOST_VERSION=$(paired_clean HOST_VERSION)
ALLOW_UNVALIDATED=$(paired_clean ALLOW_UNVALIDATED)
BASE_BRANCH=$(paired_clean BASE_BRANCH)

ERR=$(mktemp "${TMPDIR:-/tmp}/paired_check.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -f "${ERR}"' EXIT
why() { sed '/^[[:space:]]*$/d' "${ERR}" | tail -n 1; }

reasons=()

# 1. The versions and the worktree. Without them nothing else can be read.
[ -n "${LIBRARY_VERSION}" ] \
  || reasons+=("library_version is empty; pass --input library_version=X.Y.Z-alpha")
if [ -n "${LIBRARY_VERSION}" ] && ! release_version_valid "${LIBRARY_VERSION}"; then
  reasons+=("library_version '${LIBRARY_VERSION}' is not a version (X.Y.Z or X.Y.Z-<pre-release>)")
fi
case "${BASE_BRANCH}" in
  release/*)
    BRANCH_VERSION="${BASE_BRANCH#release/}"
    if ! release_version_valid "${BRANCH_VERSION}"; then
      reasons+=("the base branch '${BASE_BRANCH}' doesn't end in a version")
    elif [ -n "${HOST_VERSION}" ] && [ "${HOST_VERSION}" != "${BRANCH_VERSION}" ]; then
      reasons+=("host_version ${HOST_VERSION} doesn't match the run's base branch ${BASE_BRANCH}")
    fi
    HOST_VERSION="${BRANCH_VERSION}"
    ;;
  *) reasons+=("the run's base branch is '${BASE_BRANCH:-unknown}', not release/<host version>; run it in a worktree made with --from release/<host version>") ;;
esac
ROOT=$(git rev-parse --show-toplevel) || paired_fail "not in a git worktree"
if [ "$(basename "${ROOT}")" = "chore-release-${HOST_VERSION}" ]; then
  reasons+=("this worktree is chore-release-${HOST_VERSION}, which the last step needs for the host's own release run; start paired-release in chore-paired-${HOST_VERSION}")
fi
LIBRARY_REPO=""
LIBRARY_PATH=""
if ! LIBRARY_PATH=$(paired_repo_field "${LIBRARY}" local_path 2>"${ERR}") \
   || ! LIBRARY_REPO=$(paired_repo_field "${LIBRARY}" remote_url 2>"${ERR}"); then
  reasons+=("could not look up the repo ${LIBRARY} in conductor's database: $(why)")
elif [ -z "${LIBRARY_PATH}" ]; then
  reasons+=("${LIBRARY} is not a repo registered with conductor (conductor repo list)")
else
  LIBRARY_REPO=$(sed -E 's#^(https?://github\.com/|ssh://git@github\.com/|git@github\.com:)##; s#\.git$##; s#/$##' <<< "${LIBRARY_REPO}")
  [[ "${LIBRARY_REPO}" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] \
    || reasons+=("could not read a GitHub owner/name from ${LIBRARY}'s remote ('${LIBRARY_REPO}')")
  [ -d "${LIBRARY_PATH}" ] || reasons+=("${LIBRARY}'s checkout ${LIBRARY_PATH} doesn't exist")
fi
if ! ALLOWED=$(paired_issue_numbers "${ALLOW_UNVALIDATED}" 2>"${ERR}"); then
  reasons+=("could not read allow_unvalidated: $(why)")
fi
if [ "${#reasons[@]}" -gt 0 ]; then
  printf '%s\n' "${reasons[@]}" >&2
  paired_refuse "$(paired_join '; ' "$(printf '%s\n' "${reasons[@]}")")"
fi

HOST_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner 2>"${ERR}") && [ -n "${HOST_REPO}" ] \
  || paired_refuse "could not resolve this repository on GitHub: $(why)"
HOST_BRANCH="release/${HOST_VERSION}"

# 2. The host milestone. The version, regex-escaped, then the end, a character that can't continue
# a version, or a `.` that ends a sentence, as the library's check matches it: 0.24.0-alpha
# doesn't match 0.24.0-alpha.1.
PAIRS_RE="Pairs with ${LIBRARY} ${LIBRARY_VERSION//./\\.}([^0-9A-Za-z.-]|\\.([^0-9A-Za-z]|\$)|\$)"
if ! ms=$(gh_retry gh api --paginate "repos/${HOST_REPO}/milestones?state=all&per_page=100" 2>"${ERR}"); then
  reasons+=("could not list ${HOST_REPO}'s milestones: $(why)")
elif ! found=$(jq -rs --arg t "${HOST_VERSION}" --arg re "${PAIRS_RE}" '
       [ add // [] | .[] | select(.title == $t) ]
       | if length == 0 then "missing" elif ((.[0].description // "") | test($re)) then "paired" else "unpaired" end' \
       <<< "${ms}" 2>"${ERR}"); then
  reasons+=("could not read ${HOST_REPO}'s milestones: $(why)")
elif [ "${found}" = missing ]; then
  reasons+=("${HOST_REPO} has no milestone ${HOST_VERSION}")
else
  [ "${found}" = paired ] \
    || reasons+=("the description of milestone ${HOST_VERSION} doesn't say 'Pairs with ${LIBRARY} ${LIBRARY_VERSION}'")
  if ! issues=$(gh_retry gh issue list --repo "${HOST_REPO}" --milestone "${HOST_VERSION}" --state open \
         --limit 500 --json number,title 2>"${ERR}"); then
    reasons+=("could not list milestone ${HOST_VERSION}'s open issues: $(why)")
  elif ! open=$(jq -r '.[] | "#\(.number) \(.title)"' <<< "${issues}" 2>"${ERR}"); then
    reasons+=("could not read milestone ${HOST_VERSION}'s open issues: $(why)")
  elif [ -n "${open}" ]; then
    reasons+=("milestone ${HOST_VERSION} has open issues: $(paired_join ', ' "${open}")")
  fi
fi

# 3. PRs into the host's release branch.
if ! prs=$(gh_retry gh pr list --repo "${HOST_REPO}" --base "${HOST_BRANCH}" --state open --limit 200 \
       --json number,title 2>"${ERR}"); then
  reasons+=("could not list the PRs into ${HOST_BRANCH}: $(why)")
elif ! open=$(jq -r '.[] | "#\(.number) \(.title)"' <<< "${prs}" 2>"${ERR}"); then
  reasons+=("could not read the PRs into ${HOST_BRANCH}: $(why)")
elif [ -n "${open}" ]; then
  reasons+=("PRs are open into ${HOST_BRANCH}: $(paired_join ', ' "${open}")")
fi

# 4. Pairing.
numbers=""
paired=""
unpaired=""
no_host=""
excused=""
still_open=""
if ! issues=$(gh_retry gh issue list --repo "${LIBRARY_REPO}" --milestone "${LIBRARY_VERSION}" --state all \
       --limit 500 --json number,title,labels,state 2>"${ERR}"); then
  reasons+=("could not list ${LIBRARY_REPO}'s milestone ${LIBRARY_VERSION}: $(why)")
elif ! rows=$(jq -r '.[] | [ (.number | tostring),
         (if ([.labels[]?.name] | index("no-host-use")) != null then "1" else "0" end),
         (.state // ""), .title ] | @tsv' <<< "${issues}" 2>"${ERR}"); then
  reasons+=("could not read ${LIBRARY_REPO}'s milestone ${LIBRARY_VERSION}: $(why)")
elif [ -z "${rows}" ]; then
  reasons+=("${LIBRARY_REPO}'s milestone ${LIBRARY_VERSION} has no issues")
else
  while IFS=$'\t' read -r n exempt state title; do
    [ -n "${n}" ] || continue
    numbers+="${n}"$'\n'
    [ "${state}" != "OPEN" ] || still_open+="#${n} ${title}"$'\n'
    if [ "${exempt}" = 1 ]; then
      no_host+="#${n} ${title}"$'\n'
    elif grep -qxF -- "${n}" <<< "${ALLOWED}"; then
      excused+="#${n} ${title}"$'\n'
    elif ! blocks=$(gh_retry gh api --paginate "repos/${LIBRARY_REPO}/issues/${n}/dependencies/blocking?per_page=100" \
             < /dev/null 2>"${ERR}"); then
      reasons+=("could not read the issues ${LIBRARY}#${n} blocks: $(why)")
    elif ! host=$(jq -rs --arg repo "${HOST_REPO}" --arg t "${HOST_VERSION}" '
             [ add // [] | .[]
               | select(((.repository_url // "") | ascii_downcase | endswith("/repos/" + ($repo | ascii_downcase)))
                        and .milestone.title == $t) | .number ] | first // empty' <<< "${blocks}" 2>"${ERR}"); then
      reasons+=("could not read the issues ${LIBRARY}#${n} blocks: $(why)")
    elif [ -n "${host}" ]; then
      paired+="${LIBRARY}#${n} by #${host}"$'\n'
    else
      unpaired+="${LIBRARY}#${n} ${title}"$'\n'
    fi
  done <<< "${rows}"
  while read -r a; do
    [ -n "${a}" ] || continue
    grep -qxF -- "${a}" <<< "${numbers}" \
      || reasons+=("allow_unvalidated names #${a}, which is not in ${LIBRARY}'s milestone ${LIBRARY_VERSION}")
  done <<< "${ALLOWED}"
  [ -z "${unpaired}" ] \
    || reasons+=("no issue in milestone ${HOST_VERSION} is blocked by: $(paired_join ', ' "${unpaired}") (link one, label it no-host-use, or pass it in allow_unvalidated)")
fi

if [ "${#reasons[@]}" -gt 0 ]; then
  printf '%s\n' "${reasons[@]}" >&2
  paired_refuse "$(paired_join '; ' "$(printf '%s\n' "${reasons[@]}")")"
fi

CONTEXT="${LIBRARY} ${LIBRARY_VERSION} pairs with ${HOST_VERSION}; no open issue in milestone ${HOST_VERSION}, no open PR into ${HOST_BRANCH}."
[ -z "${paired}" ] || CONTEXT+=" Used: $(paired_join ', ' "${paired}")."
[ -z "${no_host}" ] || CONTEXT+=" No host use (label no-host-use): $(paired_join ', ' "${no_host}")."
[ -z "${excused}" ] || CONTEXT+=" Released before a host uses it (allow_unvalidated): $(paired_join ', ' "${excused}")."
if [ -n "${still_open}" ]; then
  echo "Warning: ${LIBRARY}'s milestone ${LIBRARY_VERSION} has open issues, which its own release will refuse: $(paired_join ', ' "${still_open}")" >&2
  CONTEXT+=" Warning: still open in ${LIBRARY}, so its own release will refuse: $(paired_join ', ' "${still_open}")."
fi
paired_emit "${CONTEXT}" --arg paired_library "${LIBRARY}" --arg paired_library_version "${LIBRARY_VERSION}" \
  --arg paired_library_repo "${LIBRARY_REPO}" --arg paired_library_path "${LIBRARY_PATH}" \
  --arg paired_host_version "${HOST_VERSION}" --arg paired_host_repo "${HOST_REPO}" \
  --arg paired_allow "$(paired_join ' ' "${ALLOWED}")"

#!/usr/bin/env bash
# paired-start-check.sh — first step of `paired-start` (#4389): refuses to start a host milestone
# paired with an unreleased library milestone when the pairing isn't ready. Read-only, so it is
# the same in a dry run.
#
# Every reason is collected before it refuses, and a failed gh call is a reason, never a pass:
#   1. library_version and host_version are given and are versions, and the library is a repo
#      registered with conductor, with a GitHub remote. Without these nothing else is read.
#   2. Both milestones exist and are open, and the host's description says
#      `Pairs with <library> <library version>` (paired_pairs_re, as paired-check reads it).
#   3. Every issue of the library milestone blocks an issue of the host milestone, or needs no
#      host: it is labelled no-host-use or umbrella, or closed as not planned (paired_library_links,
#      shared with paired-check). Otherwise a host ticket that needs the library's branch would
#      start without it.
#   4. The host's main has no [patch] section in its Cargo.toml.
# When release/<host version> exists and its Cargo.toml already takes the library from
# release/<library version> (paired_takes_branch), it adds the marker already_switched: steps 3
# to 10 have nothing to do. Not in the pipeline base.
#
# Env: LIBRARY (the library's conductor repo slug and crate prefix, default runkon),
#      LIBRARY_VERSION, HOST_VERSION.
# Emits: paired_library, paired_library_version, paired_library_repo (owner/name),
#   paired_library_path (its checkout), paired_host_version, paired_host_repo, paired_links (the
#   blocked-by links, "runkon#12 by #4363, …") and paired_switched ("true" or "false").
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
MAIN=main

ERR=$(mktemp "${TMPDIR:-/tmp}/paired_start_check.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -f "${ERR}"' EXIT
why() { paired_flat "$(sed '/^[[:space:]]*$/d' "${ERR}" | tail -n 1)"; }

reasons=()
refuse_if_reasons() {
  if [ "${#reasons[@]}" -gt 0 ]; then
    printf '%s\n' "${reasons[@]}" >&2
    paired_refuse "$(paired_join '; ' "$(printf '%s\n' "${reasons[@]}")")"
  fi
}

# 1. The versions and the library. Without them nothing else can be read.
for pair in "library_version:${LIBRARY_VERSION}" "host_version:${HOST_VERSION}"; do
  name="${pair%%:*}"
  value="${pair#*:}"
  if [ -z "${value}" ]; then
    reasons+=("${name} is empty; pass --input ${name}=X.Y.Z")
  elif ! release_version_valid "${value}"; then
    reasons+=("${name} '${value}' is not a version (X.Y.Z or X.Y.Z-<pre-release>)")
  fi
done
[[ "${LIBRARY}" =~ ^[A-Za-z0-9_-]+$ ]] || reasons+=("library '${LIBRARY}' is not a crate prefix")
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
refuse_if_reasons

HOST_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner < /dev/null 2>"${ERR}") && [ -n "${HOST_REPO}" ] \
  || paired_refuse "could not resolve this repository on GitHub: $(why)"
HOST_BRANCH="release/${HOST_VERSION}"
LIBRARY_BRANCH="release/${LIBRARY_VERSION}"

# 2. The milestones. milestone REPO TITLE PAIRS_RE — "missing", or "<state><TAB><paired>".
milestone() {
  local ms
  ms=$(gh_retry gh api --paginate "repos/$1/milestones?state=all&per_page=100" < /dev/null 2>"${ERR}") \
    || { echo "could not list $1's milestones: $(why)" >&2; return 1; }
  jq -rs --arg t "$2" --arg re "$3" '
    [ add // [] | .[] | select(.title == $t) ]
    | if length == 0 then "missing"
      else .[0] | "\(.state // "")\t\(if $re == "" then "-" elif ((.description // "") | test($re)) then "paired" else "unpaired" end)"
      end' <<< "${ms}" 2>"${ERR}" \
    || { echo "could not read $1's milestones: $(why)" >&2; return 1; }
}
for side in host library; do
  if [ "${side}" = host ]; then
    repo="${HOST_REPO}" title="${HOST_VERSION}" re=$(paired_pairs_re "${LIBRARY}" "${LIBRARY_VERSION}")
  else
    repo="${LIBRARY_REPO}" title="${LIBRARY_VERSION}" re=""
  fi
  if ! found=$(milestone "${repo}" "${title}" "${re}" 2>&1); then
    reasons+=("${found}")
  elif [ "${found}" = missing ]; then
    reasons+=("${repo} has no milestone ${title}")
  else
    [ "${found%%$'\t'*}" = open ] || reasons+=("${repo}'s milestone ${title} is ${found%%$'\t'*}, not open")
    [ "${found#*$'\t'}" != unpaired ] \
      || reasons+=("the description of milestone ${title} doesn't say 'Pairs with ${LIBRARY} ${LIBRARY_VERSION}'")
  fi
done

# 3. Every library issue is used by a host issue, or needs no host (labelled no-host-use or
# umbrella, or closed as not planned).
used=""
unused=""
no_host=""
links=$(paired_library_links "${LIBRARY}" "${LIBRARY_REPO}" "${LIBRARY_VERSION}" "${HOST_REPO}" \
  "${HOST_VERSION}" "")
while IFS=$'\t' read -r kind n rest; do
  case "${kind}" in
    used) used+="${LIBRARY}#${n} by #${rest}"$'\n' ;;
    unused) unused+="${LIBRARY}#${n} ${rest}"$'\n' ;;
    no_host) no_host+="#${n} ${rest}"$'\n' ;;
    reason) reasons+=("${n}") ;;
  esac
done <<< "${links}"
[ -z "${unused}" ] \
  || reasons+=("no issue in milestone ${HOST_VERSION} is blocked by: $(paired_join ', ' "${unused}") (link the host issue that needs it as blocked by it, or label it no-host-use)")

# 4. The host's Cargo.toml on main, and on the release branch when it exists.
# cargo_toml REF — prints it; returns 1 on a failure (the reason in ERR), 2 when there is no such
# branch or file.
cargo_toml() {
  local out
  if out=$(gh_retry gh api -H "Accept: application/vnd.github.raw+json" \
             "repos/${HOST_REPO}/contents/Cargo.toml?ref=$1" < /dev/null 2>"${ERR}"); then
    printf '%s\n' "${out}"
    return 0
  fi
  grep -E 'HTTP 404|Not Found' "${ERR}" >/dev/null && return 2
  return 1
}
if main_toml=$(cargo_toml "${MAIN}"); then
  ! paired_has_patch "${main_toml}" \
    || reasons+=("${HOST_REPO}'s ${MAIN} has a [patch] section in Cargo.toml; a paired milestone starts from a ${MAIN} that takes ${LIBRARY} from crates.io")
else
  reasons+=("could not read Cargo.toml on ${HOST_REPO}'s ${MAIN}: $(why)")
fi
SWITCHED=false
release_toml=$(cargo_toml "${HOST_BRANCH}")
case $? in
  0) ! paired_takes_branch "${release_toml}" "${LIBRARY}" "${LIBRARY_VERSION}" || SWITCHED=true ;;
  2) ;;
  *) reasons+=("could not read Cargo.toml on ${HOST_REPO}'s ${HOST_BRANCH}: $(why)") ;;
esac

refuse_if_reasons

CONTEXT="${LIBRARY} ${LIBRARY_VERSION} pairs with ${HOST_VERSION}: both milestones are open."
[ -z "${used}" ] || CONTEXT+=" Used: $(paired_join ', ' "${used}")."
[ -z "${no_host}" ] || CONTEXT+=" No host use: $(paired_join ', ' "${no_host}")."
MARKERS='[]'
if [ "${SWITCHED}" = true ]; then
  CONTEXT+=" ${HOST_BRANCH} already takes ${LIBRARY} from its ${LIBRARY_BRANCH} branch, so only the queue command is left."
  MARKERS='["already_switched"]'
fi
paired_emit "${CONTEXT}" --arg paired_library "${LIBRARY}" --arg paired_library_version "${LIBRARY_VERSION}" \
  --arg paired_library_repo "${LIBRARY_REPO}" --arg paired_library_path "${LIBRARY_PATH}" \
  --arg paired_host_version "${HOST_VERSION}" --arg paired_host_repo "${HOST_REPO}" \
  --arg paired_links "$(paired_join ', ' "${used}")" --arg paired_switched "${SWITCHED}" \
  --argjson markers "${MARKERS}"

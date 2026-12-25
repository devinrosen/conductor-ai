#!/usr/bin/env bash
# paired-start-queue.sh — `paired-start`'s last step (#4389): syncs the tickets of both repos and
# prints the `conductor queue add` command for the host milestone, without running it. What to
# queue and when stays with the person.
#
# The command names the milestone's open issues, except those labelled umbrella and those already
# queued (an item of `conductor queue status --json` for this repo and number that isn't merged,
# closed or cancelled), in the order of the milestone's blocked-by links: an issue comes after the
# issues it is blocked by, ties go by number, and a cycle is broken at its lowest number with a
# warning. It has `--base release/<host version>`: with tickets named, `queue add` would target
# the default branch. Not in the pipeline base.
#
# Env: LIBRARY (the library's conductor slug), HOST_REPO, HOST_VERSION, REPO_NAME (the host's
#      conductor slug), DRY_RUN and CONDUCTOR_DRY_RUN (paired_dry_run).
# Emits: paired_queue_command ("" when nothing is left to queue).
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-paired-release.sh
source "$(lib_path lib-paired-release.sh)" || exit 1

LIBRARY=$(paired_clean LIBRARY)
HOST_REPO=$(paired_clean HOST_REPO)
HOST_VERSION=$(paired_clean HOST_VERSION)
REPO_NAME=$(paired_clean REPO_NAME)

if paired_dry_run; then
  paired_emit "[dry run] the tickets were not synced." --arg paired_queue_command ""
  exit 0
fi
for v in LIBRARY HOST_REPO HOST_VERSION REPO_NAME; do
  [ -n "${!v}" ] || paired_fail "no ${v}; paired-start-check exports it"
done

ERR=$(mktemp "${TMPDIR:-/tmp}/paired_start_queue.XXXXXX") || paired_fail "mktemp failed"
trap 'rm -f "${ERR}"' EXIT
why() { paired_flat "$(sed '/^[[:space:]]*$/d' "${ERR}" | tail -n 1)"; }

for slug in "${REPO_NAME}" "${LIBRARY}"; do
  _paired_conductor tickets sync "${slug}" < /dev/null > /dev/null 2>"${ERR}" \
    || paired_fail "conductor tickets sync ${slug} failed: $(why)"
done

ISSUES=$(gh_retry gh issue list --repo "${HOST_REPO}" --milestone "${HOST_VERSION}" --state open --limit 500 \
  --json number,labels < /dev/null 2>"${ERR}") || paired_fail "could not list milestone ${HOST_VERSION}'s open issues: $(why)"
ALL=$(jq -r '.[] | .number' <<< "${ISSUES}" 2>"${ERR}") || paired_fail "could not read milestone ${HOST_VERSION}'s issues: $(why)"
UMBRELLA=$(jq -r '.[] | select([.labels[]?.name] | index("umbrella")) | .number' <<< "${ISSUES}")
STATUS=$(_paired_conductor queue status --json < /dev/null 2>"${ERR}") || paired_fail "conductor queue status failed: $(why)"
QUEUED=$(jq -r --arg repo "${REPO_NAME}" '.items[]? | select(.repo == $repo)
  | select(.state != "merged" and .state != "closed" and .state != "cancelled") | .ticket | ltrimstr("#")' \
  <<< "${STATUS}" 2>"${ERR}") || paired_fail "could not read conductor queue status --json: $(why)"

LEFT=""
SKIPPED=""
while IFS= read -r n; do
  [ -n "${n}" ] || continue
  if grep -qxF -- "${n}" <<< "${UMBRELLA}"; then
    SKIPPED+="#${n} (umbrella)"$'\n'
  elif grep -qxF -- "${n}" <<< "${QUEUED}"; then
    SKIPPED+="#${n} (queued)"$'\n'
  else
    LEFT+="${n}"$'\n'
  fi
done <<< "${ALL}"

# The blocked-by links inside the issues left: "BLOCKER BLOCKED" lines.
EDGES=""
while IFS= read -r n; do
  [ -n "${n}" ] || continue
  blockers=$(gh_retry gh api --paginate "repos/${HOST_REPO}/issues/${n}/dependencies/blocked_by?per_page=100" \
    < /dev/null 2>"${ERR}") || paired_fail "could not read what #${n} is blocked by: $(why)"
  blockers=$(jq -rs --arg repo "${HOST_REPO}" '[ add // [] | .[]
    | select((.repository_url // "") | ascii_downcase | endswith("/repos/" + ($repo | ascii_downcase)))
    | .number ] | .[]' <<< "${blockers}" 2>"${ERR}") || paired_fail "could not read what #${n} is blocked by: $(why)"
  while IFS= read -r b; do
    [ -z "${b}" ] || EDGES+="${b} ${n}"$'\n'
  done <<< "${blockers}"
done <<< "${LEFT}"

ORDER=$({ printf '%s' "${LEFT}"; printf '%s' "${EDGES}"; } | awk '
  NF == 1 { if (!($1 in node)) { node[$1] = 1; indeg[$1] = 0; count++ } next }
  NF == 2 && ($1 in node) && ($2 in node) && $1 != $2 && !seen[$1 " " $2]++ { indeg[$2]++; out[$1] = out[$1] " " $2 }
  END {
    while (done_n < count) {
      best = ""
      for (n in node) if (!done[n] && indeg[n] == 0 && (best == "" || n + 0 < best + 0)) best = n
      if (best == "") {
        for (n in node) if (!done[n] && (best == "" || n + 0 < best + 0)) best = n
        print "cycle " best
      }
      done[best] = 1; done_n++
      print best
      k = split(out[best], o, " ")
      for (i = 1; i <= k; i++) indeg[o[i]]--
    }
  }')
CYCLES=$(awk '$1 == "cycle" { print "#" $2 }' <<< "${ORDER}")
ORDER=$(awk 'NF == 1' <<< "${ORDER}")
[ -z "${CYCLES}" ] \
  || echo "Warning: the blocked-by links of milestone ${HOST_VERSION} have a cycle; it was broken at $(paired_join ', ' "${CYCLES}")" >&2

CONTEXT="Synced the tickets of ${REPO_NAME} and ${LIBRARY}."
[ -z "${SKIPPED}" ] || CONTEXT+=" Left out: $(paired_join ', ' "${SKIPPED}")."
if [ -z "${ORDER}" ]; then
  CONTEXT+=" No open issue of milestone ${HOST_VERSION} is left to queue."
  echo "${CONTEXT}" >&2
  paired_emit "${CONTEXT}" --arg paired_queue_command ""
  exit 0
fi
COMMAND="conductor queue add ${REPO_NAME} --base release/${HOST_VERSION} $(paired_join ' ' "$(sed 's/^/#/' <<< "${ORDER}")")"
[ -z "${CYCLES}" ] || CONTEXT+=" The blocked-by links have a cycle, broken at $(paired_join ', ' "${CYCLES}")."
CONTEXT+=" Nothing was queued; to queue the milestone's tickets on release/${HOST_VERSION}, in the order of their blocked-by links: ${COMMAND}"
printf '%s\n' "${COMMAND}" >&2
paired_emit "${CONTEXT}" --arg paired_queue_command "${COMMAND}"

#!/usr/bin/env bash
# Read a PR's checks. Source this file after lib-gh-retry.sh:
#   source "$(lib_path lib-pr-checks.sh)"
#
# read_required_checks PR_NUMBER [REPO]
#   REPO (owner/name), when given, is passed as --repo (squash-merge passes it on every
#   gh call, #3414). Sets CHECKS to a JSON array of {name, bucket, link} and returns 0 (link is what
#   lib-ci-rerun.sh finds a failing check's Actions job by, #4304). gh pr checks exits 1
#   for a failing check and 8 for a pending one, still printing the JSON: that JSON is
#   used whatever the exit code. Only gh's own "no required checks reported" message, or
#   "no checks reported" (a repo with no CI, or a push whose checks aren't registered yet,
#   #3782), means an empty list. CHECKS_EMPTY_REASON says which of the two it was, for the
#   caller's warning; it is only meaningful when CHECKS is empty. Any other failure with no
#   JSON returns 1 with the reason in CHECKS_ERROR.
#   CHECKS_RAW, CHECKS_RAW_ERROR and CHECKS_RAW_EXIT are gh's stdout, stderr and exit status as
#   they were. An answer that is empty or cut off gives an empty CHECKS too, and only they tell it
#   from "no checks" (#4126).
#   A check gh lists as cancelled counts as the newest run of that check on its commit (#4775):
#   gh pr checks reads the PR's head only, so a run of an older commit never counts, but it keeps
#   one run per name by startedAt, and a queued run has none, so after a close and reopen the
#   cancelled older run of the same commit wins over its newer one. For an entry with bucket
#   cancel and an Actions job link, the check run's commit is read (repos/R/check-runs/ID), then
#   that commit's runs of the name (repos/R/commits/SHA/check-runs?check_name=...). When one has a
#   higher ID, its bucket and link replace the entry's, mapped as gh maps them. A cancelled check
#   with no newer run, or a lookup that fails (one Note on stderr), stays cancel: failed.
#
# read_all_checks PR_NUMBER [REPO]
#   Reads every check, required or not (#4105). Sets ALL_CHECKS to a JSON array of
#   {name, bucket, link} and returns 0, or returns 1 with the reason in ALL_CHECKS_ERROR, by the
#   same rules as read_required_checks, whose variables it leaves alone. A cancelled check is read
#   as in read_required_checks.
#
# pr_runs_no_ci BASE_BRANCH
#   Returns 0 only when .conductor/pipeline.toml on origin/BASE_BRANCH says that the repo's
#   PRs run no CI (#3812):
#     [ci]
#     runs_on_prs = false   # default: true; `pr_checks` is its old name (#4605)
#   The caller then doesn't wait for checks to register. Call it only once the required checks
#   were read and either none are reported, or all have passed and only checks that aren't
#   required would be waited for (the release run's WAIT_ALL_CHECKS, #4105): a required check
#   that is reported always counts. The base branch is fetched and is
#   the only place read, never the worktree or the environment, so a PR can't change the setting
#   for its own merge. Anything else returns 1 (wait): no file, no key or true silently, a
#   failed fetch, both names or any other value with a note on stderr. The key is read with
#   setting_value (lib-setting-names.sh), which sets SETTING_KEY_USED to the name the file used.
#
# read_rule_required_contexts BASE [REPO]
#   The status check contexts the base branch's rules require (#4269): the required_status_checks
#   rules of its active rulesets (gh api repos/R/rules/branches/BASE), plus classic branch
#   protection's required checks. Sets RULE_CONTEXTS to the unique names, one per line, and
#   returns 0. REPO defaults to gh's {owner}/{repo} (the cwd repo). A failed ruleset read
#   returns 1 with the reason in RULE_CONTEXTS_ERROR. Classic protection answers 404 when the
#   branch isn't protected (none); any other failure there (often a 403: reading it needs admin
#   rights the merger may lack) prints a note and keeps the ruleset result.
#
# add_unregistered_required BASE [REPO]
#   Call after read_required_checks. gh pr checks --required lists only the required checks
#   that exist on the head, so a check that registers late (a job that needs other jobs) is
#   missing, and the rest can read green before it exists (#4269). This appends
#   {name, bucket: "pending", unregistered: true} to CHECKS for each context the rules require
#   that isn't there. A context is matched by name only, whatever app reports it. The rules are
#   read once per process. When they can't be read, it warns once and leaves CHECKS as it is,
#   so the caller waits only for the required checks gh reports. An empty BASE does nothing.
#
# unregistered_required CHECKS_JSON NAMED
#   Prints the comma-separated names of the required checks that haven't registered on the head
#   (#4628): the entries of CHECKS_JSON that add_unregistered_required appended, then each name of
#   the comma-separated NAMED that CHECKS_JSON doesn't list. A check gh reports, even a pending
#   one, has registered. Prints "" when every one has; wait-for-pr-checks.sh reads a conflicting
#   PR with an unregistered check as one GitHub starts no checks for.
# Shared by check-pr-ready.sh, wait-for-pr-checks.sh and squash-merge.sh so they can't drift (#3436).

# shellcheck source=lib-setting-names.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); if [ -f "$d/lib-setting-names.sh" ]; then
  echo "$d/lib-setting-names.sh"; else lib_path lib-setting-names.sh; fi)"

# _read_pr_checks PR_NUMBER REPO LABEL GH_ARGS...
#   The gh call and error handling both readers share. GH_ARGS go to gh pr checks and LABEL
#   names the list in the error. Sets _PR_CHECKS, _PR_CHECKS_ERROR and _PR_CHECKS_NONE (true
#   when gh said "no checks reported"), and returns as read_required_checks does.
_read_pr_checks() {
  local pr="$1" repo="$2" label="$3" err_file rc=0
  shift 3
  local repo_args=()
  [ -z "${repo}" ] || repo_args=(--repo "${repo}")
  _PR_CHECKS="[]"
  _PR_CHECKS_ERROR=""
  _PR_CHECKS_NONE=false
  err_file=$(mktemp "${TMPDIR:-/tmp}/pr_checks_err.XXXXXX")
  _PR_CHECKS=$(gh_retry gh pr checks "${pr}" ${repo_args[@]+"${repo_args[@]}"} "$@" 2>"${err_file}") || rc=$?
  _PR_CHECKS_RAW="${_PR_CHECKS}"
  _PR_CHECKS_RAW_ERROR=$(cat "${err_file}")
  _PR_CHECKS_RAW_EXIT="${rc}"
  if ! printf '%s' "${_PR_CHECKS}" | jq -e 'type == "array"' >/dev/null 2>&1; then
    _PR_CHECKS="[]"
    if [ "${rc}" -ne 0 ] && ! grep -qiE '^no (required )?checks reported' "${err_file}"; then
      _PR_CHECKS_ERROR="could not read ${label} for PR #${pr} (gh exit ${rc}): $(head -c 300 "${err_file}" | tr '\n' ' ')"
      # The queue runner retries a merge whose step log has gh_retry's gave-up line (#4265).
      gh_retry_relay_marker "${err_file}"
      rm -f "${err_file}"
      return 1
    fi
    if grep -qi '^no checks reported' "${err_file}"; then
      _PR_CHECKS_NONE=true
    fi
  fi
  rm -f "${err_file}"
  _newest_of_cancelled "${repo}"
  return 0
}

# _newest_of_cancelled REPO
#   Replaces each cancelled entry of _PR_CHECKS that has an Actions job link by the newest run of
#   its name on its commit, when that is a newer one (read_required_checks, #4775). The job ID in
#   the link is the check run's ID. Anything that can't be read leaves the entry as it is.
_newest_of_cancelled() {
  local repo="${1:-}" cancelled first sha name id runs newest err_file failed=""
  [ -n "${repo}" ] || repo='{owner}/{repo}'
  cancelled=$(printf '%s' "${_PR_CHECKS}" | jq -r '.[] | select(.bucket == "cancel")
    | (.link // "" | capture("/actions/runs/[0-9]+/job/(?<id>[0-9]+)")?) as $m
    | select($m != null) | "\($m.id)\t\(.name)"' 2>/dev/null) || return 0
  [ -n "${cancelled}" ] || return 0
  first="${cancelled%%$'\t'*}"
  err_file=$(mktemp "${TMPDIR:-/tmp}/pr_checks_cancel_err.XXXXXX")
  sha=$(gh_retry gh api "repos/${repo}/check-runs/${first}" 2>"${err_file}" \
    | jq -r '.head_sha // empty' 2>/dev/null) || sha=""
  if [ -z "${sha}" ]; then
    failed="could not read the commit of check run ${first}: $(head -c 200 "${err_file}" | tr '\r\n' '  ')"
  else
    while IFS=$'\t' read -r id name; do
      runs=$(gh_retry gh api "repos/${repo}/commits/${sha}/check-runs?check_name=$(jq -rn --arg n "${name}" '$n | @uri')&filter=all&per_page=100" 2>"${err_file}") \
        && newest=$(printf '%s' "${runs}" | jq -ce --argjson id "${id}" '
          (.check_runs | max_by(.id)) as $r | if $r == null or $r.id <= $id then {} else
          {link: $r.html_url, bucket: (if $r.status != "completed" then "pending"
            else {success: "pass", skipped: "skipping", neutral: "skipping", cancelled: "cancel",
                  stale: "pending"}[$r.conclusion // ""] // "fail" end)} end' 2>/dev/null) || {
        failed="could not read the runs of ${name} on ${sha}: $(head -c 200 "${err_file}" | tr '\r\n' '  ')"
        continue
      }
      [ "${newest}" != "{}" ] || continue
      runs=$(printf '%s' "${_PR_CHECKS}" | jq -c --arg name "${name}" --arg id "${id}" --argjson n "${newest}" '
        map(if .name == $name and .bucket == "cancel" and ((.link // "") | test("/job/\($id)$")) then . + $n else . end)') \
        && _PR_CHECKS="${runs}"
    done <<< "${cancelled}"
  fi
  gh_retry_relay_marker "${err_file}"
  rm -f "${err_file}"
  [ -z "${failed}" ] || echo "Note: a cancelled check counts as failed, as gh lists it: ${failed}" >&2
  return 0
}

read_required_checks() {
  local rc=0
  _read_pr_checks "$1" "${2:-}" "required checks" --required --json name,bucket,link || rc=$?
  CHECKS="${_PR_CHECKS}"
  CHECKS_ERROR="${_PR_CHECKS_ERROR}"
  # shellcheck disable=SC2034 # read by lib-pr-facts.sh
  CHECKS_RAW="${_PR_CHECKS_RAW}" CHECKS_RAW_ERROR="${_PR_CHECKS_RAW_ERROR}" CHECKS_RAW_EXIT="${_PR_CHECKS_RAW_EXIT}"
  CHECKS_EMPTY_REASON="no required checks reported"
  [ "${_PR_CHECKS_NONE}" = false ] || CHECKS_EMPTY_REASON="no checks reported"
  return "${rc}"
}

read_all_checks() {
  local rc=0
  _read_pr_checks "$1" "${2:-}" "all checks" --json name,bucket,link || rc=$?
  ALL_CHECKS="${_PR_CHECKS}"
  ALL_CHECKS_ERROR="${_PR_CHECKS_ERROR}"
  return "${rc}"
}

pr_runs_no_ci() {
  local base="$1" text err rc=0
  [ -n "${base}" ] || return 1
  if ! err=$(git fetch --quiet origin "${base}" 2>&1); then
    echo "Note: could not fetch origin/${base} to read [ci] runs_on_prs, so waiting for checks as usual: $(printf '%s' "${err}" | tr '\r\n' '  ' | head -c 300)" >&2
    return 1
  fi
  text=$(git show "origin/${base}:.conductor/pipeline.toml" 2>/dev/null) || return 1
  setting_value "${text}" ci runs_on_prs || rc=$?
  case "${rc}" in
    0) ;;
    2)
      echo "Note: .conductor/pipeline.toml on origin/${base}: ${SETTING_ERROR}; waiting for checks as usual." >&2
      return 1 ;;
    *) return 1 ;;
  esac
  case "${SETTING_VALUE}" in
    false) return 0 ;;
    true) return 1 ;;
    *)
      echo "Note: [ci] ${SETTING_KEY_USED} in .conductor/pipeline.toml on origin/${base} must be true or false, got ${SETTING_VALUE}; waiting for checks as usual." >&2
      return 1 ;;
  esac
}

read_rule_required_contexts() {
  local base="$1" repo="${2:-}" err_file rc=0 rules protection
  RULE_CONTEXTS=""
  RULE_CONTEXTS_ERROR=""
  [ -n "${repo}" ] || repo='{owner}/{repo}'
  err_file=$(mktemp "${TMPDIR:-/tmp}/rule_contexts_err.XXXXXX")
  rules=$(gh_retry gh api "repos/${repo}/rules/branches/${base}" --paginate \
    --jq '.[] | select(.type == "required_status_checks") | .parameters.required_status_checks[]?.context' \
    2>"${err_file}") || rc=$?
  if [ "${rc}" -ne 0 ]; then
    RULE_CONTEXTS_ERROR="gh exit ${rc}: $(head -c 300 "${err_file}" | tr '\r\n' '  ')"
    gh_retry_relay_marker "${err_file}"
    rm -f "${err_file}"
    return 1
  fi
  rc=0
  protection=$(gh_retry gh api "repos/${repo}/branches/${base}/protection/required_status_checks" \
    --jq '(.contexts // [])[], ((.checks // [])[] | .context)' 2>"${err_file}") || rc=$?
  if [ "${rc}" -ne 0 ]; then
    protection=""
    if ! grep -qiE 'HTTP 404|not protected|not found' "${err_file}"; then
      echo "Note: could not read ${base}'s classic branch protection (gh exit ${rc}: $(head -c 200 "${err_file}" | tr '\r\n' '  ')); using its rulesets only." >&2
    fi
  fi
  rm -f "${err_file}"
  RULE_CONTEXTS=$(printf '%s\n%s\n' "${rules}" "${protection}" | tr -d '\r' | awk 'NF && !seen[$0]++')
  return 0
}

# Cached per process by add_unregistered_required: unset until read, then "ok" or "failed".
_RULES_READ=""
_RULES_READ_BASE=""
add_unregistered_required() {
  local base="$1" repo="${2:-}"
  [ -n "${base}" ] || return 0
  if [ -z "${_RULES_READ}" ] || [ "${_RULES_READ_BASE}" != "${base}" ]; then
    _RULES_READ_BASE="${base}"
    if read_rule_required_contexts "${base}" "${repo}"; then
      _RULES_READ=ok
    else
      _RULES_READ=failed
      echo "Warning: could not read the required checks in ${base}'s branch rules (${RULE_CONTEXTS_ERROR}); waiting only for the required checks gh reports." >&2
    fi
  fi
  [ "${_RULES_READ}" = ok ] && [ -n "${RULE_CONTEXTS}" ] || return 0
  CHECKS=$(printf '%s' "${CHECKS}" | jq -c --arg ctx "${RULE_CONTEXTS}" '
    . as $checks
    | ($ctx | split("\n") | map(select(. != ""))) as $required
    | $checks + [ $required[] | select(. as $n | all($checks[]; .name != $n))
                  | {name: ., bucket: "pending", unregistered: true} ]')
  return 0
}

unregistered_required() {
  jq -rn --argjson checks "$1" --arg named "$2" '
    ($checks | map(.name)) as $listed
    | [ ($checks[] | select(.unregistered == true) | .name),
        ($named | split(",") | map(sub("^ +"; "") | sub(" +$"; "")) | .[]
          | select(. != "" and (. as $n | all($listed[]; . != $n)))) ]
    | reduce .[] as $n ([]; if index([$n]) then . else . + [$n] end)
    | join(", ")'
}

#!/usr/bin/env bash
# lib-review-issues.sh — file the issues of a review: its off-diff findings and the warnings that
# don't block (#3090, #3722).
# Source this file: source "$(lib_path lib-review-issues.sh)", after lib-check-text.sh.
#
# file_review_issues REVIEW FILED
#   Files the `issues` of REVIEW, the answer of `conductor pipeline review-body`, and writes
#   FILED: a JSON array with the {key, number, url} of each issue it filed, which that command
#   takes as `filed`. Filing is best effort: what goes wrong is a warning and the issue is left
#   out, never a failed step.
#
#   An issue is skipped when an open one already has its "(file:line)" title ending, or when its
#   text names a private registered repo (#4176). The first label says what kind of issue it is.
#   The others come from a reviewer that read the PR, so only those in OFF_DIFF_LABEL_ALLOWLIST
#   are created or applied (#3539).
#
# Reads OWNER_REPO, OFF_DIFF_LABEL_ALLOWLIST and, to link a filed issue's ticket to the PR's,
# TICKET_SOURCE_ID and CONDUCTOR_REPO.
# Bash 3.2 compatible.

# _ensure_label NAME [COLOR DESCRIPTION] — create a label that doesn't exist yet. Any other
# failure is logged, not hidden (#3081).
_ensure_label() {
  local err
  err=$(gh label create "$1" --color "${2:-ededed}" --description "${3:-}" 2>&1) && return 0
  case "${err}" in
    *"already exists"*) ;;
    *) echo "Warning: could not create label $1: ${err}" >&2 ;;
  esac
}

# _ensure_kind_label NAME — the same for a label that says what kind of issue it is.
_ensure_kind_label() {
  case "$1" in
    conductor-off-diff) _ensure_label "$1" "0075ca" "Finding in unchanged/removed code, not blocking the PR" ;;
    *) _ensure_label "$1" "fbca04" "Warning from a conductor review, not blocking the PR" ;;
  esac
}

# _check_labels NUMBER LABEL... — GitHub silently drops labels on create when the caller lacks
# push access. Read them back, add the missing ones, and warn when that fails too (#3081).
_check_labels() {
  local number="$1" applied label missing="" err
  shift
  applied=$(gh issue view "${number}" --json labels -q '[.labels[].name] | .[]' 2>/dev/null || true)
  for label in "$@"; do
    grep -qxF -- "${label}" <<< "${applied}" || missing="${missing:+${missing},}${label}"
  done
  [ -n "${missing}" ] || return 0
  if err=$(gh issue edit "${number}" --add-label "${missing}" 2>&1); then
    echo "Applied labels ${missing} to #${number} after create dropped them"
  else
    echo "Warning: issue #${number} was created without labels [${missing}]: ${err}" >&2
    echo "         The reviewer identity likely lacks permission to label issues." >&2
  fi
}

# _upsert_ticket NUMBER URL TITLE BODY LABELS — keep the issue as a conductor ticket linked to the
# PR's.
_upsert_ticket() {
  [ -n "${TICKET_SOURCE_ID:-}" ] && [ -n "${CONDUCTOR_REPO:-}" ] || return 0
  conductor tickets upsert "${CONDUCTOR_REPO}" --source-type github --source-id "$1" \
    --title "$3" --state open --body "$4" --url "$2" --labels "$5" --parent "${TICKET_SOURCE_ID}" 2>/dev/null \
    || echo "Warning: conductor ticket upsert failed for issue #$1 (non-fatal)" >&2
}

# _file_issue ISSUE OPEN — file ISSUE (JSON) unless OPEN (JSON, the open issues) has it, and set
# ISSUE_URL to its URL. Returns 1 when it wasn't filed.
_file_issue() {
  local issue="$1" open="$2" key title body kind what label number
  local labels=() args=()
  ISSUE_URL=""
  key=$(jq -r '.key' <<< "${issue}")
  title=$(jq -r '.title' <<< "${issue}")
  body=$(jq -r '.body' <<< "${issue}")
  kind=$(jq -r '.labels[0]' <<< "${issue}")
  what="non-blocking warning"
  [ "${kind}" != "conductor-off-diff" ] || what="off-diff"

  # The key with its parentheses, so that foo.rs:3 doesn't match foo.rs:38.
  if jq -e --arg ref "(${key})" 'any(.[]; .title | contains($ref))' <<< "${open}" >/dev/null; then
    echo "Skipping already-tracked ${what} finding: ${key}"
    return 1
  fi
  if ! check_text_string_before_post "${OWNER_REPO:-}" "${title}
${body}"; then
    echo "Warning: did not file ${what} issue for ${key}: it names a private registered repo (${CHECK_TEXT_MATCHES}) — skipping." >&2
    return 1
  fi
  _ensure_kind_label "${kind}"
  labels=("${kind}")
  while IFS= read -r label; do
    [ -n "${label}" ] || continue
    if grep -qxF -- "${label}" <<< "${OFF_DIFF_LABEL_ALLOWLIST// /$'\n'}"; then
      _ensure_label "${label}"
      labels+=("${label}")
    else
      echo "Warning: ignoring ${what} label ${label} (not in the allowlist)" >&2
    fi
  done < <(jq -r '.labels[1:][]' <<< "${issue}")
  for label in "${labels[@]}"; do args+=(--label "${label}"); done

  if ! ISSUE_URL=$(gh issue create --title "${title}" "${args[@]}" --body "${body}"); then
    echo "Warning: could not file ${what} issue for ${key} — skipping." >&2
    return 1
  fi
  ISSUE_URL=$(tail -n 1 <<< "${ISSUE_URL}")
  echo "Filed ${what} issue: ${ISSUE_URL}"
  number=$(grep -o '[0-9]*$' <<< "${ISSUE_URL}" || true)
  [ -n "${number}" ] || return 0
  _check_labels "${number}" "${labels[@]}"
  _upsert_ticket "${number}" "${ISSUE_URL}" "${title}" "${body}" "$(IFS=,; echo "${labels[*]}")"
}

file_review_issues() {
  local review="$1" filed="$2" issue open lines=""
  echo '[]' > "${filed}"
  jq -e '.issues | length > 0' "${review}" >/dev/null || return 0
  # All open issues, not only the labelled ones: GitHub drops labels an identity may not set, so
  # a label filter would miss them (#3081).
  if ! open=$(gh issue list --state open --limit 1000 --json title,url); then
    echo "Warning: could not list open issues for dedup — already-tracked findings may be filed again." >&2
    open="[]"
  fi
  while IFS= read -r issue; do
    _file_issue "${issue}" "${open}" || continue
    lines="${lines}$(jq -c --arg url "${ISSUE_URL}" '{key, url: $url, number: (($url | capture("(?<n>[0-9]+)$").n | tonumber)? // null)}' <<< "${issue}")
"
  done < <(jq -c '.issues[]' "${review}")
  jq -cs . <<< "${lines}" > "${filed}"
}

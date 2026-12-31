#!/usr/bin/env bash
# lib-pr-facts.sh — the facts check-pr-ready.sh decides on (#4730). It reads the PR from GitHub, and
# `conductor pipeline pr-facts` turns that, the git history and conductor's database into one JSON
# document. The rules of the document are conductor-core's pipeline::pr_facts, with its unit tests.
# Source it after lib-path.sh, lib-gh-retry.sh, lib-pr-checks.sh, lib-review-pipeline.sh and
# lib-review-delivery.sh; it defines functions and runs nothing.
#
# facts_start
#   Makes the scratch directory FACTS_DIR and removes it at exit (it sets the EXIT trap).
#
# hold NAME CMD...
#   Runs CMD in this shell and keeps its stdout, stderr and exit status under NAME. Never fails.
#   Every fact is read before the first decision, so the error of a read is held back until it is
#   what ends the check: gh_retry's gave-up line on stderr makes the queue retry the merge, which a
#   deliberate refusal must not. The stderr of a command that worked is shown.
# held_ok NAME      Did it succeed?
# held_error NAME   Prints its stderr on one line.
# show_held NAME    Copies its stderr to stderr.
#
# gather_facts PR
#   Reads what the document needs from GitHub: what gather_pr reads, and checks (sets CHECKS and
#   CHECKS_ERROR, read_required_checks). An answer about the checks that is empty or cut off reaches
#   the document as it is, so it counts as unreadable and not as none.
# gather_pr PR
#   Reads pr, default_branch, repository and reviews (sets POSTED and POSTED_RAW, posted_reviews).
# checks_listed     Does GitHub list a required check?
#
# read_facts
#   Fetches the PR's base branch (held as base_fetch), and sets FACTS to the document and BASE_BRANCH
#   to the branch. Call it again after CHECKS changed or gather_replies ran. Returns 1 with the
#   reason in FACTS_ERROR when the command fails. A fact that can't be read is no failure: it is
#   null, and `unread` says why. FACTS_NOTES is what the command said on stderr about how it read
#   them. Reads the step's inputs from the variables check-pr-ready.sh checked.
#
# fact JQ           Prints what the filter JQ gives for FACTS, as `jq -r` does.
# unread FACT       Prints why FACT, a path such as review.covers_head, is null; nothing when it isn't
#                   listed as unreadable.
#
# gather_replies PR
#   Fetches the replies on the PR for the next read_facts (fetch-pr-replies.sh, the ones the next
#   review reads). Returns 1, with a note on stderr, when they can't be read.
# replies_unread TEXT   That note.
# Bash 3.2 compatible; needs jq.

FACTS=""
FACTS_ERROR=""
# shellcheck disable=SC2034 # read by lib-pr-ready.sh
FACTS_NOTES=""

facts_start() {
  FACTS_DIR=$(mktemp -d "${TMPDIR:-/tmp}/pr_facts.XXXXXX") || return 1
  trap 'rm -rf "${FACTS_DIR}"' EXIT
}

hold() {
  local at="${FACTS_DIR}/$1" rc=0
  shift
  "$@" >"${at}.out" 2>"${at}.err" || rc=$?
  echo "${rc}" >"${at}.rc"
  [ "${rc}" -ne 0 ] || cat "${at}.err" >&2
}
held_ok() { [ "$(cat "${FACTS_DIR}/$1.rc" 2>/dev/null)" = 0 ]; }
held_error() { tr '\r\n' '  ' <"${FACTS_DIR}/$1.err"; }
show_held() { cat "${FACTS_DIR}/$1.err" >&2; }

gather_facts() {
  gather_pr "$1"
  hold checks read_required_checks "$1"
}

gather_pr() {
  hold pr gh_retry gh pr view "$1" \
    --json number,title,body,isDraft,state,baseRefName,headRefName,headRefOid,mergeable,reviewDecision,latestReviews,url
  hold default_branch gh_retry gh repo view --json defaultBranchRef -q .defaultBranchRef.name
  hold repository gh_retry gh repo view --json nameWithOwner -q .nameWithOwner
  if held_ok repository; then
    # Formal reviews or review comments, whichever the repo's review delivery uses (#3626).
    hold reviews posted_reviews "$(cat "${FACTS_DIR}/repository.out")" "$1"
    printf '%s\n' "${POSTED_RAW}" >"${FACTS_DIR}/reviews.out"
  else
    cp "${FACTS_DIR}/repository.err" "${FACTS_DIR}/reviews.err"
    echo 1 >"${FACTS_DIR}/reviews.rc"
    : >"${FACTS_DIR}/reviews.out"
  fi
}

checks_listed() { [ "$(jq 'length' <<<"${CHECKS}")" -gt 0 ]; }

# _checks_input — what the document reads the checks from: gh's own answer, or CHECKS when it lists
# some, since the caller may have added to it.
_checks_input() {
  local text="${CHECKS_RAW}"
  if checks_listed; then text="${CHECKS}"; fi
  printf '%s\n' "${text}" >"${FACTS_DIR}/gh_checks.out"
  printf '%s\n' "${CHECKS_RAW_ERROR}" >"${FACTS_DIR}/gh_checks.err"
  echo "${CHECKS_RAW_EXIT}" >"${FACTS_DIR}/gh_checks.rc"
}

# _facts_input — the input of `pipeline pr-facts`, as its --help describes it. Everything of any
# length goes through files: a PR can have more file names than an argument list holds.
_facts_input() {
  local name run="" shown="" args=()
  for name in pr default_branch reviews gh_checks base_fetch replies; do
    [ -f "${FACTS_DIR}/${name}.rc" ] || continue
    args+=(--rawfile "${name}_out" "${FACTS_DIR}/${name}.out" --rawfile "${name}_err" "${FACTS_DIR}/${name}.err"
      --argjson "${name}_rc" "$(cat "${FACTS_DIR}/${name}.rc")")
  done
  if [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]]; then run="${WORKFLOW_RUN_ID}"; fi
  if [[ "${SHOWN_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]]; then shown="${SHOWN_RUN_ID}"; fi
  jq -n "${args[@]}" --arg delivery "$(review_delivery 2>/dev/null || echo review)" \
    --arg bots "${TRUSTED_REVIEW_BOTS:-}" --arg recipe "${RECIPE_PATH}" --arg pattern "${REVIEW_PIPELINE_RE}" \
    --arg ticket "${TICKET_SOURCE_ID:-}" --arg run "${run}" \
    --arg shown_run "${shown}" --arg signed_off_sha "${SIGNED_OFF_SHA}" --arg signed_off "${SIGNED_OFF}" \
    --arg confirm "${CONFIRM}" --arg ask_sign_off "${ASK_SIGN_OFF}" --arg after_gate "${AFTER_GATE}" \
    --arg auto_rereview "${AUTO_REREVIEW}" --arg wait_for_checks "${WAIT_FOR_CHECKS}" \
    --arg defer_base "${DEFER_BASE}" --arg after_conflict "${POST_CONFLICT}" --arg dry_run "${DRY_RUN}" '
    $ARGS.named as $v
    | def held($n): if $v[$n + "_rc"] == null then null
        else {exit: $v[$n + "_rc"], stdout: $v[$n + "_out"], stderr: $v[$n + "_err"]} end;
      def set: if . == "" then null else . end;
      {pr: held("pr"), default_branch: held("default_branch"), reviews: held("reviews"), checks: held("gh_checks"),
       base_fetch: held("base_fetch"), replies: held("replies"),
       delivery: $delivery, trusted_bots: $bots, recipe_path: $recipe, pipeline_file_pattern: $pattern,
       ticket: ($ticket | set), run_id: ($run | set),
       shown_run_id: ($shown_run | set), signed_off_sha: ($signed_off_sha | set),
       request: (["confirm", "ask_sign_off", "after_gate", "signed_off", "auto_rereview", "wait_for_checks", "defer_base",
                  "after_conflict", "dry_run"] | map({key: ., value: ($v[.] == "true")}) | from_entries)}'
}

read_facts() {
  FACTS=""
  FACTS_ERROR=""
  BASE_BRANCH=$(jq -r '.baseRefName // ""' "${FACTS_DIR}/pr.out" 2>/dev/null) || BASE_BRANCH=""
  hold base_fetch git fetch --quiet origin "${BASE_BRANCH}"
  _checks_input
  if ! _facts_input >"${FACTS_DIR}/input.json"; then
    FACTS_ERROR="could not write the input of pipeline pr-facts"
    return 1
  fi
  if pipeline_conductor pipeline pr-facts --input "${FACTS_DIR}/input.json"; then
    FACTS="${PC_OUT}"
    FACTS_NOTES="${PC_ERR}"
    return 0
  fi
  if pipeline_conductor_unavailable; then
    FACTS_ERROR="this conductor can't collect the facts for the merge (it needs 0.53.0 or later)"
  else
    FACTS_ERROR="could not collect the facts for the merge: $(printf '%s\n' "${PC_ERR}" | tail -n 1 | cut -c1-300)"
  fi
  return 1
}

fact() { jq -r "$1" <<<"${FACTS}"; }
unread() { jq -r --arg fact "$1" 'first(.unreadable[] | select(.fact == $fact) | .message) // ""' <<<"${FACTS}"; }

replies_unread() {
  echo "Note: could not read the replies on PR #${PR_NUMBER} ($(printf '%s' "$*" | tr '\r\n' '  ' | cut -c1-300)); treating the sign-off findings as unanswered." >&2
}

# _fetch_replies PR — what fetch-pr-replies.sh prints between its FLOW_OUTPUT markers.
_fetch_replies() {
  local out rc=0
  out=$(PR_NUMBER="$1" TRUSTED_REVIEW_BOTS="${TRUSTED_REVIEW_BOTS:-}" bash "$(lib_path fetch-pr-replies.sh)") || rc=$?
  printf '%s\n' "${out}" | sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' | sed '1d;$d'
  return "${rc}"
}

gather_replies() {
  local file="${FACTS_DIR}/replies.out" context
  # Its warnings (a comment list it couldn't read) are shown even when it succeeds.
  hold replies _fetch_replies "$1"
  if ! held_ok replies; then
    show_held replies
    replies_unread "fetch-pr-replies.sh exited $(cat "${FACTS_DIR}/replies.rc"): $(tail -c 300 "${FACTS_DIR}/replies.err")"
    return 1
  fi
  jq -e '.replies | arrays' "${file}" >/dev/null 2>&1 \
    || { replies_unread "fetch-pr-replies.sh returned no reply list"; return 1; }
  # An empty list with a context that says why (no repository, reviews not fetched).
  context=$(jq -r '.context // ""' "${file}" 2>/dev/null) || context=""
  case "${context}" in *"no replies fetched"*) replies_unread "${context}"; return 1 ;; esac
}

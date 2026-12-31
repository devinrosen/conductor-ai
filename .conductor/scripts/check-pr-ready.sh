#!/usr/bin/env bash
# check-pr-ready.sh — first step of verify-and-merge (#3407), and its rechecks: may the current
# branch's PR be merged, and what has to happen first? It decides nothing itself (#4126):
#
# 1. lib-pr-facts.sh reads the PR from GitHub, and `conductor pipeline pr-facts` makes one document
#    of it, the git history and conductor's database.
# 2. The rules, pr-ready-rules.py, decide on that document. A repo can replace them. What each rule
#    asks for, and why, is said there.
# 3. `conductor pipeline pr-ready-check` holds the decision against the floor that no repo can change.
# 4. This script acts on it. It polls for checks that haven't registered, reruns a check, waits for
#    the rerun, merges the base in (lib-bring-in-base.sh) and prints the result.
#
# A refusal is one line, `FLOW_STOP: not merged: <reason>`, last on stderr, with exit 1: the engine
# then ends the run `stopped`, with that reason, and leaves the PR as it is (#3747). An error (a
# failed gh or git call, a bad input) has no such line, so the run shows as failed. The queue reads
# the reason: "a person must approve" parks the item for `queue approve`.
#
# Env vars. Those marked * must be true or false:
#   CONFIRM*          the workflow's confirm input: a person looks at the merge gate in any case
#   SIGNED_OFF*       the sign_off input, "true" when the queue reruns the merge after `queue approve`
#                     (#3496)
#   ASK_SIGN_OFF*     the ask_sign_off input, "true" in the queue: the human_review gate asks a person
#                     about a withheld review (#3846) and about removed tests (#4301)
#   AUTO_REREVIEW*    "true" has new commits reviewed, and the base merged in, instead of refusing
#   WAIT_FOR_CHECKS*  "true" emits checks_pending when required checks still run, instead of refusing
#                     (#3480)
#   AFTER_GATE*       "true" on the recheck after the gate, where nobody can be asked any more
#   SIGNED_OFF_SHA    record-gate-answer's signed_off_sha: the head a person signed off at that gate,
#                     empty when they weren't asked
#   DEFER_BASE*       "true" on every recheck in prepare-merge (#3855, #4331): a base that moved or
#                     conflicts doesn't refuse, and merge-prepared brings it in before the merge
#   POST_CONFLICT*    "true" on the recheck after an agent resolved a conflict: a sign-off of the
#                     review pipeline's changes from before it doesn't cover the resolution, so
#                     SIGNED_OFF counts as false and an earlier run's sign-off isn't looked up. An
#                     accepted finding holds as after any other commit (#4655)
#   WORKFLOW_RUN_ID   this run, whose repo is searched for acceptances and sign-offs
#   SHOWN_RUN_ID      what counts when WORKFLOW_RUN_ID is empty: a repo's prepare-merge older than
#                     1.18.0 passes only this one after a conflict
#   DRY_RUN           "true" merges, pushes, polls and reruns nothing
#   TICKET_SOURCE_ID  the linked issue of a PR that closes none
#   RECIPE_PATH       default .conductor/verify-recipe.md
#   TRUSTED_REVIEW_BOTS  the logins of the apps whose reviews count, separated by commas. GitHub
#                     reports such an app as author_association NONE
#   EMPTY_CHECKS_POLLS (default 8), EMPTY_CHECKS_INTERVAL (default 15 s): when GitHub lists no
#                     required check, how often to read them again, and the sleep before each read.
#                     Right after a push they aren't registered yet (#3642). The rechecks set 0, since
#                     wait-for-pr-checks came before them. There is no polling when the base says
#                     `[ci] runs_on_prs = false` in .conductor/pipeline.toml (#3812)
# ASK_SIGN_OFF and AFTER_GATE count as false when unset: a base merge can bring in this script while
# the run still has an older workflow definition.
#
# The marker says what follows:
#   pr_ready        verify and merge it
#   checks_pending  wait for the required checks, then check again
#   needs_rereview  run review-pr with rereview_scope and rereview_since
#   base_merged     the head has merges of the base that nothing reviewed: iterate-pr, wait, check again
#   base_conflicts  an agent resolves the conflict in conflict_files, then a review as above
# With it come:
#   pr_number, pr_title, pr_url, base_branch, head_sha, context
#   base_deferred   "true" when DEFER_BASE left a base that moved to merge-prepared
#   review_withheld, withheld_files: "true" when nobody approved a PR that changes the review pipeline
#                   yet, and those files as a JSON array in a string, [] when the review couldn't check
#   earlier_signed_off_sha, earlier_signed_off_run: an earlier run's sign-off of those changes that
#                   covers the head, so the gate doesn't ask again (#4649). Always present, empty without
#                   one, so that a recheck replaces an earlier step's values
#   rereview_since, rereview_scope: review-pr's inputs. The scope is full, incremental, or for merges of
#                   the base what `[review] rereview_after_conflict` says (#4211)
#   sign_off_findings, sign_off_review_id: the findings the gate must ask about, as a JSON array in a
#                   string, and their review. A removed or flipped test (#4301) has `earlier`: null, or
#                   an acceptance of the same test at an earlier commit, only to show. A finding
#                   accepted before a file it is about changed (#4520) has `kind: "accepted_finding"`,
#                   and `earlier` is that acceptance, with changed_files and their diff
#   linked_issues (separated by spaces), required_checks (names, separated by commas), conflict_files
#   merged_from     the head before the branch's first merge of the base (#3980), for merged-suites.sh.
#                   Left out without one
#
# A required check that an infrastructure error failed is rerun once and then counts as running (#4304,
# lib-ci-rerun.sh). With WAIT_FOR_CHECKS=false no later step waits, so this script does.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)"
# shellcheck source=lib-base-merge.sh
source "$(lib_path lib-base-merge.sh)"
# shellcheck source=lib-pr-checks.sh
source "$(lib_path lib-pr-checks.sh)"
# shellcheck source=lib-ci-rerun.sh
source "$(lib_path lib-ci-rerun.sh)"
# shellcheck source=lib-review-pipeline.sh
source "$(lib_path lib-review-pipeline.sh)"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-pr-facts.sh
source "$(lib_path lib-pr-facts.sh)"
# shellcheck source=lib-pr-ready.sh
source "$(lib_path lib-pr-ready.sh)"
# shellcheck source=lib-bring-in-base.sh
source "$(lib_path lib-bring-in-base.sh)"

# Both flatten the message to one line, so embedded command output can neither push the marker off the
# last line nor put a line of its own that starts with it.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

is_true() { [ "${1:-}" = "true" ]; }

# must_be_boolean NAME [INPUT]: INPUT is the workflow input that NAME comes from. Its value is never
# empty when the inputs resolve, so an empty one means it wasn't passed (#3449, #3454).
must_be_boolean() {
  case "${!1:-}" in
    true | false) ;;
    *) fail "$1 must be true or false, got '${!1:-}'${2:+ (the workflow\'s $2 input has no value)}" ;;
  esac
}
# number_or_default NAME DEFAULT: unset or empty takes the default.
number_or_default() {
  local v="${!1:-}"
  [ -n "${v}" ] || v="$2"
  [[ "${v}" =~ ^[0-9]+$ ]] || fail "$1 must be a whole number, got '${v}'"
  printf -v "$1" '%s' "${v}"
}

ASK_SIGN_OFF="${ASK_SIGN_OFF-false}"
AFTER_GATE="${AFTER_GATE-false}"
DEFER_BASE="${DEFER_BASE:-false}"
POST_CONFLICT="${POST_CONFLICT:-false}"
must_be_boolean CONFIRM confirm
must_be_boolean AUTO_REREVIEW auto_rereview
must_be_boolean WAIT_FOR_CHECKS wait_for_checks
must_be_boolean SIGNED_OFF sign_off
must_be_boolean ASK_SIGN_OFF ask_sign_off
must_be_boolean AFTER_GATE
must_be_boolean DEFER_BASE
must_be_boolean POST_CONFLICT
if is_true "${POST_CONFLICT}"; then SIGNED_OFF=false; fi
WORKFLOW_RUN_ID="${WORKFLOW_RUN_ID:-${SHOWN_RUN_ID:-}}"
SIGNED_OFF_SHA="${SIGNED_OFF_SHA:-}"
[[ "${SIGNED_OFF_SHA}" =~ ^([0-9a-f]{40})?$ ]] || fail "SIGNED_OFF_SHA is not a commit: '${SIGNED_OFF_SHA}'"
# dry_run is an engine built-in, always set when run by the workflow engine.
DRY_RUN="${DRY_RUN:-}"
RECIPE_PATH="${RECIPE_PATH:-.conductor/verify-recipe.md}"
number_or_default EMPTY_CHECKS_POLLS 8
number_or_default EMPTY_CHECKS_INTERVAL 15

# wait_for_registration: reads the checks again until GitHub lists one, unless the base says that the
# repo's PRs run no CI.
wait_for_registration() {
  local polls=0
  # Called for its notes on a setting that can't be used, and for the name the file has for it.
  pr_runs_no_ci "${BASE_BRANCH}" || true
  if [ "$(fact '.checks.kind // ""')" = none_expected ]; then
    echo "Note: origin/${BASE_BRANCH} sets [ci] ${SETTING_KEY_USED:-runs_on_prs} = false; not waiting for checks to register." >&2
    return 0
  fi
  echo "Note: ${CHECKS_EMPTY_REASON} yet for PR #${PR_NUMBER}; waiting up to $((EMPTY_CHECKS_POLLS * EMPTY_CHECKS_INTERVAL))s for them to register." >&2
  while [ "${polls}" -lt "${EMPTY_CHECKS_POLLS}" ]; do
    sleep "${EMPTY_CHECKS_INTERVAL}"
    hold checks read_required_checks "${PR_NUMBER}"
    polls=$((polls + 1))
    if ! held_ok checks || checks_listed; then break; fi
  done
  decide
}

# rerun_failed: judges the failing checks, and reruns them when an infrastructure error failed them all
# and nothing else refuses the PR.
rerun_failed() {
  local failing
  failing=$(jq -c '[.[] | select(.bucket == "fail" or .bucket == "cancel")]' <<<"${CHECKS}")
  ci_judge_failing "${failing}" "${PR_HEAD}"
  # `wait` without a judgement yet, as while a log can't be read: a later wait judges it again.
  CHECKS=$(jq -c --argjson judged "${CI_JUDGED_CHECKS}" --arg verdict "${CI_RERUN_VERDICT}" '
    map(. as $c | first($judged[] | select(.name == $c.name and .link == $c.link)
      | if $verdict == "wait" then .infrastructure_error = true else . end) // $c)' <<<"${CHECKS}")
  decide
  ! is_decision refuse || return 0
  ci_rerun_judged
  [ "${CI_RERUN_VERDICT}" = wait ] \
    || refuse "required check failing: $(jq -r 'map(.name) | join(", ")' <<<"${failing}")${CI_RERUN_SUFFIX}"
}

# wait_for_rerun: no later step waits for it. A refusal in there ends this script, with its FLOW_STOP
# line last on stderr. Afterwards the PR is read again: it may have changed meanwhile.
wait_for_rerun() {
  local script green
  echo "Note: waiting for the rerun of the required checks." >&2
  script=$(lib_path wait-for-pr-checks) || fail "could not find wait-for-pr-checks to wait for the rerun"
  PR_NUMBER="${PR_NUMBER}" REQUIRED_CHECKS=$(jq -r '[.[].name] | join(",")' <<<"${CHECKS}") \
    WAIT_ALL_CHECKS=false ON_FAIL=refuse DRY_RUN=false lib_run "${script}" >/dev/null || exit 1
  # It has just read the checks of this head, and they passed.
  green=$(jq -c 'map({name, link, bucket: "pass"})' <<<"${CHECKS}")
  gather_pr "${PR_NUMBER}"
  CHECKS="${green}"
  decide
}

BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo "")
{ [ -n "${BRANCH}" ] && [ "${BRANCH}" != "HEAD" ]; } || fail "not on a named branch"
LIST=$(gh_retry gh pr list --head "${BRANCH}" --state open --json number -q '.[0].number // empty') \
  || fail "could not list PRs for ${BRANCH}"
[[ "${LIST}" =~ ^[0-9]+$ ]] || refuse "no open PR for branch ${BRANCH}"
PR_NUMBER="${LIST}"

facts_start || fail "could not create a temporary directory"
gather_facts "${PR_NUMBER}"
held_ok pr || { show_held pr; fail "could not read PR #${PR_NUMBER}"; }
decide
PR_HEAD=$(fact '.pr.head // ""')

# A person may have answered the findings about removed tests, and the replies are read only then.
if is_true "${AUTO_REREVIEW}" && ! is_true "${DRY_RUN}" && [ -n "$(unread answered_by)" ] \
  && [ "$(fact '.acceptance == null and .review.covers_head.kind == "exact"')" = true ]; then
  if gather_replies "${PR_NUMBER}"; then
    decide
    [ -z "$(unread answered_by)" ] || replies_unread "$(unread answered_by)"
  fi
fi
if ! is_decision refuse && ! checks_listed; then
  if [ "${EMPTY_CHECKS_POLLS}" -gt 0 ] && ! is_true "${DRY_RUN}"; then wait_for_registration; fi
  if ! is_decision refuse && ! checks_listed; then
    echo "Warning: ${CHECKS_EMPTY_REASON} for PR #${PR_NUMBER}; continuing." >&2
  fi
fi
if is_decision refuse && [ "$(decided '.reasons[0].rule')" = required_checks ] && ! is_true "${DRY_RUN}" \
  && [ "$(fact '.checks.failed // [] | length')" -gt 0 ]; then
  rerun_failed
fi
if is_decision wait_for_checks && ! is_true "${WAIT_FOR_CHECKS}" && ! is_true "${DRY_RUN}"; then wait_for_rerun; fi

if is_decision refuse; then end_refused "${CI_RERUN_SUFFIX}"; fi
[ -z "${FACTS_NOTES}" ] || printf '%s\n' "${FACTS_NOTES}" >&2
is_decision ready || print_notes 0
TEXT=$(decided '.reasons[0].text')
case "$(decided '.decision')" in
  bring_in_base) bring_in_base ;;
  review_again)
    SCOPE=$(rereview_scope) || fail "${SCOPE}"
    TEXT="${TEXT/(scope resolution)/(scope ${SCOPE})}"
    emit needs_rereview "${PR_HEAD}" "${TEXT}" "$(decided '.review.since // ""')" "" "${SCOPE}" ;;
  wait_for_checks)
    is_true "${WAIT_FOR_CHECKS}" || is_true "${DRY_RUN}" || refuse "${TEXT}"
    emit checks_pending "${PR_HEAD}" "${TEXT}" ;;
  ready)
    DEFERRED=false
    if is_true "${DEFER_BASE}" && [ "$(fact '.base.kind // ""')" != contained ]; then
      echo "Note: origin/${BASE_BRANCH} moved again; sync-base merges it in before the merge." >&2
      DEFERRED=true
    fi
    emit pr_ready "${PR_HEAD}" "PR #${PR_NUMBER} is ready to verify: ${TEXT}, required checks green, base ${BASE_BRANCH}." \
      "" "" incremental "${DEFERRED}" ;;
esac

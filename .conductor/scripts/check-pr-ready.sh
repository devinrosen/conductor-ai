#!/usr/bin/env bash
# check-pr-ready.sh — first step of verify-and-merge (#3407). Refuses, with a one-line
# reason on stderr and exit 1, unless the current branch's PR is ready to be verified
# and merged. The reason becomes the step error.
# Env vars: CONFIRM (the workflow's confirm input; must be true or false), SIGNED_OFF (the
# sign_off input, "true" when the milestone queue reruns the merge after `queue approve`,
# #3496; must be true or false), ASK_SIGN_OFF (the ask_sign_off input, "true" when the milestone
# queue runs the merge: a withheld review passes here and is asked about at the human_review
# gate, #3846), AFTER_GATE ("true" only on recheck-after-conflicts: no gate follows any more),
# SIGNED_OFF_SHA (record-gate-answer's signed_off_sha: the head a person signed off at that gate,
# empty when they weren't asked), WORKFLOW_RUN_ID (this run, whose repo is searched for an
# acceptance, below; without it there is none), SHOWN_RUN_ID (the run ID that only the lookup of
# earlier acceptances to show uses, for the one recheck that leaves WORKFLOW_RUN_ID out),
# DRY_RUN, TICKET_SOURCE_ID (fallback
# for the linked issue), RECIPE_PATH (default .conductor/verify-recipe.md),
# AUTO_REREVIEW (must be true or false; "true" turns on the base-merge and new-commit paths below),
# WAIT_FOR_CHECKS (must be true or false; "true" emits checks_pending instead of refusing
# when required checks are still running, #3480),
# TRUSTED_REVIEW_BOTS (comma-separated bot logins whose reviews are trusted, e.g. the
# repo's conductor reviewer GitHub App; GitHub reports such a bot as author_association
# NONE, so without this its reviews never count),
# EMPTY_CHECKS_POLLS (default 8) and EMPTY_CHECKS_INTERVAL (default 15 s): when gh reports
# no required checks, how many more times to read them, and how long to sleep before each
# read, before treating the list as empty (#3642). Right after a push GitHub hasn't
# registered the checks yet. The recheck steps set EMPTY_CHECKS_POLLS=0, since
# wait-for-pr-checks has already waited before them. A dry run doesn't poll, and neither does a
# PR whose base branch says `[ci] runs_on_prs = false` in .conductor/pipeline.toml (the repo's PRs
# run no CI, #3812; pr_runs_no_ci in lib-pr-checks.sh). Checks that are reported always count,
# DEFER_BASE (true or false, default false; "true" on every recheck in prepare-merge, #3855,
# #4331): a base that moved or conflicts doesn't refuse. Other PRs merge while a gate, a review
# or the wait for CI runs, so that is normal there. base_deferred is then "true", and
# merge-prepared (its sync-base.sh) brings the base in before the merge. The head, the review and
# the required checks are still checked.
#
# Checks, in order: an open non-draft PR; not a release/* -> default branch PR; the
# repo's verify recipe exists on the branch, or the base gained it after the branch forked,
# in which case the base merge below brings it in (a dry run refuses, #3780); the local
# HEAD is the PR head; the latest trusted,
# non-dismissed conductor review is on the head and All Clear (a withheld approval
# needs a person's APPROVE, confirm, sign_off, or ask_sign_off); required checks pass; no conflicts; the
# branch contains its base (otherwise the base is merged in and pushed; the new head is
# unreviewed, so with AUTO_REREVIEW=true it emits base_merged and the workflow re-reviews
# and waits for CI, and otherwise the run stops).
#
# With AUTO_REREVIEW=true a head that an earlier run (or a person) already moved is
# treated the same way when every commit since the last review is a merge of the base
# branch: the stale review and still-running required checks don't refuse, and the script
# emits base_merged for the current head (#3452). A failing check still refuses, and so does a
# review that isn't All Clear when the merges are plain (their tree is git's own merge of the two
# parents), with no review: nothing of the PR's own answered its findings. That refusal says what
# helps: push the fix in a commit of its own, or accept the findings at iterate-pr's review stop.
# A merge changed by hand after a review with blocking findings (not incomplete, not accepted)
# takes the needs_rereview path below instead (#4487). recheck-pr-ready runs with
# AUTO_REREVIEW=false and refuses a stale review, so there is only one automatic round.
#
# With AUTO_REREVIEW=true any other commit after the last review (a follow-up fix) emits
# needs_rereview with rereview_since=<the last reviewed commit>, as long as that review's
# commit is still an ancestor of the head (a rebased or force-pushed head refuses). The
# workflow runs an incremental review-pr on just those commits, waits for the checks and
# rechecks with AUTO_REREVIEW=false, which needs an All Clear review on the new head: a
# blocking finding refuses, with no triage here (#3610). Since #3870 this also covers a last
# review with blocking findings (not incomplete, not accepted): the incremental review-pr loads
# them (fetch-previous-round.sh) and carries each one over as blocking unless it is fixed or
# answered (#3587), so a finding still open stops the merge even when the new commits have none.
# It also covers commits since such a review that are only merges of the base, when one of them
# was changed by hand (a conflict resolved, or something added, by hand; #4487): needs_rereview
# since the reviewed commit, with rereview_scope [review] rereview_after_conflict, so the base's
# own files aren't reviewed, and the files changed by hand in the merges count for the sign-off
# rule below, as for accepted findings (#4301). With AUTO_REREVIEW=false it refuses as before.
# A review it couldn't check refuses as before: a blocking finding with no file (a reviewer that
# failed), no blocking findings listed, or a payload that can't be read. A refusal for a review
# that isn't All Clear lists up to 3 blocking findings as `reviewer file:line`. sign_off doesn't cover new commits
# that touch review-pipeline files (lib-review-pipeline.sh): that refuses before the
# re-review, with the "a person must approve" wording, unless confirm=true or a person
# approved on GitHub. A base merge (step 7) takes priority over needs_rereview.
#
# A sign-off finding a person answered (#4141): with AUTO_REREVIEW=true, outside a dry run, a last
# review on the head itself whose blocking findings are all sign-off findings (removed or flipped
# tests, #3986), each with a file, emits needs_rereview with rereview_scope "full" when a person
# replied on the PR after that review naming each finding's file (sign_off_replied). A reply counts
# from an OWNER, MEMBER or COLLABORATOR that isn't a bot, and not when it is an agent's
# `[Pushback on`/`[Clarify on` comment or one of conductor's own (`<!-- conductor-` marker). The
# reply is never the proof: the workflow runs review-pr with that scope, which reads it and reviews
# the whole PR, so Test Coverage judges the tests again. A failure to read the replies counts as
# none, and says so on stderr. The recheck runs with AUTO_REREVIEW=false and needs an
# All Clear review, and the reply then predates the newest review, so there is one round only.
# Still-running required checks are left to the wait after the re-review. Any other blocking
# finding, or a review the head has moved past, refuses as before.
#
# Sign-off findings nobody answered (#4301): with ASK_SIGN_OFF=true, and not AFTER_GATE, a complete
# review on the head itself whose blocking findings are all sign-off findings, each with a file,
# doesn't refuse. sign_off_findings then lists them, and merge-gate.sh asks a person. That holds on
# every recheck too, whatever AUTO_REREVIEW and POST_CONFLICT are. A person's reply (above) comes
# first. Each finding has `earlier`: when a person accepted a finding about the same test at an
# earlier commit of the PR, that commit, who, when and whether the test file changed since. It is
# only shown: nothing is accepted from it, and a lookup that fails leaves it null.
#
# A conflict with the base (#3869): with AUTO_REREVIEW=true, outside a dry run and without
# DEFER_BASE, neither GitHub's report of a conflict (step 6) nor a conflict in the local merge
# (step 7) refuses. Step 6 leaves the decision to step 7's merge, which is the authority: a merge
# that turns out clean takes the base_merged path, and one where the branch already contains the
# base refuses as before. A real conflict aborts the trial merge, so nothing is committed or
# pushed, and emits base_conflicts with head_sha (the PR head) and conflict_files (the unmerged
# paths, at most 20, comma-separated), rereview_scope and rereview_since (#4211). The workflow
# then has the resolve-base-merge agent resolve it, pushes the merge and reviews it with
# review-pr's scope set to rereview_scope: "resolution" (`[review] rereview_after_conflict` in
# .conductor/pipeline.toml, the default; an unknown value fails, naming the key) reviews only
# the commits since rereview_since in the PR's files, so a PR file the base didn't touch isn't
# reopened; "full" reviews the whole PR, and so does a sign-off reply's re-review (#4141), which
# needs Test Coverage to judge the whole PR. rereview_since is the latest conductor review's
# commit when it is an ancestor of the PR head, else the PR head. That is the latest review, not
# only the last approved one: after a review with blocking findings and the PR's own fix
# commits, diffing from it covers those fixes too and fetch-previous-round carries its
# findings over, where the PR head would leave the fixes unreviewed. A blocking finding of that
# review gets one iterate-pr round. Then the workflow waits for the checks and rechecks with
# AUTO_REREVIEW=false, SIGNED_OFF=false, DEFER_BASE=true, POST_CONFLICT=true and no WORKFLOW_RUN_ID:
# the review on the new head must be All Clear, a sign_off or accepted findings don't cover the
# agent's resolution, and a base that moves again is left to sync-base, so there is only one
# automatic round. A review there that isn't All Clear refuses with that rule and points to iterate-pr, not
# at a missing run ID (#4210). POST_CONFLICT (true or false, default false) is that mode named
# outright; any other call that leaves the run ID out still gets the missing-run-ID reason.
# base_conflicts takes priority over a stale review, needs_rereview and checks_pending (the
# review since rereview_since and the wait after the push cover them); every earlier refusal still comes first. Accepted findings
# refuse a conflict and point to iterate-pr: the re-review would raise them again. With
# ASK_SIGN_OFF=true they don't when all of them are sign-off findings: the recheck then asks (#4301).
#
# A withheld review in a queued merge (#3846): with ASK_SIGN_OFF=true it doesn't refuse, and
# neither do new commits that touch review-pipeline files, because merge-gate.sh asks a person
# about all of them before the merge. Without a GitHub approval or a sign_off, this script's own
# diff decides that too: a PR that changes review-pipeline files is review_withheld even when its
# review has no notice, since the changed pipeline wrote that review. A sign_off from
# `queue approve` given before such commits still refuses; the next run asks at the gate. After the gate (AFTER_GATE=true) the answer
# covers SIGNED_OFF_SHA and merges of the base on top of it, unless a review-pipeline file was
# changed by hand in one of them. These refusals must not contain "a person must approve": the
# queue reads that as a request for `queue approve`.
# A sign-off from an earlier prepare-merge run (#4649): with ASK_SIGN_OFF=true, not AFTER_GATE and
# outside a dry run, a withheld review looks for the newest answer about it at the human_review gate
# of an earlier prepare-merge run of the PR (lib-sign-off.sh's earlier_sign_off, through
# `conductor pipeline review-acceptance --withheld-review`; the gate's row, never a comment). When it
# was an approval and it covers the head by the rule above (the same head, or only merges of the
# base with no review-pipeline file changed by hand), earlier_signed_off_sha and
# earlier_signed_off_run name it, and merge-gate.sh doesn't ask about the withheld review again.
# In every other case, including an answer that can't be read and a conductor without the option,
# they are empty and the gate asks, with a note on stderr saying why.
# ASK_SIGN_OFF and AFTER_GATE count as false when unset: a base merge can bring in this script
# while the run still has an older workflow definition. Set to anything but true or false, they
# fail the run.
#
# Accepted findings (#3853): a review that isn't All Clear passes when a person approved
# iterate-pr's review stop for that review's commit; here and in the messages that includes its
# pushback gate (#3865). The proof is the gate's row in conductor's
# database, read by `conductor pipeline review-acceptance`; text in a review, a comment or an
# agent's output is never read as one. Every blocking finding of the review must be one the gate
# showed, and the acceptance must be posted on the PR (record-review-acceptance.sh). It takes
# the place of the All Clear only: an incomplete review, the pipeline sign-off, checks and
# conflicts refuse as usual. It also covers a head that differs from the reviewed commit only by
# merges of the base whose tree is what git makes of the two parents, so a conflict resolved by
# hand is not covered. A re-review would raise the accepted findings again, so a base merge,
# made here or earlier, gets none: the new head only waits for its checks (checks_pending). Any
# other change since then isn't covered (#4301): with AUTO_REREVIEW=true it emits needs_rereview
# since the accepted commit, as after any review with blocking findings, and otherwise it refuses
# and points to iterate-pr. When the commits are only merges of the base changed by hand,
# rereview_scope is [review] rereview_after_conflict, so the base's own files aren't reviewed. The
# acceptance can also come from the human_review gate of an earlier prepare-merge (#4301). A
# review that then runs doesn't ask again about a removed or flipped test accepted at a gate
# (#4312): that decision holds for the rest of the PR, but only a new review applies it. A
# conductor that can't answer counts as no acceptance.
#
# With WAIT_FOR_CHECKS=true an approved head whose only blocker is still-running required
# checks emits checks_pending: the workflow waits with wait-for-pr-checks.sh and runs this
# script again with WAIT_FOR_CHECKS=false (and AUTO_REREVIEW=false), so a check that is still
# pending then refuses. A base merge takes priority over checks_pending: it replaces the head.
#
# A failing required check whose failed jobs all hit an infrastructure error (a download, DNS,
# connection, TLS, HTTP 429 or 5xx error, or a lost runner) is rerun once instead of refused (#4304,
# lib-ci-rerun.sh), never in a dry run. It then counts as still running, so checks_pending or a
# later step's wait covers it; a run that hasn't finished yet is rerun by that wait. With
# WAIT_FOR_CHECKS=false and no later wait, this script runs wait-for-pr-checks itself, last, and
# goes on when the checks pass; a check that is only pending still refuses there. The context names
# the job, the matched line and the rerun. When the rerun fails too, the refusal adds "(rerun once
# after an infrastructure error)".
#
# On success emits pr_ready (or base_merged, base_conflicts, needs_rereview or checks_pending) plus pr_number,
# pr_title, pr_url, base_branch, head_sha, base_deferred ("true" or "false"), review_withheld
# ("true" when neither GitHub nor sign_off approves a review that is withheld or, with
# ask_sign_off, a PR that changes review-pipeline files), withheld_files
# (the PR's review-pipeline files then, as a JSON array in a string; [] when the review couldn't
# check for them), earlier_signed_off_sha and earlier_signed_off_run (an earlier run's sign-off of
# the withheld review that covers the head, #4649 above; always present, empty without one, so a
# recheck replaces an earlier step's values), rereview_since (empty unless needs_rereview or base_conflicts, and empty for a
# sign-off finding a person answered), rereview_scope (review-pr's scope input: "full" for a
# sign-off finding a person answered, with base_conflicts or base merges changed by hand after an
# acceptance or a review with blocking findings "resolution" or "full" as above, otherwise "incremental"), sign_off_findings (the
# findings the gate must ask about, as a JSON array in a string of {reviewer, file, line, severity,
# message, earlier}, earlier being null or {commit, accepted_by, accepted_at, file_changed} with
# file_changed "true", "false" or "unknown"; "[]" unless pr_ready or checks_pending),
# sign_off_review_id (the ID of their review, else empty), linked_issues (space-separated same-repo issue numbers from
# Closes/Fixes/Resolves), required_checks (comma-separated names seen before a merge) and
# conflict_files (empty unless base_conflicts).
# merged_from (#3980): the head before the branch's first merge of the base, read from its
# history, so a later run still has it after a suite failed or a run stopped on the merged head.
# With base_conflicts and no earlier merge it is the PR head (resolve-base-conflict makes the
# merge). Left out when the branch has no base merge. merged-suites.sh runs the [[test_when]]
# suites that the PR or the changes since it touch, before verify-acceptance.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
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
# shellcheck source=lib-findings.sh
source "$(lib_path lib-findings.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-sign-off.sh
source "$(lib_path lib-sign-off.sh)"

# A deliberate refusal: the PR is left as it is. The `FLOW_STOP:` marker (as the last stderr
# line, with a non-zero exit) makes the engine end the run `stopped`, with this reason, instead
# of failed (#3747; older conductors read the `conductor-stop:` form). Both helpers
# flatten their message to one line, so embedded command output can neither push the marker off
# the last line nor put a line of its own that starts with it.
refuse() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
# An error (a failed gh/git call, a bad input): no marker, so the run still shows as failed.
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

is_true() { [ "${1:-}" = "true" ]; }

# base_merge_only REVIEW_COMMIT HEAD BASE: true when REVIEW_COMMIT is an ancestor of HEAD
# and every first-parent commit after it is a merge whose other parents are all on
# origin/BASE, i.e. the head differs from the review only by merges of the base
# (lib-base-merge.sh). Refuses when that can't be told.
base_merge_only() {
  local r="$1" head="$2" base="$3" rc=0
  [ -n "${r}" ] || refuse "the last conductor review has no commit id, so the head ${head:0:7} can't be checked against it"
  git cat-file -e "${r}^{commit}" 2>/dev/null \
    || refuse "the last conductor review's commit ${r:0:7} is not in this checkout, so the head ${head:0:7} can't be checked against it"
  base_merges_since "${r}" "${head}" "${base}" || rc=$?
  case "${rc}" in
    0 | 1) return "${rc}" ;;
    2) refuse "last conductor review (${r:0:7}) predates head ${head:0:7} and is not an ancestor of it (branch rebased or force-pushed?)" ;;
    *) fail "could not list commits ${r:0:7}..${head:0:7}: ${BASE_MERGE_ERROR}" ;;
  esac
}

# plain_merges REVIEW_COMMIT HEAD: true when every first-parent commit after REVIEW_COMMIT is a
# two-parent merge whose tree is git's own merge of the parents: no conflict, nothing resolved or
# added by hand. A git command that fails is an error, not a "no": merge-tree exits 1 for a
# conflict and higher when it can't merge at all, as before git 2.38 (no --write-tree).
plain_merges() {
  local line out tree merged rc err_file err
  out=$(git rev-list --first-parent --parents "$1..$2" 2>&1) \
    || fail "could not list commits ${1:0:7}..${2:0:7}: ${out}"
  [ -n "${out}" ] || return 1
  while read -r -a line; do
    [ "${#line[@]}" -eq 3 ] || return 1
    tree=$(git rev-parse "${line[0]}^{tree}" 2>&1) \
      || fail "could not read the tree of ${line[0]:0:7}: ${tree}"
    err_file=$(mktemp) || fail "could not create a temporary file"
    rc=0
    merged=$(git merge-tree --write-tree "${line[1]}" "${line[2]}" 2>"${err_file}") || rc=$?
    err=$(head -c 300 "${err_file}")
    rm -f "${err_file}"
    [ "${rc}" -le 1 ] \
      || fail "could not redo the merge ${line[0]:0:7} to check it (this needs git 2.38 or later): git merge-tree exited ${rc}: ${err}"
    [ "${rc}" -eq 0 ] && [ "${merged}" = "${tree}" ] || return 1
  done <<<"${out}"
}

# post_conflict_recheck: true for recheck-after-start-conflicts, the recheck after an agent
# resolved a conflict with the base (see the header). It is set by POST_CONFLICT=true, which that
# call passes while leaving the run ID out on purpose, because no earlier acceptance covers the
# agent's resolution.
post_conflict_recheck() {
  is_true "${POST_CONFLICT}"
}

# find_acceptance REVIEW: true when a person accepted this review's blocking findings at its
# commit (see the header); sets ACCEPTED_BY. Otherwise sets NOT_ACCEPTED to the reason.
ACCEPTED=""
ACCEPTED_BY=""
NOT_ACCEPTED=""
find_acceptance() {
  local commit answer
  commit=$(printf '%s' "$1" | jq -r '.commit_id // ""')
  if post_conflict_recheck; then
    NOT_ACCEPTED="after a conflict an agent resolved, the review on the resolved head must be All Clear; earlier acceptances don't count. Run iterate-pr to fix or answer the findings"
    return 1
  fi
  NOT_ACCEPTED="no acceptance can be looked up without a workflow run ID and the reviewed commit"
  [[ "${WORKFLOW_RUN_ID:-}" =~ ^[0-9A-Za-z_-]+$ ]] && [[ "${commit}" =~ ^[0-9a-f]{40}$ ]] || return 1
  if ! pipeline_conductor pipeline review-acceptance --for-run "${WORKFLOW_RUN_ID}" --pr "${PR_NUMBER}" --head "${commit}"; then
    if pipeline_conductor_unavailable; then
      NOT_ACCEPTED="this conductor can't look up an acceptance (it needs 0.31.0 or later)"
    else
      NOT_ACCEPTED="looking up an acceptance failed: $(printf '%s\n' "${PC_ERR}" | tail -n 1 | cut -c1-300)"
    fi
    return 1
  fi
  answer="${PC_OUT}"
  NOT_ACCEPTED="the answer about an acceptance is unreadable"
  jq -e 'type == "object" and (.accepted | type) == "boolean"' >/dev/null 2>&1 <<<"${answer}" || return 1
  if [ "$(jq -r '.accepted' <<<"${answer}")" != "true" ]; then
    NOT_ACCEPTED=$(jq -r '.reason // "not accepted"' <<<"${answer}")
    return 1
  fi
  NOT_ACCEPTED="the acceptance at the review stop is not posted on the PR; resume its iterate-pr run"
  [ "$(jq -r '.recorded' <<<"${answer}")" = "true" ] || return 1
  # What the review says now against what the gate showed. Without a payload (a body too long
  # for it) the findings can't be compared, so it must be the very review the gate was about.
  local verdict err_file err rc=0
  err_file=$(mktemp) || fail "could not create a temporary file"
  verdict=$(printf '%s' "$1" | jq -r --argjson a "${answer}" "${FINDINGS_JQ_DEFS}$(review_data_jq)"'
    ([ try review_data catch empty ] | .[0]) as $payload
    | if ($payload | type) == "object" and ($payload.blocking_findings | type) == "array" then
        [ $a.findings[] | finding_key ] as $shown
        | if ($payload.blocking_findings | length) > 0
             and all($payload.blocking_findings[]; finding_key as $f | any($shown[]; . == $f))
          then "covered" else "unshown" end
      elif ((.body // "") | contains("<!-- conductor-review-data:v1 ") | not)
           and (.id | tostring) == $a.review_id
           and ((.body // "") | split("\n") | (.[0] // "") | rtrimstr("\r")) == "## Conductor Review Swarm — Changes Requested"
      then "covered"
      else "no_data" end' 2>"${err_file}") || rc=$?
  err=$(head -c 300 "${err_file}")
  rm -f "${err_file}"
  [ "${rc}" -eq 0 ] || fail "could not compare the review with what the review stop showed: jq exited ${rc}: ${err}"
  case "${verdict}" in
    covered) ;;
    unshown) NOT_ACCEPTED="it has a blocking finding that the approved review stop didn't show"; return 1 ;;
    *) NOT_ACCEPTED="the review has no readable data and is not the one the gate showed"; return 1 ;;
  esac
  ACCEPTED_BY=$(jq -r '.accepted_by' <<<"${answer}")
  NOT_ACCEPTED=""
}

# blocking_state REVIEW: whether a re-review can check this review's blocking findings (#3870).
# Prints "carryable" when its payload is readable as fetch-previous-round.sh reads it and every
# blocking finding has a file, "fileless" when one has none (a synthetic finding such as a
# reviewer that returned nothing, which the carry-over skips), "none" when it lists none, and
# "unreadable" otherwise.
blocking_state() {
  printf '%s' "$1" | jq -r "$(review_data_jq)"'
    ([ try review_data catch empty ] | .[0]) as $p
    | if ($p | type) != "object" or ($p.blocking_findings | type) != "array"
         or (($p.answered_findings // []) | type) != "array" then "unreadable"
      elif ($p.blocking_findings | length) == 0 then "none"
      elif all($p.blocking_findings[];
               type == "object" and (((.file // "") | tostring | gsub("^\\s+|\\s+$"; "")) != ""))
      then "carryable"
      else "fileless" end' 2>/dev/null || echo unreadable
}

# sign_off_only REVIEW: prints REVIEW's blocking findings as a JSON array when there is at least one
# and every one is a sign-off finding with a file (a removed or flipped test, #3986). Otherwise
# prints nothing and returns 1.
sign_off_only() {
  local out
  out=$(printf '%s' "$1" | jq -c "${FINDINGS_JQ_DEFS}$(review_data_jq)"'
    ([ try review_data catch empty ] | .[0]) as $p
    | if ($p | type) == "object" and ($p.blocking_findings | type) == "array"
         and ($p.blocking_findings | length) > 0
         and all($p.blocking_findings[];
                 type == "object" and .sign_off == true and ((.file // "") | trim) != "")
      then $p.blocking_findings else empty end' 2>/dev/null) || return 1
  [ -n "${out}" ] || return 1
  printf '%s\n' "${out}"
}

# sign_off_replied REVIEW: true when every blocking finding of REVIEW is a sign-off finding with a
# file (a removed or flipped test, #3986) and a person replied on the PR after REVIEW naming each
# file (#4141, header); sets SIGN_OFF_REPLY_BY to the logins whose replies named them. The replies
# are fetch-pr-replies.sh's, the ones the next review reads. A file is named by an inline comment
# on it, by its full path or by its basename as a whole token: the review aggregator's rule
# (names_file in conductor-core's pipeline/review_state.rs). A failure to read them counts as no
# reply and is noted on stderr.
SIGN_OFF_REPLY_BY=""
replies_unread() {
  echo "Note: could not read the replies on PR #${PR_NUMBER} ($(printf '%s' "$*" | tr '\r\n' '  ' | cut -c1-300)); treating the sign-off findings as unanswered." >&2
}
sign_off_replied() {
  local files since out replies who err_file err context rc=0
  SIGN_OFF_REPLY_BY=""
  files=$(sign_off_only "$1") || return 1
  files=$(jq -c "${FINDINGS_JQ_DEFS}"'[ .[] | .file | trim ] | unique' <<<"${files}" 2>/dev/null) || return 1
  [ -n "${files}" ] || return 1
  since=$(printf '%s' "$1" | jq -r '.submitted_at // ""' 2>/dev/null) || return 1
  [ -n "${since}" ] || return 1
  err_file=$(mktemp) || { replies_unread "could not create a temporary file"; return 1; }
  out=$(PR_NUMBER="${PR_NUMBER}" TRUSTED_REVIEW_BOTS="${TRUSTED_REVIEW_BOTS:-}" \
    bash "$(lib_path fetch-pr-replies.sh)" 2>"${err_file}") || rc=$?
  err=$(tail -c 300 "${err_file}")
  # Its warnings (a comment list it couldn't read) are shown even when it succeeds.
  cat "${err_file}" >&2
  rm -f "${err_file}"
  [ "${rc}" -eq 0 ] || { replies_unread "fetch-pr-replies.sh exited ${rc}: ${err}"; return 1; }
  out=$(printf '%s\n' "${out}" | sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' | sed '1d;$d')
  replies=$(printf '%s' "${out}" | jq -ce '.replies | arrays' 2>/dev/null) \
    || { replies_unread "fetch-pr-replies.sh returned no reply list"; return 1; }
  # An empty list with a context that says why (no repository, reviews not fetched).
  context=$(printf '%s' "${out}" | jq -r '.context // ""' 2>/dev/null) || context=""
  case "${context}" in *"no replies fetched"*) replies_unread "${context}"; return 1 ;; esac
  # Not a reply that counts: a bot's or an agent's ([Pushback on / [Clarify on, posted under the
  # developer's login, as fetch-change-requests.sh drops them), conductor's own posts (marked
  # `<!-- conductor-…`), an untrusted author's, or one from before the review (fetch-pr-replies
  # dates its window from its own pick of the last review, which may be a dismissed one).
  who=$(jq -rn --argjson files "${files}" --argjson replies "${replies}" --arg since "${since}" "$(trusted_author_jq)"'
    def esc: gsub("(?<c>[.^$*+?()\\[\\]{}|\\\\])"; "\\\(.c)");
    def names($f):
      ($f | split("/") | last) as $base
      | (.path // "") == $f
        or ((.body // "") | contains($f))
        or ((.body // "") | test("(^|[^A-Za-z0-9_./-])" + ($base | esc) + "($|[^A-Za-z0-9_])"));
    [ $replies[] | objects
      | select(trusted_author(""))
      | select((.author_type // "") != "Bot" and ((.author // "") | endswith("[bot]") | not))
      | select((.body // "") | contains("<!-- conductor-") | not)
      | select((.body // "") | (startswith("[Pushback on") or startswith("[Clarify on")) | not)
      | select((.at // "") > $since) ] as $ok
    | if all($files[]; . as $f | any($ok[]; names($f))) then
        [ $ok[] | . as $r | select(any($files[]; . as $f | $r | names($f))) | .author ] | unique | join(", ")
      else empty end' 2>&1) || { replies_unread "jq could not match them: ${who}"; return 1; }
  [ -n "${who}" ] || return 1
  SIGN_OFF_REPLY_BY="${who}"
}

# blocking_list REVIEW: up to 3 of the review's blocking findings as `reviewer file:line`, comma
# separated, plus "+N more"; empty when its payload can't be read.
blocking_list() {
  printf '%s' "$1" | jq -r "$(review_data_jq)"'
    def part: tostring | gsub("\\s+"; " ") | gsub("^ | $"; "") | .[0:100];
    ([ try review_data catch empty ] | .[0]) as $p
    | if ($p | type) == "object" and ($p.blocking_findings | type) == "array" then
        [ $p.blocking_findings[] | objects ] as $b
        | [ $b[:3][]
            | ((.reviewer // "reviewer") | part) + " "
              + (if ((.file // "") | part) == "" then "(no file)"
                 else ((.file | part) + (((.line // 0) | tonumber? // 0 | floor) as $l
                                        | if $l > 0 then ":\($l)" else "" end)) end) ]
        | join(", ") + (if ($b | length) > 3 then ", +\(($b | length) - 3) more" else "" end)
      else "" end' 2>/dev/null || true
}

# find_earlier: adds `earlier` to each of SIGN_OFF_FINDINGS (header): null, or the newest acceptance
# of a finding about the same test at an earlier commit of the PR. It is only shown at the gate and
# accepts nothing, so whatever fails here is a note on stderr and leaves `earlier` null.
earlier_note() {
  echo "Note: could not look up earlier acceptances of the sign-off findings ($(printf '%s' "$*" | tr '\r\n' '  ' | cut -c1-300)); the gate won't name one." >&2
}
find_earlier() {
  local run commits c names='[]' acceptances='[]' matched out i n commit file rc changed
  SIGN_OFF_FINDINGS=$(jq -c 'map(. + {earlier: null})' <<<"${SIGN_OFF_FINDINGS}") \
    || fail "could not read the sign-off findings"
  run="${SHOWN_RUN_ID:-}"
  [[ "${run}" =~ ^[0-9A-Za-z_-]+$ ]] || run="${WORKFLOW_RUN_ID:-}"
  [[ "${run}" =~ ^[0-9A-Za-z_-]+$ ]] || { earlier_note "no workflow run ID"; return 0; }
  # The commits that conductor reviewed before the head, newest review first.
  commits=$(printf '%s' "${REVIEWS}" | jq -r --arg bots "${TRUSTED_REVIEW_BOTS:-}" --arg head "${PR_HEAD}" "$(trusted_author_jq)"'
    [ .[] | select((.body // "") | contains("<!-- conductor-review -->")) | select(trusted_author($bots)) ]
    | sort_by(.submitted_at // "") | reverse
    | reduce (.[] | .commit_id // "" | select(test("^[0-9a-f]{40}$") and . != $head)) as $c
        ([]; if index($c) then . else . + [$c] end)
    | .[:10][]' 2>/dev/null) || { earlier_note "the PR's reviews can't be read"; return 0; }
  [ -n "${commits}" ] || return 0
  for c in ${commits}; do
    if ! pipeline_conductor pipeline review-acceptance --for-run "${run}" --pr "${PR_NUMBER}" --head "${c}"; then
      earlier_note "$(printf '%s\n' "${PC_ERR}" | tail -n 1)"
      return 0
    fi
    out=$(jq -c --argjson all "${acceptances}" --arg c "${c}" '
      if .accepted == true and .recorded == true and (.findings | type) == "array"
      then $all + [{commit: $c, accepted_by, accepted_at, findings}] else $all end' <<<"${PC_OUT}" 2>/dev/null) \
      || { earlier_note "the answer for ${c:0:7} is unreadable"; continue; }
    acceptances="${out}"
  done
  [ "${acceptances}" != "[]" ] || return 0
  # The removed and flipped tests' names tell two tests in one file apart.
  if git fetch --quiet origin "${BASE_BRANCH}" 2>/dev/null \
    && pipeline_conductor pipeline removed-tests --base "origin/${BASE_BRANCH}" --patterns-from "origin/${BASE_BRANCH}" --format json \
    && out=$(jq -ce '[ (.removed[] | {file, name}), (.flipped[] | {file, name: .old_name}) ]' <<<"${PC_OUT}" 2>/dev/null); then
    names="${out}"
  else
    echo "Note: could not list the PR's removed tests; an earlier acceptance is named only for an identical finding." >&2
  fi
  matched=$(jq -c --argjson names "${names}" --argjson all "${acceptances}" "${FINDINGS_JQ_DEFS}"'
    def esc: gsub("(?<c>[.^$*+?()\\[\\]{}|\\\\])"; "\\\(.c)");
    def says($n): test("(^|[^A-Za-z0-9_])" + ($n | esc) + "($|[^A-Za-z0-9_])");
    map(. as $f
      | ([ $names[] | select(.file == $f.file) | .name | select(. != "") | . as $n
           | select($f.message | says($n)) ] | unique) as $tests
      | .earlier = ([ $all[] | select(any(.findings[] | finding_key;
            .reviewer == $f.reviewer and .file == $f.file
            and (.message == $f.message
                 or (.message as $m | ($tests | length) > 0 and all($tests[]; . as $n | $m | says($n))))))
          | {commit, accepted_by, accepted_at, file_changed: "unknown"} ] | first // null))' \
    <<<"${SIGN_OFF_FINDINGS}" 2>/dev/null) || { earlier_note "the findings can't be compared"; return 0; }
  n=$(jq 'length' <<<"${matched}")
  for ((i = 0; i < n; i++)); do
    commit=$(jq -r --argjson i "${i}" '.[$i].earlier.commit // ""' <<<"${matched}")
    [ -n "${commit}" ] || continue
    file=$(jq -r --argjson i "${i}" '.[$i].file' <<<"${matched}")
    rc=0
    git diff --quiet "${commit}" HEAD -- ":(top,literal)${file}" 2>/dev/null || rc=$?
    case "${rc}" in 0) changed=false ;; 1) changed=true ;; *) changed=unknown ;; esac
    matched=$(jq -c --argjson i "${i}" --arg v "${changed}" '.[$i].earlier.file_changed = $v' <<<"${matched}")
  done
  SIGN_OFF_FINDINGS="${matched}"
}

# find_merged_from: sets MERGED_FROM to the first parent of the oldest merge of the base on the
# branch's own line (see the header), and leaves it as it is when there is none.
MERGED_FROM=""
find_merged_from() {
  local out line p rc from_base
  out=$(git rev-list --topo-order --first-parent --merges --parents "origin/${BASE_BRANCH}..HEAD" 2>&1) \
    || fail "could not list the merges of ${BASE_BRANCH} into the branch: ${out}"
  while read -r -a line; do
    [ "${#line[@]}" -ge 3 ] || continue
    from_base=1
    for p in "${line[@]:2}"; do
      rc=0
      is_ancestor "${p}" "origin/${BASE_BRANCH}" || rc=$?
      case "${rc}" in
        0) ;;
        1) from_base="" ;;
        *) fail "could not tell whether ${p:0:7} is on ${BASE_BRANCH}: ${BASE_MERGE_ERROR}" ;;
      esac
    done
    [ -z "${from_base}" ] || MERGED_FROM="${line[1]}"
  done <<<"${out}"
}

# sign_off_out MARKER, sign_off_id_out MARKER: sign_off_findings and sign_off_review_id for a result
# with MARKER. Only pr_ready and checks_pending are about the head the review is on.
sign_off_out() {
  case "$1" in pr_ready | checks_pending) printf '%s' "${SIGN_OFF_FINDINGS}" ;; *) printf '[]' ;; esac
}
sign_off_id_out() {
  case "$1" in pr_ready | checks_pending) printf '%s' "${SIGN_OFF_REVIEW_ID}" ;; esac
}

# emit MARKER SHA CONTEXT [REREVIEW_SINCE] [CONFLICT_FILES] [REREVIEW_SCOPE]: the base_merged / base_conflicts /
# needs_rereview / checks_pending result (see the header).
emit() {
  find_merged_from
  jq -n --arg n "${PR_NUMBER}" --arg title "${PR_TITLE}" --arg base "${BASE_BRANCH}" \
    --arg marker "$1" --arg sha "$2" --arg ctx "$3${CI_RERUN_CONTEXT:+; ${CI_RERUN_CONTEXT}}" --arg since "${4:-}" --arg conflicts "${5:-}" --arg issues "${LINKED}" --arg req "${REQUIRED_NAMES}" \
    --arg url "${PR_URL}" --arg withheld "${REVIEW_WITHHELD}" --arg files "${WITHHELD_FILES}" --arg from "${MERGED_FROM}" \
    --arg scope "${6:-incremental}" --arg so "$(sign_off_out "$1")" --arg so_id "$(sign_off_id_out "$1")" --arg esha "${EARLIER_SIGNED_OFF_SHA}" --arg erun "${EARLIER_SIGNED_OFF_RUN}" '
    {markers: [$marker], context: $ctx, pr_url: $url, review_withheld: $withheld, withheld_files: $files,
     earlier_signed_off_sha: $esha, earlier_signed_off_run: $erun,
     pr_number: $n, pr_title: $title, base_branch: $base, head_sha: $sha, base_deferred: "false", rereview_since: $since, rereview_scope: $scope, linked_issues: $issues, required_checks: $req,
     conflict_files: $conflicts, sign_off_findings: $so, sign_off_review_id: $so_id}
    + (if $from != "" then {merged_from: $from} else {} end)' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# sign_off_covers_head: after the gate, does the answer given for SIGNED_OFF_SHA cover PR_HEAD
# (lib-sign-off.sh's sign_off_gap)? Returns only when it does.
sign_off_covers_head() {
  local rc=0 again="run verify-and-merge again to be asked"
  [ -n "${SIGNED_OFF_SHA}" ] \
    || refuse "head ${PR_HEAD:0:7} needs a sign-off for the review pipeline, and nobody was asked to sign that off before the merge; ${again}"
  sign_off_gap "${SIGNED_OFF_SHA}" "${PR_HEAD}" "${BASE_BRANCH}" || rc=$?
  case "${rc}" in
    0) ;;
    2) fail "${SIGN_OFF_GAP}" ;;
    *) refuse "${SIGN_OFF_GAP}; ${again}" ;;
  esac
}
PR_URL=""
SIGN_OFF_FINDINGS="[]"
SIGN_OFF_REVIEW_ID=""
REVIEW_WITHHELD=false
WITHHELD_FILES="[]"
PIPELINE_UNCHECKED=""
BASE_DEFERRED=false
STALE_BASE_MERGE=""
STALE_REREVIEW=""
REREVIEW_SCOPE=incremental
HAND_MERGES=""
CHECKS_PENDING=""
WAIT_FOR_RERUN=""
PENDING=""
# CONFIRM (a boolean input) and AUTO_REREVIEW (an input with a default) always have a
# value when the workflow's inputs resolve. The engine turns an unresolved placeholder
# into an empty string, so an empty value means the input wasn't passed: refuse rather
# than read it as "off" (#3449, #3454).
CONFIRM="${CONFIRM:-}"
AUTO_REREVIEW="${AUTO_REREVIEW:-}"
WAIT_FOR_CHECKS="${WAIT_FOR_CHECKS:-}"
SIGNED_OFF="${SIGNED_OFF:-}"
case "${CONFIRM}" in true | false) ;; *) fail "CONFIRM must be true or false, got '${CONFIRM}' (the workflow's confirm input has no value)" ;; esac
case "${AUTO_REREVIEW}" in true | false) ;; *) fail "AUTO_REREVIEW must be true or false, got '${AUTO_REREVIEW}' (the workflow's auto_rereview input has no value)" ;; esac
case "${WAIT_FOR_CHECKS}" in true | false) ;; *) fail "WAIT_FOR_CHECKS must be true or false, got '${WAIT_FOR_CHECKS}' (the workflow's wait_for_checks input has no value)" ;; esac
case "${SIGNED_OFF}" in true | false) ;; *) fail "SIGNED_OFF must be true or false, got '${SIGNED_OFF}' (the workflow's sign_off input has no value)" ;; esac
# Only unset counts as false, for a run whose workflow definition is older than these (header).
ASK_SIGN_OFF="${ASK_SIGN_OFF-false}"
AFTER_GATE="${AFTER_GATE-false}"
case "${ASK_SIGN_OFF}" in true | false) ;; *) fail "ASK_SIGN_OFF must be true or false, got '${ASK_SIGN_OFF}' (the workflow's ask_sign_off input has no value)" ;; esac
case "${AFTER_GATE}" in true | false) ;; *) fail "AFTER_GATE must be true or false, got '${AFTER_GATE}'" ;; esac
# Empty or an unresolved placeholder when no gate ran.
SIGNED_OFF_SHA="${SIGNED_OFF_SHA:-}"
[[ "${SIGNED_OFF_SHA}" == *"{{"* ]] && SIGNED_OFF_SHA=""
[[ "${SIGNED_OFF_SHA}" =~ ^([0-9a-f]{40})?$ ]] || fail "SIGNED_OFF_SHA is not a commit: '${SIGNED_OFF_SHA}'"
DEFER_BASE="${DEFER_BASE:-false}"
case "${DEFER_BASE}" in true | false) ;; *) fail "DEFER_BASE must be true or false, got '${DEFER_BASE}'" ;; esac
POST_CONFLICT="${POST_CONFLICT:-false}"
case "${POST_CONFLICT}" in true | false) ;; *) fail "POST_CONFLICT must be true or false, got '${POST_CONFLICT}'" ;; esac
# dry_run is an engine built-in, always set when run by the workflow engine.
DRY_RUN="${DRY_RUN:-}"
# number_or_default NAME DEFAULT: unset, empty or an unresolved {{…}} takes the default;
# anything else must be a whole number.
number_or_default() {
  local v="${!1:-}"
  [[ "${v}" == *"{{"* ]] && v=""
  [ -n "${v}" ] || v="$2"
  [[ "${v}" =~ ^[0-9]+$ ]] || fail "$1 must be a whole number, got '${v}'"
  printf -v "$1" '%s' "${v}"
}
number_or_default EMPTY_CHECKS_POLLS 8
number_or_default EMPTY_CHECKS_INTERVAL 15
# ticket_source_id is injected only when the run has a ticket; it isn't a declared input.
[[ "${TICKET_SOURCE_ID:-}" == *"{{"* ]] && TICKET_SOURCE_ID=""

# 1. The PR for this branch.
BRANCH=$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo "")
{ [ -n "${BRANCH}" ] && [ "${BRANCH}" != "HEAD" ]; } || fail "not on a named branch"
LIST=$(gh_retry gh pr list --head "${BRANCH}" --state open --json number -q '.[0].number // empty') \
  || fail "could not list PRs for ${BRANCH}"
[[ "${LIST}" =~ ^[0-9]+$ ]] || refuse "no open PR for branch ${BRANCH}"
PR_NUMBER="${LIST}"

PR=$(gh_retry gh pr view "${PR_NUMBER}" \
  --json number,title,body,isDraft,state,baseRefName,headRefName,headRefOid,mergeable,reviewDecision,url) \
  || fail "could not read PR #${PR_NUMBER}"
pr() { printf '%s' "${PR}" | jq -r "$1"; }

[ "$(pr '.state')" = "OPEN" ] || refuse "PR #${PR_NUMBER} is not open"
[ "$(pr '.isDraft')" = "false" ] || refuse "PR #${PR_NUMBER} is a draft"
BASE_BRANCH=$(pr '.baseRefName')
HEAD_BRANCH=$(pr '.headRefName')
PR_HEAD=$(pr '.headRefOid')
PR_TITLE=$(pr '.title')
PR_URL=$(pr '.url // ""')

# 2. release/* -> default branch is a manual rebase-merge.
DEFAULT_BRANCH=$(gh_retry gh repo view --json defaultBranchRef -q .defaultBranchRef.name) \
  || fail "could not resolve the default branch"
case "${HEAD_BRANCH}" in
  release/*)
    if [ "${BASE_BRANCH}" = "${DEFAULT_BRANCH}" ]; then
      refuse "${HEAD_BRANCH} -> ${DEFAULT_BRANCH} PRs are rebase-merged by hand, then finish.sh"
    fi ;;
esac

# 3. The repo's recipe.
RECIPE_PATH="${RECIPE_PATH:-.conductor/verify-recipe.md}"
has_recipe() { git cat-file -e "$1:${RECIPE_PATH}" 2>/dev/null; } # has_recipe COMMIT
# base_adds_recipe: true when origin/BASE gained the recipe after the branch forked, so the
# base merge in step 7 brings it in. When the merge base already has it, the branch deleted
# it and a merge would keep the deletion.
base_adds_recipe() {
  local fork
  has_recipe "origin/${BASE_BRANCH}" || return 1
  ! has_recipe HEAD || return 1
  fork=$(git merge-base HEAD "origin/${BASE_BRANCH}" 2>/dev/null) || return 1
  [ -n "${fork}" ] || return 1
  ! has_recipe "${fork}"
}
if [ ! -f "${RECIPE_PATH}" ]; then
  # A PR older than the recipe gets it from its base (#3780).
  FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
    || fail "could not fetch origin/${BASE_BRANCH} to look for ${RECIPE_PATH}: ${FETCH_ERR}"
  base_adds_recipe || fail "no ${RECIPE_PATH}; add one (see docs/workflow/verify-and-merge.md)"
  if is_true "${DRY_RUN}"; then
    refuse "origin/${BASE_BRANCH} has ${RECIPE_PATH} but the branch doesn't; update the branch first (dry run: not merging it in)"
  fi
  echo "Note: no ${RECIPE_PATH} on the branch; merging origin/${BASE_BRANCH} brings it in." >&2
fi

# 4. The conductor review on the head.
LOCAL_HEAD=$(git rev-parse HEAD)
[ "${LOCAL_HEAD}" = "${PR_HEAD}" ] || refuse "local branch (${LOCAL_HEAD:0:7}) is not the PR head (${PR_HEAD:0:7}); pull or push first"

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || fail "could not resolve the repository"
# Formal reviews or review comments, whichever the repo's review delivery uses (#3626).
REVIEWS=$(conductor_reviews "${OWNER_REPO}" "${PR_NUMBER}") \
  || fail "could not list the reviews of PR #${PR_NUMBER}"
# Trusted: an OWNER/MEMBER/COLLABORATOR author, or a Bot listed in TRUSTED_REVIEW_BOTS
# (the rule lives in lib-trusted-review.sh).
REVIEW=$(printf '%s' "${REVIEWS}" | jq -c --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
  [ .[] | select((.body // "") | contains("<!-- conductor-review -->"))
        | select(.state != "DISMISSED")
        | select(trusted_author($bots)) ]
  | sort_by(.submitted_at // "") | last // empty')
[ -n "${REVIEW}" ] || refuse "no conductor review by a trusted author on PR #${PR_NUMBER}"
REVIEW_COMMIT=$(printf '%s' "${REVIEW}" | jq -r '.commit_id // ""')
# The verdict is the payload's. A body too long for its payload is posted without one: then
# only the first line counts, the heading submit-review.sh writes (review_heading). The rest
# of the body holds agents' text, which may quote the All Clear heading (#3835).
APPROVED=$(printf '%s' "${REVIEW}" | jq -r "$(review_data_jq)"'
  (.body // "") as $b
  | ( [ try (review_data | .overall_approved) catch empty ]
      | .[0] ) as $payload
  | if ($payload | type) == "boolean" then $payload
    else ($b | split("\n") | (.[0] // "") | rtrimstr("\r")
          | . == "## Conductor Review Swarm — All Clear"
            or startswith("## Conductor Review Swarm — All Clear (partial: ")) end')
# An Incomplete review (a reviewer that should have run didn't, #3665) keeps overall_approved
# but says incomplete: true in its payload; its heading isn't All Clear either.
INCOMPLETE=""
if printf '%s' "${REVIEW}" | jq -e "$(review_data_jq)"'
  [ try (review_data | .incomplete) catch empty ]
  | .[0] == true' >/dev/null 2>&1; then
  INCOMPLETE=1
fi
# Findings a person accepted stand in for the All Clear (#3853). Never for an Incomplete review.
if [ "${APPROVED}" != "true" ] && [ -z "${INCOMPLETE}" ] && find_acceptance "${REVIEW}"; then
  ACCEPTED=1
  echo "Note: the blocking findings of the review on ${REVIEW_COMMIT:0:7} were accepted at the review stop (by ${ACCEPTED_BY})." >&2
fi

if [ "${REVIEW_COMMIT}" != "${PR_HEAD}" ] && [ -n "${ACCEPTED}" ]; then
  # An acceptance covers its commit and plain merges of the base. No re-review of those: it would
  # raise the accepted findings again. Any other change gets one (#4301, header).
  FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
    || fail "could not fetch origin/${BASE_BRANCH} to check the head against the accepted commit: ${FETCH_ERR}"
  ONLY_MERGES=1
  base_merge_only "${REVIEW_COMMIT}" "${PR_HEAD}" "${BASE_BRANCH}" || ONLY_MERGES=""
  if [ -z "${ONLY_MERGES}" ] || ! plain_merges "${REVIEW_COMMIT}" "${PR_HEAD}"; then
    NOT_ACCEPTED="the acceptance at ${REVIEW_COMMIT:0:7} doesn't cover the later changes in head ${PR_HEAD:0:7}, which are not a plain merge of ${BASE_BRANCH}"
    is_true "${AUTO_REREVIEW}" \
      || refuse "the review findings were accepted at ${REVIEW_COMMIT:0:7}, and head ${PR_HEAD:0:7} has changes since then that are not a plain merge of ${BASE_BRANCH}; run iterate-pr"
    ACCEPTED=""
    STALE_REREVIEW=1
    if [ -n "${ONLY_MERGES}" ]; then
      # Merges of the base with changes by hand: the review leaves out the base's own files.
      REREVIEW_SCOPE=$(review_rereview_after_conflict 2>&1) || fail "${REREVIEW_SCOPE}"
      HAND_MERGES="${BASE_MERGES}"
    fi
    echo "Note: the findings accepted at ${REVIEW_COMMIT:0:7} don't cover the changes since then; review-pr reviews them." >&2
  fi
elif [ "${REVIEW_COMMIT}" != "${PR_HEAD}" ]; then
  # An earlier run that merged the base leaves a head nothing re-reviewed (#3452).
  if is_true "${AUTO_REREVIEW}"; then
    FETCH_ERR=$(git fetch --quiet origin "${BASE_BRANCH}" 2>&1) \
      || fail "could not fetch origin/${BASE_BRANCH} to check the head against the review: ${FETCH_ERR}"
    # base_merge_only refuses a missing, unknown or non-ancestor review commit; returning
    # 1 means the review is an ancestor but the commits since it are more than base merges.
    if base_merge_only "${REVIEW_COMMIT}" "${PR_HEAD}" "${BASE_BRANCH}"; then
      if [ "${APPROVED}" != "true" ] && [ -z "${INCOMPLETE}" ] \
        && ! plain_merges "${REVIEW_COMMIT}" "${PR_HEAD}"; then
        # Blocking findings, then merges of the base changed by hand: the hand changes can answer
        # a finding, so review-pr decides; it leaves out the base's own files (#4487, header).
        STALE_REREVIEW=1
        REREVIEW_SCOPE=$(review_rereview_after_conflict 2>&1) || fail "${REREVIEW_SCOPE}"
        HAND_MERGES="${BASE_MERGES}"
        echo "Note: a merge of ${BASE_BRANCH} since the review on ${REVIEW_COMMIT:0:7} was changed by hand; review-pr reviews it." >&2
      else
        STALE_BASE_MERGE=1
      fi
    else
      STALE_REREVIEW=1
    fi
  fi
  if [ -z "${STALE_BASE_MERGE}" ] && [ -z "${STALE_REREVIEW}" ]; then
    refuse "last conductor review (${REVIEW_COMMIT:0:7}) predates head ${PR_HEAD:0:7}"
  fi
fi

if [ -n "${INCOMPLETE}" ]; then
  refuse "last conductor review (${REVIEW_COMMIT:0:7}) is incomplete (a reviewer that should have run didn't); re-run review-pr"
fi
REREVIEW_BLOCKING=""
REPLY_REREVIEW=""
if [ "${APPROVED}" != "true" ] && [ -z "${ACCEPTED}" ]; then
  NOT_CLEAR="last conductor review (${REVIEW_COMMIT:0:7}) is not All Clear, and its findings are not accepted: ${NOT_ACCEPTED}"
  # Up to 3 blocking findings as `reviewer file:line`, never their text: a message could say
  # "a person must approve", which the queue reads as a request for a sign-off (#3870).
  BLOCKING_LIST=$(blocking_list "${REVIEW}")
  [ -z "${BLOCKING_LIST}" ] || BLOCKING_LIST="; blocking: ${BLOCKING_LIST}"
  # A review on the head blocked only by sign-off findings that a person answered since: a full
  # re-review reads the reply and decides (#4141, header).
  if [ -z "${STALE_REREVIEW}" ] && [ -z "${STALE_BASE_MERGE}" ] && is_true "${AUTO_REREVIEW}" \
    && ! is_true "${DRY_RUN}" && sign_off_replied "${REVIEW}"; then
    REPLY_REREVIEW=1
    echo "Note: the review on ${REVIEW_COMMIT:0:7} is blocked only by sign-off findings, and ${SIGN_OFF_REPLY_BY} replied naming each test file since; review-pr runs again." >&2
  fi
  if [ -z "${STALE_REREVIEW}" ] && [ -z "${REPLY_REREVIEW}" ]; then
    # Only sign-off findings on the head itself: the human_review gate asks a person about them
    # (#4301, header).
    if [ -z "${STALE_BASE_MERGE}" ] && is_true "${ASK_SIGN_OFF}" && ! is_true "${AFTER_GATE}" \
      && SO_RAW=$(sign_off_only "${REVIEW}"); then
      SIGN_OFF_FINDINGS=$(jq -c "${FINDINGS_JQ_DEFS}"'map(finding_key)' <<<"${SO_RAW}") \
        || fail "could not read the sign-off findings of the review on ${REVIEW_COMMIT:0:7}"
      SIGN_OFF_REVIEW_ID=$(printf '%s' "${REVIEW}" | jq -r '.id // "" | tostring')
      find_earlier
      echo "Note: the review on ${REVIEW_COMMIT:0:7} is blocked only by sign-off findings; the human_review gate asks a person about them." >&2
    else
      # Plain merges of the base answer none of the findings: say what does (#4487).
      HINT=""
      [ -z "${STALE_BASE_MERGE}" ] \
        || HINT="; head ${PR_HEAD:0:7} differs from it only by plain merges of ${BASE_BRANCH}, which answer none of its findings: push the fix in a commit of its own, or accept the findings at iterate-pr's review stop"
      refuse "${NOT_CLEAR}${HINT}${BLOCKING_LIST}"
    fi
  fi
  # Commits of the PR's own follow a review with blocking findings: a re-review decides whether
  # each is fixed, through review-pr's previous-round carry-over (#3587), which carries only
  # findings with a file, read from a readable payload (header).
  if [ -n "${STALE_REREVIEW}" ]; then
    case "$(blocking_state "${REVIEW}")" in
      carryable) REREVIEW_BLOCKING=1 ;;
      fileless) refuse "${NOT_CLEAR}; its blocking findings include one with no file (a reviewer that failed?), which a re-review of the new commits can't check; re-run review-pr${BLOCKING_LIST}" ;;
      none) refuse "${NOT_CLEAR}; its data lists no blocking findings, so a re-review of the new commits couldn't check what kept it from All Clear; re-run review-pr" ;;
      *) refuse "${NOT_CLEAR}; its data payload can't be read, so a re-review of the new commits couldn't check its findings; re-run review-pr" ;;
    esac
  fi
fi

# submit-review posts an All Clear as a COMMENT, not an APPROVE, when the PR changes
# the review pipeline: a person must approve it. sign_off (the queue's `queue approve`,
# #3496) is that person's say-so without the pre-merge gate confirm opens. The queue runner
# parks an item on this refusal's "a person must approve" wording. With ask_sign_off the
# question is asked at the human_review gate instead (#3846).
if printf '%s' "${REVIEW}" | jq -e '(.body // "") | contains("changes the review pipeline") or contains("Couldn'"'"'t check whether this PR changes the review pipeline")' >/dev/null; then
  if [ "$(pr '.reviewDecision // ""')" != "APPROVED" ] && ! is_true "${SIGNED_OFF}"; then
    if ! is_true "${CONFIRM}" && ! is_true "${ASK_SIGN_OFF}"; then
      refuse "review pipeline changed; a person must approve, or re-run with confirm=true"
    fi
    REVIEW_WITHHELD=true
    # Without the notice that names the changed files (lib-review-notice.sh), the review
    # couldn't check for them.
    if printf '%s' "${REVIEW}" | jq -e '(.body // "") | contains("changes the review pipeline that reviewed it") | not' >/dev/null; then
      PIPELINE_UNCHECKED=1
    fi
  fi
fi

# New commits after the review: a sign_off was given for the PR as reviewed, so it
# doesn't cover new commits that change the review pipeline (#3610). Refuse before
# spending a re-review the recheck would refuse anyway. With ask_sign_off the gate asks about
# them, but not when a sign_off came along: the recheck would take it for the new commits too.
if [ -n "${STALE_REREVIEW}" ]; then
  # Only the PR's own commits: a two-dot diff would also list files a merge of the base
  # brought in, which submit-review's three-dot diff leaves out.
  RANGE_FILES=$(git rev-list --no-merges "${REVIEW_COMMIT}..${PR_HEAD}" "^origin/${BASE_BRANCH}" 2>&1 \
    | git diff-tree --stdin --no-commit-id --name-only -r --no-renames 2>&1) \
    || fail "could not list the files changed since the last review (${REVIEW_COMMIT:0:7}..${PR_HEAD:0:7}): $(printf '%s' "${RANGE_FILES}" | tr '\n' ' ' | head -c 300)"
  # What a merge of the base changed by hand is the PR's own too (#4301).
  for c in ${HAND_MERGES}; do
    hand_changed_files "${c}" \
      || refuse "could not tell which files were changed by hand in the merge ${c:0:7} (${BASE_MERGE_ERROR}); run iterate-pr"
    RANGE_FILES="${RANGE_FILES}"$'\n'"${HAND_CHANGED_FILES}"
  done
  # awk reads to the end: head would stop early and end the check with exit 141 when the
  # names fill more than a pipe (#4543).
  PIPELINE_CHANGED=$(printf '%s\n' "${RANGE_FILES}" | review_pipeline_files_in_range "${REVIEW_COMMIT}" "${PR_HEAD}" | awk 'NR <= 5' | paste -sd, - | sed 's/,/, /g')
  if [ -n "${PIPELINE_CHANGED}" ] && [ "$(pr '.reviewDecision // ""')" != "APPROVED" ] && ! is_true "${CONFIRM}"; then
    if ! is_true "${ASK_SIGN_OFF}"; then
      refuse "review pipeline changed in commits after the last review (${PIPELINE_CHANGED}); a person must approve, or re-run with confirm=true"
    elif is_true "${SIGNED_OFF}"; then
      refuse "review pipeline changed in commits after the last review (${PIPELINE_CHANGED}), which the sign-off doesn't cover; run verify-and-merge again to be asked"
    fi
  fi
fi

# 5. Required checks (read by lib-pr-checks.sh: gh's JSON counts whatever its exit code).
read_required_checks "${PR_NUMBER}" || fail "${CHECKS_ERROR}"
# No checks yet may mean GitHub hasn't registered them for a fresh push (#3642): read again
# for a short window before treating the list as empty, unless the base branch says that the
# repo's PRs run no CI (#3812).
if [ "$(printf '%s' "${CHECKS}" | jq 'length')" -eq 0 ] && [ "${EMPTY_CHECKS_POLLS}" -gt 0 ] && ! is_true "${DRY_RUN}"; then
  if pr_runs_no_ci "${BASE_BRANCH}"; then
    echo "Note: origin/${BASE_BRANCH} sets [ci] ${SETTING_KEY_USED} = false; not waiting for checks to register." >&2
  else
    echo "Note: ${CHECKS_EMPTY_REASON:-no required checks reported} yet for PR #${PR_NUMBER}; waiting up to $((EMPTY_CHECKS_POLLS * EMPTY_CHECKS_INTERVAL))s for them to register." >&2
    polls=0
    while [ "${polls}" -lt "${EMPTY_CHECKS_POLLS}" ]; do
      sleep "${EMPTY_CHECKS_INTERVAL}"
      read_required_checks "${PR_NUMBER}" || fail "${CHECKS_ERROR}"
      polls=$((polls + 1))
      [ "$(printf '%s' "${CHECKS}" | jq 'length')" -eq 0 ] || break
    done
  fi
fi
REQUIRED_NAMES=$(printf '%s' "${CHECKS}" | jq -r '[.[].name] | join(",")')
if [ "$(printf '%s' "${CHECKS}" | jq 'length')" -eq 0 ]; then
  echo "Warning: ${CHECKS_EMPTY_REASON:-no required checks reported} for PR #${PR_NUMBER}; continuing." >&2
else
  FAILING=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket == "fail" or .bucket == "cancel") | .name] | join(", ")')
  if [ -n "${FAILING}" ]; then
    # An infrastructure error gets one rerun (#4304, header); the check then counts as pending.
    if ! is_true "${DRY_RUN}"; then
      ci_rerun_failing "$(printf '%s' "${CHECKS}" | jq -c '[.[] | select(.bucket == "fail" or .bucket == "cancel")]')" "${PR_HEAD}"
    fi
    [ "${CI_RERUN_VERDICT}" = "wait" ] || refuse "required check failing: ${FAILING}${CI_RERUN_SUFFIX}"
  fi
  PENDING=$(printf '%s' "${CHECKS}" | jq -r '[.[] | select(.bucket == "pending" or .bucket == "fail" or .bucket == "cancel") | .name] | join(", ")')
  if [ -n "${PENDING}" ]; then
    if [ -n "${STALE_BASE_MERGE}" ]; then
      echo "Note: required checks still running (${PENDING}); wait-for-pr-checks waits for them." >&2
    elif [ -n "${STALE_REREVIEW}" ] || [ -n "${REPLY_REREVIEW}" ]; then
      echo "Note: required checks still running (${PENDING}); wait-for-rereview-checks waits for them after the re-review." >&2
    elif is_true "${WAIT_FOR_CHECKS}"; then
      CHECKS_PENDING=1
      echo "Note: required checks still running (${PENDING}); wait-for-pending-checks waits for them." >&2
    elif [ -n "${FAILING}" ]; then
      WAIT_FOR_RERUN=1
    else
      refuse "required checks still running: ${PENDING}"
    fi
  fi
fi

# 6. Conflicts. With AUTO_REREVIEW the local merge in step 7 decides (#3869, header).
GH_CONFLICT=""
GH_CONFLICT_MSG="PR #${PR_NUMBER} has merge conflicts with ${BASE_BRANCH}; run rebase-and-fix"
# Whether an agent may resolve a conflict, decided once for step 6 and step 7. The review of
# an agent's resolution would raise the accepted findings again, so they rule it out, unless
# they are all sign-off findings and the gate can ask about them again (#4301).
AGENT_RESOLVES=""
CONFLICT_SUFFIX=""
if is_true "${AUTO_REREVIEW}" && ! is_true "${DRY_RUN}"; then
  if [ -z "${ACCEPTED}" ] || { is_true "${ASK_SIGN_OFF}" && sign_off_only "${REVIEW}" >/dev/null; }; then
    AGENT_RESOLVES=1
  else
    CONFLICT_SUFFIX="; the accepted findings don't cover a conflict resolved by an agent, run iterate-pr"
  fi
fi
if [ "$(pr '.mergeable')" = "CONFLICTING" ]; then
  if is_true "${DEFER_BASE}"; then
    BASE_DEFERRED=true
  elif [ -z "${AGENT_RESOLVES}" ]; then
    refuse "${GH_CONFLICT_MSG}${CONFLICT_SUFFIX}"
  else
    GH_CONFLICT=1
  fi
fi

# Linked issues: the rule close-linked-issues.yml uses, same-repo only.
LINKED=$(pr '.body // ""' | tr -d '\r' | grep -oiE '(closes|fixes|resolves)[[:space:]]+#[0-9]+' | grep -oE '[0-9]+' | sort -un | tr '\n' ' ' | sed 's/ $//' || true)
if [ -z "${LINKED}" ] && [[ "${TICKET_SOURCE_ID:-}" =~ ^[0-9]+$ ]]; then
  LINKED="${TICKET_SOURCE_ID}"
fi

# 7. The branch must contain its base.
git fetch --quiet origin "${BASE_BRANCH}" || fail "could not fetch origin/${BASE_BRANCH}"
# What the gate shows for a withheld review: the whole PR's review-pipeline files, as
# lib-review-notice.sh lists them. NUL-terminated, so git doesn't quote unusual names.
# With ask_sign_off the files also decide: a re-review written by the changed pipeline may carry
# no notice, and that must not skip the question.
if { is_true "${REVIEW_WITHHELD}" || is_true "${ASK_SIGN_OFF}"; } \
  && [ "$(pr '.reviewDecision // ""')" != "APPROVED" ] && ! is_true "${SIGNED_OFF}"; then
  PR_FILES=$(git diff -z --no-renames --name-only "origin/${BASE_BRANCH}...HEAD" | tr '\n\0' '?\n') \
    || fail "could not list the files PR #${PR_NUMBER} changes"
  PR_PIPELINE_FILES=$(printf '%s\n' "${PR_FILES}" | review_pipeline_files_in_range "$(git merge-base "origin/${BASE_BRANCH}" HEAD 2>/dev/null)" HEAD | jq -Rnc '[inputs | select(. != "")]') \
    || fail "could not list the review-pipeline files PR #${PR_NUMBER} changes"
  [ "${PR_PIPELINE_FILES}" = "[]" ] || REVIEW_WITHHELD=true
  [ -n "${PIPELINE_UNCHECKED}" ] || WITHHELD_FILES="${PR_PIPELINE_FILES}"
fi
if is_true "${REVIEW_WITHHELD}" && is_true "${AFTER_GATE}"; then
  sign_off_covers_head
fi
# An earlier prepare-merge run's sign-off that still covers the head (#4649, header).
is_true "${AFTER_GATE}" || earlier_sign_off
if git merge-base --is-ancestor "origin/${BASE_BRANCH}" HEAD; then
  # GitHub says it conflicts, yet there is nothing to merge: refuse as before.
  [ -z "${GH_CONFLICT}" ] || refuse "${GH_CONFLICT_MSG}"
  BASE_DEFERRED=false # gh's mergeable can lag behind a push
elif is_true "${DEFER_BASE}"; then
  echo "Note: origin/${BASE_BRANCH} moved again; sync-base merges it in before the merge." >&2
  BASE_DEFERRED=true
else
  if is_true "${DRY_RUN}"; then
    refuse "branch does not contain origin/${BASE_BRANCH} (dry run: not merging it in)"
  fi
  if ! MERGE_OUT=$(git merge --no-edit "origin/${BASE_BRANCH}" 2>&1); then
    # Unmerged paths mean a real conflict; anything else (no git identity, a hook,
    # unrelated histories, a dirty index) keeps git's own message.
    CONFLICTED=$(git ls-files -u | head -1) || CONFLICTED=""
    CONFLICT_FILES=$(git diff --name-only --diff-filter=U | awk 'NR <= 20' | paste -sd, - | sed 's/,/, /g') || CONFLICT_FILES=""
    git merge --abort >/dev/null 2>&1 || true
    if [ -n "${CONFLICTED}" ]; then
      if [ -n "${AGENT_RESOLVES}" ]; then
        # Nothing was committed or pushed: the workflow resolves it on PR_HEAD (#3869).
        MERGED_FROM="${PR_HEAD}" # unless an earlier merge is in the history
        # What the review after the resolution covers (#4211, header): the setting, or the
        # whole PR for a sign-off reply; since the last review's commit, else the head.
        if [ -n "${REPLY_REREVIEW}" ]; then
          CONFLICT_SCOPE=full
        elif ! CONFLICT_SCOPE=$(review_rereview_after_conflict 2>&1); then
          fail "${CONFLICT_SCOPE}"
        fi
        CONFLICT_SINCE="${PR_HEAD}"
        if [ -n "${REVIEW_COMMIT}" ] && git merge-base --is-ancestor "${REVIEW_COMMIT}" "${PR_HEAD}" 2>/dev/null; then
          CONFLICT_SINCE="${REVIEW_COMMIT}"
        fi
        if [ "${CONFLICT_SCOPE}" = "full" ]; then
          CONFLICT_REVIEW="a full review"
        else
          CONFLICT_REVIEW="a review of the resolution and the PR's files changed since ${CONFLICT_SINCE:0:7}"
        fi
        emit base_conflicts "${PR_HEAD}" "${BASE_BRANCH} conflicts with the branch in: ${CONFLICT_FILES}; resolving it with an agent, then ${CONFLICT_REVIEW}, and one iterate-pr round on a blocking finding" "${CONFLICT_SINCE}" "${CONFLICT_FILES}" "${CONFLICT_SCOPE}"
        exit 0
      fi
      refuse "branch conflicts with ${BASE_BRANCH}; run rebase-and-fix${CONFLICT_SUFFIX}"
    fi
    fail "merging origin/${BASE_BRANCH} failed: $(printf '%s' "${MERGE_OUT}" | tr '\n' ' ' | head -c 300)"
  fi
  git_push_retry origin HEAD >/dev/null || fail "merged ${BASE_BRANCH} into the branch but the push failed"
  NEW_HEAD=$(git rev-parse HEAD)
  if [ -n "${ACCEPTED}" ]; then
    # The acceptance covers the merge, so only the new head's checks are missing (#3853).
    # recheck-after-checks then checks that it is a plain merge.
    if is_true "${AUTO_REREVIEW}" && is_true "${WAIT_FOR_CHECKS}"; then
      emit checks_pending "${NEW_HEAD}" "merged ${BASE_BRANCH} into the branch (new head ${NEW_HEAD:0:7}); the findings accepted at ${REVIEW_COMMIT:0:7} still cover it, waiting for its checks"
      exit 0
    fi
    refuse "merged ${BASE_BRANCH} into the branch (new head ${NEW_HEAD:0:7}); the accepted findings still cover it, so re-run verify-and-merge once its checks pass"
  fi
  if is_true "${AUTO_REREVIEW}"; then
    # Every other check passed: the merge is the only thing wrong. The workflow re-reviews
    # the new head, waits for its checks and checks again (#3436).
    emit base_merged "${NEW_HEAD}" "merged ${BASE_BRANCH} into the branch (new head ${NEW_HEAD:0:7}); re-reviewing with iterate-pr"
    exit 0
  fi
  refuse "merged ${BASE_BRANCH} into the branch (new head ${NEW_HEAD:0:7}); re-review with iterate-pr, then re-run verify-and-merge (or leave auto_rereview on)"
fi

if [ -n "${STALE_BASE_MERGE}" ]; then
  emit base_merged "${PR_HEAD}" "head ${PR_HEAD:0:7} differs from the last review (${REVIEW_COMMIT:0:7}) only by merges of ${BASE_BRANCH}; re-reviewing with iterate-pr"
  exit 0
fi

if [ -n "${STALE_REREVIEW}" ]; then
  NEW_COMMITS=$(git rev-list --count "${REVIEW_COMMIT}..${PR_HEAD}" 2>/dev/null || echo "?")
  if [ -n "${REREVIEW_BLOCKING}" ]; then
    emit needs_rereview "${PR_HEAD}" "head ${PR_HEAD:0:7} has ${NEW_COMMITS} commit(s) since the last review (${REVIEW_COMMIT:0:7}), which had blocking findings; running review-pr (scope ${REREVIEW_SCOPE}), which checks whether each is fixed" "${REVIEW_COMMIT}" "" "${REREVIEW_SCOPE}"
    exit 0
  fi
  emit needs_rereview "${PR_HEAD}" "head ${PR_HEAD:0:7} has ${NEW_COMMITS} commit(s) since the last review (${REVIEW_COMMIT:0:7}); running an incremental review-pr" "${REVIEW_COMMIT}"
  exit 0
fi

if [ -n "${REPLY_REREVIEW}" ]; then
  # A full review, so Test Coverage runs again (#4141, header).
  emit needs_rereview "${PR_HEAD}" "the last review (${REVIEW_COMMIT:0:7}) is blocked only by sign-off findings (removed or flipped tests), and ${SIGN_OFF_REPLY_BY} replied on the PR naming each test file since; running a full review-pr" "" "" full
  exit 0
fi

REVIEWED_HOW="reviewed on ${PR_HEAD:0:7}"
[ -z "${ACCEPTED}" ] || REVIEWED_HOW="reviewed on ${REVIEW_COMMIT:0:7}, its findings accepted by ${ACCEPTED_BY}"
[ "${SIGN_OFF_FINDINGS}" = "[]" ] \
  || REVIEWED_HOW="${REVIEWED_HOW}, a person is asked about $(jq 'length' <<<"${SIGN_OFF_FINDINGS}") removed or flipped test finding(s) before the merge"
if [ -n "${CHECKS_PENDING}" ]; then
  emit checks_pending "${PR_HEAD}" "PR #${PR_NUMBER} is ${REVIEWED_HOW}; waiting for required checks: ${PENDING}"
  exit 0
fi

if [ -n "${WAIT_FOR_RERUN}" ]; then
  # No later step waits for the rerun (#4304, header). A refusal there ends this script, with its
  # FLOW_STOP line last on stderr.
  echo "Note: waiting for the rerun of the required checks (${PENDING})." >&2
  WAIT_SCRIPT=$(lib_path wait-for-pr-checks) || fail "could not find wait-for-pr-checks to wait for the rerun"
  export PR_NUMBER
  REQUIRED_CHECKS="${REQUIRED_NAMES}" WAIT_ALL_CHECKS=false ON_FAIL=refuse DRY_RUN=false \
    lib_run "${WAIT_SCRIPT}" >/dev/null || exit 1
fi

find_merged_from
jq -n --arg n "${PR_NUMBER}" --arg title "${PR_TITLE}" --arg base "${BASE_BRANCH}" --arg from "${MERGED_FROM}" \
  --arg sha "${PR_HEAD}" --arg issues "${LINKED}" --arg req "${REQUIRED_NAMES}" --arg how "${REVIEWED_HOW}" \
  --arg deferred "${BASE_DEFERRED}" --arg url "${PR_URL}" --arg withheld "${REVIEW_WITHHELD}" --arg files "${WITHHELD_FILES}" \
  --arg rerun "${CI_RERUN_CONTEXT:+ ${CI_RERUN_CONTEXT}.}" \
  --arg so "$(sign_off_out pr_ready)" --arg so_id "$(sign_off_id_out pr_ready)" --arg esha "${EARLIER_SIGNED_OFF_SHA}" --arg erun "${EARLIER_SIGNED_OFF_RUN}" '
  {markers: ["pr_ready"], rereview_since: "", rereview_scope: "incremental", base_deferred: $deferred,
   pr_url: $url, review_withheld: $withheld, withheld_files: $files, earlier_signed_off_sha: $esha, earlier_signed_off_run: $erun,
   context: "PR #\($n) is ready to verify: \($how), required checks green, base \($base).\($rerun)",
   pr_number: $n, pr_title: $title, base_branch: $base, head_sha: $sha, linked_issues: $issues, required_checks: $req,
   conflict_files: "", sign_off_findings: $so, sign_off_review_id: $so_id}
  + (if $from != "" then {merged_from: $from} else {} end)' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

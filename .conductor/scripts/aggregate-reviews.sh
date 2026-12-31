#!/usr/bin/env bash
# aggregate-reviews.sh — combine the review swarm's outputs (#3064).
#
# Runs as review-pr's `review-aggregator` step, replacing the aggregator agent:
# every output here is determined by the reviewers' outputs, so no model call.
#
# Env: PRIOR_CONTEXTS — the engine's prior_contexts JSON array. Each entry has
#   step, iteration, context, markers, structured_output (a JSON string or null).
#
# A wrapper since #3707: the aggregation is `conductor pipeline review-state` (conductor-core's
# pipeline::review_state, typed data and unit tests instead of a jq program, conductor 0.29.0
# or later), which reads PRIOR_CONTEXTS from the environment, or the file PRIOR_CONTEXTS_FILE
# names when the history is too large for it (#4413). This script reads the
# `[review] warnings_block` setting, adds the FLOW_OUTPUT markers and passes the output
# through. It fails closed (a blocking finding, never an approval) when the command can't run
# (an older conductor without the subcommand, run ./install-cli.sh) or rejects the input. A
# repo may still override this script. The rules the command applies:
#
# - Reviewer entries are found by convention (#3544): every step named review-* except
#   review-reply-check and review-aggregator, plus validate-workflows. So a reviewer a repo
#   adds in its hook-reviewers workflow counts without editing this script. The `reviewers`
#   table (lib-reviewers.sh and conductor-core's pipeline::review_state::reviewers) only gives known reviewers a display name and labels; an unknown one gets a
#   name derived from its step name and the `enhancement` label. A reviewer blocks
#   when it has the has_review_issues marker or any critical/warning finding (warnings
#   only under the default `[review] warnings_block`, see below).
#   A reviewer whose output can't be parsed or has no boolean `approved` (the
#   review-findings schema), or that doesn't approve but lists
#   no finding, gets a blocking finding saying so: malformed output is never
#   read as approval.
# - A disputed-only re-review (#3720) runs some reviewers and carries the others from the
#   review being disputed: the last select-reviewers entry's carried_reviewers. Each carried
#   name that no reviewer of this round reports under is added as an approval with no
#   findings (select-reviewers never carries a reviewer that still blocked), so reviewed_by
#   still names every reviewer. Output carried_reviewers (the names actually carried, [] when
#   none) and, when any, carried_from {review_id, head}.
# - review-reply-check (a small agent that runs only when the PR has replies
#   since the last review) lists findings a reply already answered. Those move
#   to answered_findings, except: answers from anyone but a repo owner, member or
#   collaborator or an installed app, and Security and critical findings, which a
#   bot's reply (triage pushback) can't answer: only a person's (a User with that
#   association) can, and the entry then has answered_by_person (#3624;
#   submit-review keeps only those). A reply counts when it is an inline comment on the
#   file or names it by full path or by basename as a whole token (`queries.rs:181`).
# - A sign-off finding (a removed or flipped test, #3986) whose tests a person accepted, as the
#   accepted-tests step says from conductor's records, moves to accepted_sign_offs and doesn't
#   block (#4312). A test that isn't accepted is asked about as before.
# - Any other finding a person accepted at a gate moves to accepted_findings and doesn't block while
#   its file, and every file its text names, is the same as at the accepted commit (#4520). The
#   accepted-tests step lists those that hold, from conductor's records. This is decided before any
#   ruling or reply. A finding of this round counts as accepted only when it is the same to the
#   letter; any other one blocks, also at the same line.
# - The reviewer that raised a blocking finding of the previous review rules on it, in its output's
#   optional `previous` list (#4689), and the ruling counts before anything review-reply-check says.
#   `resolved` settles it (resolved_findings, with the reviewer's reason) when git shows a change
#   since the review that raised it, and for a Security or critical finding only when reply-check
#   says `fixed` too. `open` carries it as blocking with the reviewer's reason, once, unless a
#   trusted reply answered it. The rules below decide only without a ruling that counts: the
#   reviewer gave none, didn't run, was carried, or its output is unreadable.
# - Every blocking finding of the previous review (fetch-previous-round's previous_blocking,
#   #3587) is accounted for, so the aggregate can't approve while one is neither fixed nor
#   answered, even when no reviewer repeats it. A finding is set aside when a reviewer raised
#   it again this round (same reviewer and file, within 10 lines), when review-reply-check says
#   it was fixed and git shows the file changed since the review that first raised it (#3624) (never on an
#   unchanged head, or when git couldn't tell), when it was fixed in another file (below), or
#   when it was answered (the same trust rules as above). Any other one
#   is carried over as blocking, marked `carried_from` with a "Still open from the previous
#   review" note. A missing or failed reply-check leaves them open. When the previous review's
#   data is unreadable, nothing is carried over. A carried finding that review-reply-check said
#   is `open`, with a reason, on a file that changed reads "partly fixed in <sha>: <reason>"
#   instead of "neither fixed nor answered" (<sha>: its last_change, else HEAD's short sha); it
#   still blocks (#4289).
# - review-reply-check says `unverified` when the file changed but the evidence it got (a cut-off
#   diff, a fix that moved into another file) can't confirm the fix (#3749). Such a finding moves
#   to unverified_findings ("May be fixed in <sha>; not re-raised by <reviewer>.") and doesn't
#   block when all of these hold: git shows the file changed (file_changed == true), the reviewer
#   that raised it ran fresh this round with readable output (a reviewer select-reviewers
#   carried, or one that didn't run, never looked again) and didn't raise it again, not even as an
#   off-diff finding, and it is neither a Security nor a critical finding. Otherwise it is carried as blocking, worded "not
#   confirmed fixed (<reason>)" instead of "neither fixed nor answered". Unverified findings
#   aren't carried into the next round: only blocking_findings are. A carried message's earlier
#   "Still open from the previous review" prefix is replaced, not stacked.
# - When the cited file didn't change (file_changed == false), the fix may be in another file,
#   such as a new test file (#3783). `fixed` then counts only when git shows other files changed
#   (other_files_changed == true), the reviewer that raised the finding ran fresh this round with
#   readable output and didn't raise it again, not even as an off-diff finding, and it is neither
#   a Security nor a critical finding. It is output in fixed_elsewhere_findings (absent when
#   empty). `unverified` counts under the same conditions, with in_other_file on its entry.
#   Otherwise the finding is carried as blocking, "not confirmed fixed".
# - review-reply-check sometimes says `open` only because its evidence left out the fix (#3866).
#   fetch-previous-round marks each finding's evidence (evidence_complete, false when a diff was
#   cut off or a changed file's diff wasn't shown), and reply-check quotes the line that shows an
#   open problem (quote, with quote_file when it is in another file). The command looks for the
#   quote in those files at git HEAD in the current directory, the worktree. An `open` finding
#   with evidence_complete == false and no quote found at HEAD counts as `unverified` under the
#   conditions above, its reason prefixed "Reply check said open, but its evidence was cut off
#   and it quoted no line found at HEAD". A quote found at HEAD, or a file git can't read, keeps
#   it blocking; a missing evidence_complete counts as complete.
# - A finding a reviewer tagged with `decision: N` only disputes decision N the user made at
#   the plan gate (#3484). When N is within 1..decision_count of the last fetch-plan-decisions
#   entry, it moves to decided_findings and doesn't block, except Security findings and
#   critical findings, which keep blocking (the tag is model output), as with answered_findings.
#   Without that entry, or with N out of range, it blocks as before. The "did not approve but
#   listed no finding" check still counts it.
# - Blocking on-diff findings that different reviewers raise about one problem merge into
#   one finding (#3482). Two link when they are in the same file and within 10 lines and
#   their suggested fixes name a common code identifier (snake_case, CamelCase or a :: path);
#   findings at the same (file, line) always link. Links chain (single linkage). A group keeps
#   its highest severity, lists the other reviewers in `also_raised_by` and appends their
#   messages. Security leads a group it is in, so its rules still apply. File-less
#   synthetic findings never merge.
# - Off-diff findings are deduplicated by (file, line), keeping the higher
#   severity, and labelled by reviewer (plus `bug` for critical).
# - `[review] warnings_block` (lib-review-delivery.sh's review_setting, default true, #3722):
#   with false, after the merge above, every blocking finding of warning severity moves to
#   nonblocking_warnings, labelled by its reviewer, and doesn't block: the review approves
#   when only warnings remain. A merged group with a critical member is critical and still
#   blocks; a warning several reviewers raised stays a warning. The synthetic findings for a
#   reviewer that returned no parseable output or did not approve but listed no finding always
#   block. With true (or an invalid value), nonblocking_warnings is [] and nothing changes.
#
# Emits the review-aggregator schema fields (reviewed_by, blocking_findings,
# answered_findings, decided_findings, off_diff_findings, nonblocking_warnings, unverified_findings,
# fixed_elsewhere_findings, resolved_findings, accepted_sign_offs and accepted_findings (each when not empty),
# overall_approved, summary) and, since a
# script step can't derive schema markers, the markers themselves: approved,
# has_review_issues, has_blocking_findings, has_warnings.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-review-delivery.sh
source "$(lib_path lib-review-delivery.sh)"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

emit_error() {
  # Fails closed: an aggregation error must not read as approval.
  echo "ERROR: $1" >&2
  jq -cn --arg msg "$1" '{
    markers: ["has_review_issues", "has_blocking_findings", "has_warnings"],
    context: ("Review aggregation failed: " + $msg),
    reviewed_by: "",
    blocking_findings: [{reviewer: "Aggregator", file: "", line: 0, severity: "warning",
      message: ("The review could not be aggregated: " + $msg)}],
    answered_findings: [], decided_findings: [], off_diff_findings: [], nonblocking_warnings: [],
    unverified_findings: [],
    overall_approved: false,
    summary: ("Review aggregation failed: " + $msg)
  }' | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
  exit 1
}

# A history too large for the environment arrives as PRIOR_CONTEXTS_FILE (#4413), which the
# command reads itself: export the value only when it didn't come from a file.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || emit_error "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read"
[ -n "${PRIOR_CONTEXTS_FILE-}" ] || export PRIOR_CONTEXTS

# Whether warning findings block (#3722). An invalid value warns and keeps the default (true).
WARNINGS_BLOCK=$(review_setting warnings_block true)

rc=0
pipeline_conductor pipeline review-state --warnings-block "${WARNINGS_BLOCK}" --format json || rc=$?
[ -z "${PC_ERR}" ] || printf '%s\n' "${PC_ERR}" >&2
if [ "${PC_TMPFAIL}" -eq 1 ]; then
  emit_error "could not create a temp file to run \`pipeline review-state\`"
fi
if [ "${rc}" -ne 0 ] && pipeline_conductor_unavailable; then
  emit_error "\`${PC_CMD_TEXT}\` can't run \`pipeline review-state\` (conductor 0.29.0 or later aggregates the review); run ./install-cli.sh"
fi
# The command prints one JSON object, the fail-closed one (exit 1) on bad input.
if ! jq -e 'type == "object" and has("overall_approved")' >/dev/null 2>&1 <<< "${PC_OUT}"; then
  emit_error "\`${PC_CMD_TEXT} pipeline review-state\` failed (exit ${rc}) and printed no aggregate"
fi

printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "${PC_OUT}"
exit "${rc}"

#!/usr/bin/env bash
# pr-body.sh — print the PR description built from PRIOR_CONTEXTS (#3148, #3333).
#
# PRIOR_CONTEXTS is the engine's {{prior_contexts}} JSON array of {step, context,
# structured_output, ...}, one entry per completed step in run order (the engine
# appends, so a repeated name keeps every occurrence). The body is:
#   ## Summary         the plan's summary (implement's summary when there is no plan), minus
#                      sentences naming a local path: a /Users/ or /home/ directory, a
#                      .git/worktrees/ path or a PLAN.md path (#3422)
#   ## Implementation  the first implement / implement-ticket context (later ones are
#                      verify-loopback fixes), minus sentences claiming the code wasn't
#                      built, tested, compiled or run: implement writes its summary before
#                      verify runs and is told not to run cargo (#3333)
#   ## Decisions       when the plan has decisions and the plan gate ran: each question, its
#                      default and the acceptance item it defers (the plan's `defers`), then the
#                      gate's answer from PLAN_GATE_FEEDBACK (the defaults kept when empty, else
#                      the feedback quoted). verify-acceptance reads it to mark a deferred
#                      criterion `deferred` instead of `fail` (#3423). PLAN_GATE_FEEDBACK unset or
#                      empty (the gate never ran) omits it.
#   ## Measurements    the measurements the plan's criteria ask for (#4522), from the last entry
#                      other than the plan with a `measurements` list: per criterion the command,
#                      the commit, the numbers and the load average, then a "No measurement for:"
#                      line for each planned one that has none (lib-measurements.sh). Built here,
#                      like the proof. Omitted when the plan lists none and no entry took one
#   ## Needs a person  what an agent says needs a person (#4785): the `needs_person` entries of
#                      every change report in the history, each `what` once, with its command as
#                      inline code (shown, never run), and the same as base64 JSON in an HTML
#                      comment that update-pr-smokes.sh and needs-person.sh read
#                      (lib-needs-person.sh). Spliced in before ## Measurements. Omitted without
#                      an entry
#   ## Proof of the criteria  the tests an agent listed for each acceptance criterion (#4365),
#                      from the last entry with a `proof`, or why there is none, and the same as
#                      JSON in an HTML comment that acceptance-checks.sh and check-proof.sh read
#                      (lib-criteria-proof.sh). Built here, not by conductor, so it works with
#                      an older one. Omitted when no entry has a `proof`
#   ## Verification    what the last verify entry ran, when it passed. "Last" skips the summary
#                      entry (context only, no structured output) that `call workflow verify`
#                      appends under the child's name after the child's own entries. It lists
#                      the passing checks, then the skipped `test_when: ` checks with their
#                      reason (#3785); other skipped checks are not listed. When verify
#                      recorded the commit it tested (`tested_sha`, #4022), the intro names it,
#                      a line says so when PR_BODY_HEAD differs (commits followed it), and two
#                      HTML comments carry the SHA and the passing check names for
#                      verified-sha.sh
#   ## Smokes          the last verify entry's `smokes` (#3453): each workflow whose dry-run smoke
#                      verify ran (changed, or calling a changed child), its result and run ID.
#                      A failing smoke is listed as FAIL, never dropped. Omitted when verify ran
#                      no smokes (no .wf/.wft change). When the smokes ran against a copy of the
#                      database (the branch adds a migration, #3469), a closing line says so
#   ## Workflow diagrams  for the whole body only, from workflow-diagrams.sh (#4283): a Mermaid
#                      diagram of each .wf workflow and .wft template the PR changes since
#                      PR_BODY_BASE (push-and-pr.sh sets it to origin/<base>), spliced in
#                      before ## Risks and open questions (else at the end). Left out when
#                      PR_BODY_BASE is unset, `[pr_body] workflow_diagrams = false`, nothing
#                      changed or the conductor has no `workflow diagram`; its failure never
#                      fails this script
#   ## Risks and open questions
# PR_BODY_SECTION=smokes prints only the ## Smokes section (empty when there is none), for
# update-pr-smokes.sh, and PR_BODY_SECTION=verification only the ## Verification section
# (#4022, conductor 0.34.1 or later). PR_BODY_HEAD is the commit the body is written for;
# unset, it is this checkout's HEAD. PR_BODY_SECTION=decisions prints the body of the ## Decisions section
# without its heading (empty when there is none), for push-and-pr.sh's plan_decisions export,
# which reaches the reviewers (#3484), PR_BODY_SECTION=proof only the ## Proof of the
# criteria section (#4365), for update-pr-smokes.sh, and PR_BODY_SECTION=measurements only the
# ## Measurements section (#4522), and PR_BODY_SECTION=needs_person only the ## Needs a person
# section (#4785), for update-pr-smokes.sh. Output is empty (exit 0) when there is no plan or implement summary, so the caller falls
# back to the commit bodies. Exit 1 with no stderr when PRIOR_CONTEXTS is unset or empty;
# exit non-zero with the reason on stderr when it can't be
# parsed.
#
# A wrapper since #3708: `conductor pipeline pr-body` (conductor-core's pipeline::pr_body,
# conductor 0.29.0 or later) builds the text from PRIOR_CONTEXTS, PLAN_GATE_FEEDBACK and
# PR_BODY_SECTION, which it reads from the environment (PRIOR_CONTEXTS, or the file
# PRIOR_CONTEXTS_FILE names when the history is too large for it, #4413). When the command can't run (an older
# conductor without the subcommand), this exits 1 with one line on stderr, so push-and-pr.sh
# warns and falls back to --fill. A repo may still override this script.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)" || exit 1

# Too large for the environment, the history arrives as PRIOR_CONTEXTS_FILE (#4413), which the
# command reads itself; a file that can't be read exits 1 with the reason on stderr.
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
contexts="${PRIOR_CONTEXTS}"
# Exit 1 (no stderr) only when the value is empty (#3350).
trimmed="${contexts#"${contexts%%[![:space:]]*}"}"
trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
if [ -z "$trimmed" ]; then
  exit 1
fi

# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"
# shellcheck source=lib-criteria-proof.sh
source "$(lib_path lib-criteria-proof.sh)" || exit 1
# shellcheck source=lib-measurements.sh
source "$(lib_path lib-measurements.sh)" || exit 1
# shellcheck source=lib-needs-person.sh
source "$(lib_path lib-needs-person.sh)" || exit 1

# Before the conductor call: an older conductor prints the whole body for a section it doesn't
# know (#4365).
if [ "${PR_BODY_SECTION:-}" = "proof" ]; then
  if ! proof=$(proof_from_contexts <<< "${PRIOR_CONTEXTS}"); then
    echo "pr-body.sh: PRIOR_CONTEXTS is not a JSON array" >&2
    exit 1
  fi
  [ -z "${proof}" ] || proof_section "${proof}"
  exit $?
fi
if [ "${PR_BODY_SECTION:-}" = "measurements" ]; then
  if ! planned=$(measurements_planned <<< "${PRIOR_CONTEXTS}") \
    || ! taken=$(measurements_taken <<< "${PRIOR_CONTEXTS}"); then
    echo "pr-body.sh: PRIOR_CONTEXTS is not a JSON array" >&2
    exit 1
  fi
  measurements_section "${planned}" "${taken}"
  exit $?
fi
if [ "${PR_BODY_SECTION:-}" = "needs_person" ]; then
  if ! entries=$(needs_person_from_contexts <<< "${PRIOR_CONTEXTS}"); then
    echo "pr-body.sh: PRIOR_CONTEXTS is not a JSON array" >&2
    exit 1
  fi
  needs_person_section "${entries}"
  exit $?
fi

# The commit being pushed (#4022): ## Verification flags it when verify tested an earlier one.
PR_BODY_HEAD="${PR_BODY_HEAD:-$(git rev-parse HEAD 2>/dev/null)}"
export PR_BODY_HEAD

# GitHub refuses a PR description over 65,536 characters; keep some room for what
# push-and-pr.sh appends.
PR_BODY_LIMIT=65000

# with_diagrams BODY — BODY with the ## Workflow diagrams section spliced in before
# `## Risks and open questions` (else at the end). BODY unchanged when there is no section.
with_diagrams() {
  local body="$1" section room
  room=$((PR_BODY_LIMIT - ${#body} - 2))
  [ "${room}" -gt 0 ] || { printf '%s\n' "${body}"; return 0; }
  section=$(PR_BODY_ROOM="${room}" lib_run "$(lib_path workflow-diagrams)") || section=""
  if [ -z "${section}" ]; then
    printf '%s\n' "${body}"
    return 0
  fi
  if grep -q '^## Risks and open questions$' <<< "${body}"; then
    local section_file
    section_file=$(mktemp "${TMPDIR:-/tmp}/pr-body-diagrams.XXXXXX") || {
      printf '%s\n' "${body}"
      return 0
    }
    printf '%s\n\n' "${section}" > "${section_file}"
    printf '%s\n' "${body}" | awk -v f="${section_file}" '
      !done && $0 == "## Risks and open questions" {
        while ((getline line < f) > 0) print line
        done = 1
      }
      { print }'
    rm -f "${section_file}"
  else
    printf '%s\n\n%s\n' "${body}" "${section}"
  fi
}

# with_proof BODY — BODY with the ## Proof of the criteria section. BODY unchanged when no step
# listed a proof, or when the section doesn't fit in the description.
with_proof() {
  local proof section=""
  if proof=$(proof_from_contexts <<< "${PRIOR_CONTEXTS}") && [ -n "${proof}" ]; then
    section=$(proof_section "${proof}") || section=""
  fi
  if [ -n "${section}" ] && [ $((${#1} + ${#section} + 4)) -gt "${PR_BODY_LIMIT}" ]; then
    echo "WARNING: pr-body.sh: the proof of the criteria doesn't fit in the description; left out" >&2
    section=""
  fi
  if [ -n "${section}" ]; then proof_splice "$1" "${section}"; else printf '%s\n' "$1"; fi
}

# with_measurements BODY — BODY with the ## Measurements section (#4522). BODY unchanged when the
# plan lists none and no step took one, or when the section doesn't fit in the description.
with_measurements() {
  local planned taken section=""
  if planned=$(measurements_planned <<< "${PRIOR_CONTEXTS}") \
    && taken=$(measurements_taken <<< "${PRIOR_CONTEXTS}"); then
    section=$(measurements_section "${planned}" "${taken}") || {
      echo "WARNING: pr-body.sh: the measurements section could not be built; left out" >&2
      section=""
    }
  else
    echo "WARNING: pr-body.sh: the planned or taken measurements could not be read; section left out" >&2
  fi
  if [ -n "${section}" ] && [ $((${#1} + ${#section} + 4)) -gt "${PR_BODY_LIMIT}" ]; then
    echo "WARNING: pr-body.sh: the measurements don't fit in the description; left out" >&2
    section=""
  fi
  if [ -n "${section}" ]; then measurements_splice "$1" "${section}"; else printf '%s\n' "$1"; fi
}

# with_needs_person BODY — BODY with the ## Needs a person section (#4785). BODY unchanged when no
# step returned an entry, or when the section doesn't fit in the description.
with_needs_person() {
  local entries section=""
  if entries=$(needs_person_from_contexts <<< "${PRIOR_CONTEXTS}"); then
    section=$(needs_person_section "${entries}") || section=""
  else
    echo "WARNING: pr-body.sh: what an agent says needs a person could not be read; section left out" >&2
  fi
  if [ -n "${section}" ] && [ $((${#1} + ${#section} + 4)) -gt "${PR_BODY_LIMIT}" ]; then
    echo "WARNING: pr-body.sh: what an agent says needs a person doesn't fit in the description; left out" >&2
    section=""
  fi
  if [ -n "${section}" ]; then
    measurements_splice "$1" "${section}" "${NEEDS_PERSON_HEADING}"
  else
    printf '%s\n' "$1"
  fi
}

if pipeline_conductor pipeline pr-body; then
  [ -z "${PC_ERR}" ] || printf '%s\n' "${PC_ERR}" >&2
  if [ -n "${PC_OUT}" ] && [ -z "${PR_BODY_SECTION:-}" ]; then
    PC_OUT=$(with_measurements "${PC_OUT}")
    PC_OUT=$(with_needs_person "${PC_OUT}")
    PC_OUT=$(with_proof "${PC_OUT}")
  fi
  if [ -n "${PC_OUT}" ] && [ -z "${PR_BODY_SECTION:-}" ] && [ -n "${PR_BODY_BASE:-}" ]; then
    with_diagrams "${PC_OUT}"
  elif [ -n "${PC_OUT}" ]; then
    printf '%s\n' "${PC_OUT}"
  fi
  exit 0
fi
if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
  echo "pr-body.sh: could not create a temp file" >&2
elif pipeline_conductor_unavailable; then
  echo "pr-body.sh: \`${PC_CMD_TEXT}\` has no \`pipeline pr-body\` (conductor older than 0.29.0); run ./install-cli.sh" >&2
  exit 1
elif [ -n "${PC_ERR}" ]; then
  printf '%s\n' "${PC_ERR}" >&2
fi
exit "${PC_RC:-1}"

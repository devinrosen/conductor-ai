#!/usr/bin/env bash
# update-pr-smokes.sh — put the cycle's workflow smokes (#3453), verify's record of the commit
# it tested (#4022) and the updated proof of the criteria (#4365) in the PR description.
#
# iterate-pr and quick-fix-pr run this after push, and verify-at-approval(-review) after a push
# of a device fix and, with ONLY_PR_HEAD, after a verify that passed with nothing to push (#4412).
# verify.sh ran the dry-run smokes for a .wf/.wft change
# in this cycle and recorded them in its structured output; pr-body.sh (PR_BODY_SECTION=smokes)
# renders them as the `## Smokes` section. This replaces that section in the PR body, or
# inserts it before `## Risks and open questions`, else before a trailing `Closes #N` line,
# else at the end. A verify entry with no smokes leaves it alone.
#
# It also refreshes `## Verification` (#4022): pr-body.sh (PR_BODY_SECTION=verification, with
# PR_BODY_HEAD the commit just pushed) renders it from the latest passing verify, naming the
# commit verify tested (`tested_sha`) and saying so when later commits followed it. Only a
# section that carries the `<!-- conductor:verified-sha … -->` record replaces the old one: a
# verify that recorded no commit, or a conductor that predates the section (older than 0.34.1),
# leaves `## Verification` as it was. The section replaces the old one, or goes before
# `## Smokes`, else where Smokes would go. After a quick check, and after CI at the approval
# (#4367), the section carries `<!-- conductor:quick-check … -->` instead, which no reader of the
# record counts. That one replaces the old section too, unless the body's record names the commit
# the section is for: verify passed that very commit, and prepare-merge skips checks by it.
#
# And it refreshes `## Proof of the criteria` (#4365) when an agent of this cycle returned an
# updated `proof` (it added, renamed or removed a listed test): pr-body.sh
# (PR_BODY_SECTION=proof) renders it, lib-criteria-proof.sh splices it. Without one, the list
# in the body stays as it is.
#
# And it adds what an agent of this cycle says needs a person (#4785) to the body's
# `## Needs a person`: pr-body.sh (PR_BODY_SECTION=needs_person) renders this cycle's entries,
# lib-needs-person.sh reads the body's from its marker, keeps them in their order and adds each new
# `what` once, and the section goes in with measurements_splice (before ## Measurements). With no
# new entry the section stays as it is. All sections go in with one `gh pr edit`.
#
# ONLY_PR_HEAD=true (#4412) is for a verify that passed with nothing to push: the body changes
# only when the rendered `## Verification` carries a full verify's record (a quick check's
# section doesn't count) whose commit is this checkout's HEAD and the PR's head on GitHub, and no
# tracked file has changes (verify's own rule for `tested_sha`). Otherwise the whole body stays
# as it is, smokes and proof too, and the step says why. It doesn't look at isCrossRepository:
# every reader of the record (verified-sha.sh --pr) refuses a fork's record already.
#
# Since #3708 the splice is `conductor pipeline pr-body --section <s> --replace-in`
# (conductor-core's pipeline::pr_body, conductor 0.29.0 or later; `--section verification`
# 0.34.1), given the section pr-body.sh rendered, so a repo override of pr-body.sh still
# decides the text. Every other line of the body is kept as it was.
#
# Env: PR_NUMBER, PRIOR_CONTEXTS, ONLY_PR_HEAD (true or 1 turns it on). Never fails the run: a
# gh error, or a conductor that can't splice, warns on stderr and exits 0 (the smokes and the
# record are in verify's step output either way); a splice that fails for one section still
# lets the other through.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)" || exit 1
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)" || exit 1
# shellcheck source=lib-criteria-proof.sh
source "$(lib_path lib-criteria-proof.sh)" || exit 1
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)" || exit 1
# shellcheck source=lib-measurements.sh
source "$(lib_path lib-measurements.sh)" || exit 1
# shellcheck source=lib-needs-person.sh
source "$(lib_path lib-needs-person.sh)" || exit 1

emit() {
  jq -cn --arg context "$1" '{markers: [], context: $context}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

# render SECTION — run pr-body.sh for PR_BODY_SECTION=SECTION; sets RENDERED and RENDER_RC,
# and warns on stderr when it fails.
render() {
  local err
  err=$(mktemp "${TMPDIR:-/tmp}/pr-smokes-err.XXXXXX")
  if RENDERED=$(PR_BODY_SECTION="$1" lib_run "$(lib_path pr-body)" 2>"${err}"); then
    RENDER_RC=0
  else
    RENDER_RC=$?
  fi
  if [ "${RENDER_RC}" -ne 0 ]; then
    echo "WARNING: pr-body.sh failed for the $1 section (exit ${RENDER_RC}): $(cat "${err}")" >&2
    RENDERED=""
  fi
  rm -f "${err}"
}

# The commit just pushed: the verification section flags it when verify tested an earlier one.
PR_BODY_HEAD="${PR_BODY_HEAD:-$(git rev-parse HEAD 2>/dev/null)}"
export PR_BODY_HEAD

render smokes
section="${RENDERED}"
smokes_rc="${RENDER_RC}"

# Only a section that carries the record replaces the old one (#4022). An older conductor
# prints the whole body for an unknown PR_BODY_SECTION, which has no such heading.
render verification
verification=""
quick=0
case "${RENDERED}" in
  "## Verification"*"<!-- conductor:verified-sha "*) verification="${RENDERED}" ;;
  "## Verification"*"<!-- conductor:quick-check "*) verification="${RENDERED}" quick=1 ;;
esac

# A repo's override of pr-body.sh may not know the section, and print something else for it.
render proof
proof=""
case "${RENDERED}" in
  "${PROOF_HEADING}"*"<!-- conductor:criteria-proof "*) proof="${RENDERED}" ;;
esac
warn_empty() { echo "WARNING: update-pr-smokes.sh: $1" >&2; echo "[]"; }
render needs_person
needs_new="[]"
case "${RENDERED}" in
  "${NEEDS_PERSON_HEADING}"*) needs_new=$(needs_person_from_body <<< "${RENDERED}") || needs_new=$(warn_empty "could not read the needs-person section pr-body.sh rendered; its entries are not added") ;;
esac

# only_pr_head — with ONLY_PR_HEAD, exit 0 with the reason unless the record is of exactly the
# PR's head on a clean tree (#4412).
only_pr_head() {
  local head tested pr_head dirty
  head=$(git rev-parse HEAD 2>/dev/null | tr 'A-F' 'a-f')
  if [ -z "${verification}" ] || [ "${quick}" -eq 1 ]; then
    emit "No verify record for HEAD; PR body unchanged."
    exit 0
  fi
  if [ -z "${head}" ]; then
    echo "WARNING: git can't read HEAD; not updating the PR body" >&2
    emit "Could not read HEAD; PR body unchanged."
    exit 0
  fi
  printf '%s\n' "${verification}" > "${section_file}"
  if ! tested=$(lib_run "$(lib_path verified-sha)" --body-file "${section_file}" --head "${head}"); then
    tested=$(jq -r '.verified_sha // ""' <<< "${tested}" 2>/dev/null)
    if [ -n "${tested}" ]; then
      emit "verify tested ${tested:0:7}, not HEAD ${head:0:7}; PR body unchanged."
    else
      emit "verify's record names no commit; PR body unchanged."
    fi
    exit 0
  fi
  dirty=$(git status --porcelain --untracked-files=no 2>/dev/null) || dirty="git status failed"
  if [ -n "${dirty}" ]; then
    emit "The tree has changes ($(dirty_files --untracked-files=no)); PR body unchanged."
    exit 0
  fi
  if [ -z "${pr}" ]; then
    echo "WARNING: no PR_NUMBER; not updating the PR body" >&2
    emit "No PR number; PR body not updated."
    exit 0
  fi
  if ! pr_head=$(gh_retry gh pr view "${pr}" --json headRefOid --jq .headRefOid); then
    echo "WARNING: could not read the head of PR #${pr}; not updating its body" >&2
    emit "Could not read the head of PR #${pr}; PR body unchanged."
    exit 0
  fi
  pr_head=$(printf '%s' "${pr_head}" | tr -d '[:space:]' | tr 'A-F' 'a-f')
  if [ "${pr_head}" != "${head}" ]; then
    emit "HEAD ${head:0:7} is not the head of PR #${pr} (${pr_head:0:7}); PR body unchanged."
    exit 0
  fi
}

pr="${PR_NUMBER:-}"
body_file=$(mktemp "${TMPDIR:-/tmp}/pr-smokes-body.XXXXXX")
section_file=$(mktemp "${TMPDIR:-/tmp}/pr-smokes-section.XXXXXX")
trap 'rm -f "${body_file}" "${section_file}"' EXIT

case "${ONLY_PR_HEAD:-}" in
  true | 1) only_pr_head ;;
esac

if [ -z "${section}" ] && [ -z "${verification}" ] && [ -z "${proof}" ] && [ "${needs_new}" = "[]" ]; then
  if [ "${smokes_rc}" -ne 0 ]; then
    emit "Could not render smokes; PR body not updated."
  else
    emit "No workflow smokes in this cycle; PR body unchanged."
  fi
  exit 0
fi

if [ -z "${pr}" ]; then
  echo "WARNING: no PR_NUMBER; not updating the PR body" >&2
  emit "No PR number; PR body not updated."
  exit 0
fi

if ! body=$(gh_retry gh pr view "${pr}" --json body --jq .body); then
  echo "WARNING: could not read the body of PR #${pr}; not updating it" >&2
  emit "Could not read PR #${pr}; PR body not updated."
  exit 0
fi

# verified-sha exits 0 when the body's record names the commit (#4367): verify passed it whole.
if [ "${quick}" -eq 1 ]; then
  printf '%s\n' "${body}" > "${body_file}"
  if [ -n "${PR_BODY_HEAD}" ] \
     && lib_run "$(lib_path verified-sha)" --body-file "${body_file}" --head "${PR_BODY_HEAD}" > /dev/null; then
    verification=""
    if [ -z "${section}" ] && [ "${needs_new}" = "[]" ]; then
      emit "The PR body already records that verify passed on ${PR_BODY_HEAD:0:7}; PR body unchanged."
      exit 0
    fi
  fi
fi

# splice SECTION TEXT WHAT — put TEXT in $new_body through `pipeline pr-body --replace-in`;
# warns and leaves $new_body alone when that fails.
new_body="${body}"
splice() {
  local why
  printf '%s\n' "${new_body}" > "${body_file}"
  printf '%s\n' "$2" > "${section_file}"
  if ! pipeline_conductor pipeline pr-body --section "$1" --replace-in "${body_file}" \
       --section-file "${section_file}"; then
    if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
      why="could not create a temp file"
    elif pipeline_conductor_unavailable; then
      why="\`${PC_CMD_TEXT}\` has no \`pipeline pr-body\` (conductor older than 0.29.0); run ./install-cli.sh"
    else
      why="\`${PC_CMD_TEXT} pipeline pr-body --section $1 --replace-in\` failed (exit ${PC_RC}): $(printf '%s' "${PC_ERR}" | tail -n 3)"
    fi
    echo "WARNING: could not put $3 in the body of PR #${pr}: ${why}" >&2
    return 1
  fi
  if [ -z "${PC_OUT}" ]; then
    echo "WARNING: could not put $3 in the body of PR #${pr}: \`${PC_CMD_TEXT} pipeline pr-body --replace-in\` printed an empty body${PC_ERR:+: $(printf '%s' "${PC_ERR}" | tail -n 3)}" >&2
    return 1
  fi
  [ -z "${PC_ERR}" ] || printf '%s\n' "${PC_ERR}" >&2
  new_body="${PC_OUT}"
}

# done_with HEADING — count a section as updated.
updated=()
done_with() { updated+=("$1"); }

if [ -n "${proof}" ]; then
  if with_proof=$(proof_splice "${new_body}" "${proof}") && [ -n "${with_proof}" ]; then
    new_body="${with_proof}"
    done_with "${PROOF_HEADING}"
  else
    echo "WARNING: could not put the proof of the criteria in the body of PR #${pr}" >&2
  fi
fi
# This cycle's entries added to the body's (#4785); an unreadable marker in the body is replaced.
if [ "${needs_new}" != "[]" ]; then
  needs_old=$(needs_person_from_body <<< "${body}") || needs_old=$(warn_empty "could not read the needs-person record in PR #${pr}'s body; replacing it")
  needs_all=$(needs_person_merge "${needs_old}" "${needs_new}")
  if [ "${needs_all}" = "${needs_old}" ]; then
    needs_same=1
  elif with_needs=$(measurements_splice "${new_body}" "$(needs_person_section "${needs_all}")" "${NEEDS_PERSON_HEADING}"); then
    new_body="${with_needs}"
    done_with "${NEEDS_PERSON_HEADING}"
  else echo "WARNING: update-pr-smokes.sh: could not put the needs-person section into the PR body" >&2; fi
fi
if [ -n "${verification}" ] && splice verification "${verification}" "the verification record"; then
  done_with "## Verification"
fi
if [ -n "${section}" ] && splice smokes "${section}" "the smokes"; then
  done_with "## Smokes"
fi
if [ "${#updated[@]}" -eq 0 ]; then
  [ -z "${needs_same:-}" ] || { emit "PR #${pr}'s body already lists what needs a person; PR body unchanged."; exit 0; }
  emit "Could not update PR #${pr}; PR body not updated."
  exit 0
fi

printf '%s\n' "${new_body}" > "${body_file}"
if ! check_text_before_post "" "${body_file}"; then
  echo "WARNING: did not update the body of PR #${pr}: it names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md" >&2
  emit "PR #${pr}'s body names a private registered repo (${CHECK_TEXT_MATCHES}); PR body not updated."
elif gh_retry gh pr edit "${pr}" --body-file "${body_file}" >/dev/null; then
  names="${updated[0]}" last=$((${#updated[@]} - 1))
  for ((i = 1; i < last; i++)); do names="${names}, ${updated[i]}"; done
  [ "${last}" -eq 0 ] || names="${names} and ${updated[last]}"
  emit "Updated the ${names} section$([ "${last}" -eq 0 ] || echo s) of PR #${pr}."
else
  echo "WARNING: could not update the body of PR #${pr}" >&2
  emit "Could not update PR #${pr}; PR body not updated."
fi
exit 0

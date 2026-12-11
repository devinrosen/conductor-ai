#!/usr/bin/env bash
# update-pr-smokes.sh — put the cycle's workflow smokes in the PR description (#3453).
#
# iterate-pr and quick-fix-pr run this after push. verify.sh ran the dry-run smokes for a .wf/.wft change
# in this cycle and recorded them in its structured output; pr-body.sh (PR_BODY_SECTION=smokes)
# renders them as the `## Smokes` section. This replaces that section in the PR body, or
# inserts it before `## Risks and open questions`, else before a trailing `Closes #N` line,
# else at the end. A verify entry with no smokes leaves the body alone.
#
# Since #3708 the splice is `conductor pipeline pr-body --section smokes --replace-in`
# (conductor-core's pipeline::pr_body::replace_smokes_section, conductor 0.29.0 or later),
# given the section pr-body.sh rendered, so a repo override of pr-body.sh still decides the
# text. Every other line of the body is kept as it was.
#
# Env: PR_NUMBER, PRIOR_CONTEXTS. Never fails the run: a gh error, or a conductor that can't
# splice, warns on stderr and exits 0 (the smokes are in verify's step output either way).
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)" || exit 1
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)" || exit 1

emit() {
  jq -cn --arg context "$1" '{markers: [], context: $context}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

render_err=$(mktemp "${TMPDIR:-/tmp}/pr-smokes-err.XXXXXX")
if section=$(PR_BODY_SECTION=smokes "$(lib_path pr-body.sh)" 2>"${render_err}"); then
  render_rc=0
else
  render_rc=$?
fi
if [ "${render_rc}" -ne 0 ]; then
  echo "WARNING: pr-body.sh failed (exit ${render_rc}): $(cat "${render_err}")" >&2
  rm -f "${render_err}"
  emit "Could not render smokes; PR body not updated."
  exit 0
fi
rm -f "${render_err}"
if [ -z "${section}" ]; then
  emit "No workflow smokes in this cycle; PR body unchanged."
  exit 0
fi

pr="${PR_NUMBER:-}"
if [ -z "${pr}" ] || [ "${pr#\{\{}" != "${pr}" ]; then
  echo "WARNING: no PR_NUMBER; not updating the PR body" >&2
  emit "No PR number; PR body not updated."
  exit 0
fi

if ! body=$(gh_retry gh pr view "${pr}" --json body --jq .body); then
  echo "WARNING: could not read the body of PR #${pr}; not updating it" >&2
  emit "Could not read PR #${pr}; PR body not updated."
  exit 0
fi

body_file=$(mktemp "${TMPDIR:-/tmp}/pr-smokes-body.XXXXXX")
section_file=$(mktemp "${TMPDIR:-/tmp}/pr-smokes-section.XXXXXX")
trap 'rm -f "${body_file}" "${section_file}"' EXIT
printf '%s\n' "${body}" > "${body_file}"
printf '%s\n' "${section}" > "${section_file}"
if ! pipeline_conductor pipeline pr-body --section smokes --replace-in "${body_file}" \
     --section-file "${section_file}"; then
  if [ "${PC_TMPFAIL:-0}" -eq 1 ]; then
    why="could not create a temp file"
  elif pipeline_conductor_unavailable; then
    why="\`${PC_CMD_TEXT}\` has no \`pipeline pr-body\` (conductor older than 0.29.0); run ./install-cli.sh"
  else
    why="\`${PC_CMD_TEXT} pipeline pr-body --replace-in\` failed (exit ${PC_RC}): $(printf '%s' "${PC_ERR}" | tail -n 3)"
  fi
  echo "WARNING: could not put the smokes in the body of PR #${pr}: ${why}" >&2
  emit "Could not update PR #${pr}; PR body not updated."
  exit 0
fi
if [ -z "${PC_OUT}" ]; then
  echo "WARNING: could not put the smokes in the body of PR #${pr}: \`${PC_CMD_TEXT} pipeline pr-body --replace-in\` printed an empty body${PC_ERR:+: $(printf '%s' "${PC_ERR}" | tail -n 3)}" >&2
  emit "Could not update PR #${pr}; PR body not updated."
  exit 0
fi
[ -z "${PC_ERR}" ] || printf '%s\n' "${PC_ERR}" >&2
new_body="${PC_OUT}"

printf '%s\n' "${new_body}" > "${body_file}"
if gh_retry gh pr edit "${pr}" --body-file "${body_file}" >/dev/null; then
  emit "Updated the ## Smokes section of PR #${pr}."
else
  echo "WARNING: could not update the body of PR #${pr}" >&2
  emit "Could not update PR #${pr}; PR body not updated."
fi
exit 0

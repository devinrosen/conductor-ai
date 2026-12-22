#!/usr/bin/env bash
# workflow-diagrams.sh — print the PR description's `## Workflow diagrams` section (#4283):
# a Mermaid diagram of each workflow (.conductor/workflows/*.wf) and workflow template
# (conductor-core/templates/*.wft) the PR changes, so a reviewer sees a moved branch, a new
# loop or a step outside a `parallel` block without reading the .wf diff. pr-body.sh calls it
# for the whole body and splices the section in before `## Risks and open questions`.
#
# Input (environment):
#   PR_BODY_BASE  the ref the PR is compared with, such as origin/main (push-and-pr.sh sets
#                 it). Unset or empty: nothing is printed.
#   PR_BODY_ROOM  optional: how many characters the rest of the body leaves free under
#                 GitHub's limit. The section's cap is lowered to fit it.
#   WORKFLOW_DIAGRAM_CONDUCTOR  optional: the command that draws (word-split), for the
#                 fixture tests. Unset, `conductor` draws, through lib-pipeline-conductor.sh.
#
# The section has, per file changed since the merge base with PR_BODY_BASE, in path order:
#   changed  a collapsed <details> with the base's diagram and this PR's, each in a
#            ```mermaid block GitHub renders; one diagram when they are the same
#   added    a collapsed <details> with this PR's diagram
#   deleted  a line saying the PR deletes it
# The PR's side is validated, so its steps with errors are marked. The base's side is drawn
# with --no-validate: checked against this PR's agents and scripts it would show false errors.
# A rename is a delete and an add. A template whose body doesn't parse is listed as
# `template, not drawn`; a .wf that doesn't draw is listed with the first line of the error.
#
# Cap: at most 5 diagrams and 60,000 characters (or PR_BODY_ROOM, when lower). The files past
# the cap are listed by name with the command that draws them.
#
# Prints nothing, and exits 0, when:
#   - `[pr_body] workflow_diagrams = false` in the working tree's .conductor/pipeline.toml
#   - PR_BODY_BASE is unset, or has no merge base with HEAD
#   - no workflow or template changed
#   - the conductor has no `workflow diagram` (older than 0.41.0): one note on stderr
# It never fails the caller: every exit is 0.
# Bash 3.2 compatible.
set -uo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-pipeline-conductor.sh
source "$(lib_path lib-pipeline-conductor.sh)"

MAX_DIAGRAMS=5
MAX_CHARS=60000

base="${PR_BODY_BASE:-}"
[ -n "${base}" ] || exit 0

top=$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
cd "${top}" || exit 0

# diagrams_off — `[pr_body] workflow_diagrams = false` in the working tree's pipeline.toml.
diagrams_off() {
  [ -f .conductor/pipeline.toml ] || return 1
  local value
  value=$(awk '
    { line = $0; sub(/\r$/, "", line); sub(/^[ \t]+/, "", line) }
    line ~ /^\[/ { in_t = (line ~ /^\[[ \t]*pr_body[ \t]*\][ \t]*(#.*)?$/); next }
    in_t && line ~ /^workflow_diagrams[ \t]*=/ {
      sub(/^workflow_diagrams[ \t]*=[ \t]*/, "", line); sub(/[ \t]*(#.*)?$/, "", line)
      print line; exit
    }' .conductor/pipeline.toml 2>/dev/null)
  [ "${value}" = "false" ]
}
diagrams_off && exit 0

merge_base=$(git merge-base "${base}" HEAD 2>/dev/null) || exit 0
[ -n "${merge_base}" ] || exit 0

changes=$(git diff --no-renames --name-status "${merge_base}" HEAD -- \
  '.conductor/workflows/*.wf' 'conductor-core/templates/*.wft' 2>/dev/null) || exit 0
[ -n "${changes}" ] || exit 0

work=$(mktemp -d "${TMPDIR:-/tmp}/workflow-diagrams.XXXXXX") || exit 0
trap 'rm -rf "${work}"' EXIT

# draw ARGS... — run `<conductor> workflow diagram ARGS...`; DRAWN holds the diagram on
# success, DRAW_ERR the first line of the error on failure. Exits the script (printing
# nothing) when the conductor has no `workflow diagram`.
draw() {
  DRAWN=""
  DRAW_ERR=""
  if [ -n "${WORKFLOW_DIAGRAM_CONDUCTOR:-}" ]; then
    VERIFY_CONFIG_CONDUCTOR="${WORKFLOW_DIAGRAM_CONDUCTOR}" pipeline_conductor workflow diagram "$@"
  else
    pipeline_conductor workflow diagram "$@"
  fi
  local rc=$?
  if [ "${rc}" -eq 0 ]; then
    DRAWN="${PC_OUT}"
    return 0
  fi
  if [ "${PC_TMPFAIL:-0}" -ne 1 ] && pipeline_conductor_unavailable; then
    echo "workflow-diagrams.sh: \`${PC_CMD_TEXT}\` has no \`workflow diagram\` (conductor older than 0.41.0); leaving the Workflow diagrams section out" >&2
    exit 0
  fi
  DRAW_ERR=$(printf '%s\n' "${PC_ERR}" | sed -n '/[^[:space:]]/{p;q;}')
  [ -n "${DRAW_ERR}" ] || DRAW_ERR="exit ${PC_RC:-1}"
  return 1
}

# mermaid_block TEXT — TEXT in a ```mermaid fence.
mermaid_block() {
  printf '```mermaid\n%s\n```\n' "$1"
}

# draw_command PATH — the command that draws PATH.
draw_command() {
  case "$1" in
    *.wft) printf 'conductor workflow diagram --template-file %s' "$1" ;;
    *) printf 'conductor workflow diagram --file %s' "$1" ;;
  esac
}

cap=${MAX_CHARS}
case "${PR_BODY_ROOM:-}" in
  '' | *[!0-9]*) ;;
  *) [ "${PR_BODY_ROOM}" -lt "${cap}" ] && cap=${PR_BODY_ROOM} ;;
esac

lines=""     # deleted, not drawn and could-not-draw lines
blocks=""    # the <details> blocks
size=0       # characters in blocks
drawn=0      # diagrams shown
rest=""      # files past the cap
capped=0
n=0
while IFS=$'\t' read -r status path; do
  [ -n "${path}" ] || continue
  # Only files directly in the directory: the pathspec's `*` also crosses `/`.
  case "${path}" in
    .conductor/workflows/*/* | conductor-core/templates/*/*) continue ;;
  esac
  kind=workflow
  flag=--file
  case "${path}" in
    *.wft) kind=template flag=--template-file ;;
  esac

  if [ "${status}" = "D" ]; then
    lines="${lines}- \`${path}\`: deleted by this PR."$'\n'
    continue
  fi

  if [ "${capped}" -eq 1 ]; then
    rest="${rest}- \`${path}\`: \`$(draw_command "${path}")\`"$'\n'
    continue
  fi

  if ! draw "${flag}" "${path}"; then
    if [ "${kind}" = template ]; then
      lines="${lines}- \`${path}\`: template, not drawn."$'\n'
    else
      lines="${lines}- \`${path}\`: could not draw: ${DRAW_ERR}"$'\n'
    fi
    continue
  fi
  head_diagram="${DRAWN}"

  base_diagram=""
  base_note=""
  label=added
  if [ "${status}" = "M" ]; then
    label=changed
    n=$((n + 1))
    base_file="${work}/${n}/$(basename "${path}")"
    mkdir -p "${work}/${n}"
    if git show "${merge_base}:${path}" > "${base_file}" 2>/dev/null \
      && draw "${flag}" "${base_file}" --no-validate; then
      base_diagram="${DRAWN}"
    else
      base_note="The base's diagram could not be drawn."
    fi
  fi

  block="<details><summary><code>${path}</code> (${label})</summary>"$'\n\n'
  if [ "${label}" = changed ] && [ -n "${base_diagram}" ] && [ "${base_diagram}" = "${head_diagram}" ]; then
    block="${block}The diagram is unchanged."$'\n\n'"$(mermaid_block "${head_diagram}")"$'\n'
  elif [ "${label}" = changed ] && [ -n "${base_diagram}" ]; then
    block="${block}**Base (\`${base}\`)**"$'\n\n'"$(mermaid_block "${base_diagram}")"$'\n\n'
    block="${block}**This PR**"$'\n\n'"$(mermaid_block "${head_diagram}")"$'\n'
  else
    [ -z "${base_note}" ] || block="${block}${base_note}"$'\n\n'
    block="${block}$(mermaid_block "${head_diagram}")"$'\n'
  fi
  block="${block}"$'\n'"</details>"$'\n\n'

  if [ "${drawn}" -ge "${MAX_DIAGRAMS}" ] || [ $((size + ${#block})) -gt "${cap}" ]; then
    capped=1
    rest="${rest}- \`${path}\`: \`$(draw_command "${path}")\`"$'\n'
    continue
  fi
  blocks="${blocks}${block}"
  size=$((size + ${#block}))
  drawn=$((drawn + 1))
done <<< "$(printf '%s\n' "${changes}" | sort -k2)"

[ -n "${blocks}${lines}${rest}" ] || exit 0

printf '## Workflow diagrams\n\n'
printf 'The workflows and templates this PR changes, drawn by `conductor workflow diagram`.\n\n'
[ -z "${blocks}" ] || printf '%s' "${blocks}"
[ -z "${lines}" ] || printf '%s\n' "${lines}"
if [ -n "${rest}" ]; then
  printf 'Not drawn here (size cap):\n\n%s' "${rest}"
fi
exit 0

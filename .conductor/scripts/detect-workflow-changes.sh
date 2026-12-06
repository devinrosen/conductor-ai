#!/usr/bin/env bash
set -euo pipefail

# BASE_BRANCH, SCOPE and SINCE are injected by the workflow. BASE_BRANCH comes
# from the resolve-pr-base step; there is no silent fallback to a guessed base
# (#2736). An incremental review decides from the commits since the last review.
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-diff-range.sh
source "$(lib_path lib-diff-range.sh)"
resolve_diff_range

# -z gives NUL-separated, unquoted names.
# Command substitution would drop the NULs, so go through a temp file.
diff_tmp=$(mktemp)
trap 'rm -f "$diff_tmp"' EXIT
changed_files_to "$diff_tmp"

# Filter for pipeline files: workflows, scripts, schemas, agent and prompt
# briefs, and the workflow templates directory .conductor/verify.toml names (#3569).
# A config error counts as a pipeline change, so validate-workflows runs and reports it.
# So do .conductor/verify.toml and .conductor/pipeline.toml themselves (#3578): a valid
# but wrong verify.toml (a misspelled conductor command, a missing templates path)
# changes how validate and the smokes run, and a pin change swaps every base file.
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)"
config_error=""
vc_load || config_error="$VC_ERROR"
workflow_files=()
while IFS= read -r -d '' file; do
  [[ -z "$file" ]] && continue
  case "$file" in
    .conductor/workflows/*|.conductor/scripts/*|.conductor/schemas/*|.conductor/agents/*|.conductor/prompts/*|.conductor/verify.toml|.conductor/pipeline.toml)
      workflow_files+=("$file")
      ;;
    *)
      if [ -n "${VC_TEMPLATES:-}" ]; then
        case "$file" in "${VC_TEMPLATES}"/*) workflow_files+=("$file") ;; esac
      fi
      ;;
  esac
done < "$diff_tmp"

count=${#workflow_files[@]}

# jq escapes every character in the file names; a hand-built JSON string would
# be invalid for names with quotes or backslashes and the engine would drop the
# markers without any error.
emit() {
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --argjson markers "$1" --arg ctx "$2" '{markers: $markers, context: $ctx}'
  echo "<<<END_FLOW_OUTPUT>>>"
}

if [ -n "$config_error" ]; then
  emit '["has_workflow_changes"]' "The verify config is invalid, so the pipeline files can't be classified: ${config_error}"
elif [ "$count" -gt 0 ]; then
  file_list=$(IFS=", "; echo "${workflow_files[*]}")
  emit '["has_workflow_changes"]' "Found ${count} workflow/pipeline file(s) in ${DIFF_DESC}: ${file_list}"
else
  emit '[]' "No workflow/pipeline files in ${DIFF_DESC}"
fi

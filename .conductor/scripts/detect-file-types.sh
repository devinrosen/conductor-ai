#!/usr/bin/env bash
set -euo pipefail

# BASE_BRANCH, SCOPE and SINCE are injected by the workflow. BASE_BRANCH comes
# from the resolve-pr-base step; there is no silent fallback to a guessed base
# (#2736). An incremental review decides from the commits since the last review,
# unless the repo's .conductor/verify.toml sets `detect_diff = "full"` in [review].
#
# The [review] table also sets which files count as code (#3628): `code_extensions`
# (without the dot) replaces the default rs ts tsx js css, and `code_names` (exact base
# names) replaces the default Cargo.toml Cargo.lock. A config error fails open: both
# markers, from the full diff, so the reviewers run and the context names the error.
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-diff-range.sh
source "$(lib_path lib-diff-range.sh)"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)"
config_error=""
vc_load || config_error="$VC_ERROR"
if [ -n "$config_error" ] || [ "${VC_REVIEW_DETECT_DIFF:-scope}" = full ]; then
  SCOPE=full
  SINCE=""
fi
resolve_diff_range

code_extensions=$'rs\nts\ntsx\njs\ncss'
# The default names match the root files only, as before #3628; configured names match
# the base name in any directory.
code_names=$'Cargo.toml\nCargo.lock'
names_match_base=0
if [ -z "$config_error" ]; then
  if [ "${VC_REVIEW_CODE_EXTENSIONS_SET:-0}" -eq 1 ]; then
    code_extensions="$VC_REVIEW_CODE_EXTENSIONS"
  fi
  if [ "${VC_REVIEW_CODE_NAMES_SET:-0}" -eq 1 ]; then
    code_names="$VC_REVIEW_CODE_NAMES"
    names_match_base=1
  fi
fi

# is_code_name FILE — FILE is one of code_names, or ends in `.<ext>` for an ext in
# code_extensions (case-sensitive). Newline lists keep it bash 3.2 safe.
is_code_name() {
  local name="$1" item
  [ "$names_match_base" -eq 1 ] && name="${1##*/}"
  while IFS= read -r item; do
    [ -n "$item" ] || continue
    [ "$name" = "$item" ] && return 0
  done <<< "$code_names"
  while IFS= read -r item; do
    [ -n "$item" ] || continue
    [[ "$1" == *".$item" ]] && return 0
  done <<< "$code_extensions"
  return 1
}

# -z gives NUL-separated, unquoted names.
# Command substitution would drop the NULs, so go through a temp file.
diff_tmp=$(mktemp)
trap 'rm -f "$diff_tmp"' EXIT
changed_files_to "$diff_tmp"

# Filter for code files, excluding .conductor/, docs/, .github/, and root-level *.md.
# Shell scripts anywhere outside docs/ and every file under .githooks/ (hooks have
# no extension) count as code, so the security, error-handling and test-coverage
# reviewers cover them. docs/examples/hooks/*.sh is documentation and stays
# excluded (#3354).
# CI files (.github/workflows/*.yml|yaml, .github/actions/*/action.yml|yaml) are
# not code, but they get a security review (#3335).
#
# Markers:
#   has_code_changes      any code file: turns on all the code reviewers
#   has_security_changes  any code file or CI file: turns on the security reviewer
#                         (the workflow DSL has no OR, so it needs its own marker)
code_files=()
ci_files=()
while IFS= read -r -d '' file; do
  [[ -z "$file" ]] && continue

  # Shell scripts (pipeline, release, root) and git hooks run gh and git, so they
  # count as code. In [[ == ]] the * matches "/", so nested paths are covered.
  if [[ "$file" == *.sh && "$file" != docs/* ]] || [[ "$file" == .githooks/* ]]; then
    code_files+=("$file")
    continue
  fi

  # CI workflows and composite actions run with the repo token
  case "$file" in
    .github/workflows/*.yml|.github/workflows/*.yaml|.github/actions/*/action.yml|.github/actions/*/action.yaml)
      ci_files+=("$file")
      continue
      ;;
  esac

  # Exclude specific directories and root-level .md files
  [[ "$file" == .conductor/* ]] && continue
  [[ "$file" == docs/* ]] && continue
  [[ "$file" == .github/* ]] && continue
  [[ "$file" == *.md && "$file" != */* ]] && continue

  # Include only code file extensions and names (configurable, see above)
  if is_code_name "$file"; then
    code_files+=("$file")
  fi
done < "$diff_tmp"

count=${#code_files[@]}
ci_count=${#ci_files[@]}

# jq escapes every character in the file names; a hand-built JSON string would
# be invalid for names with quotes or backslashes and the engine would drop the
# markers without any error.
emit() {
  echo "<<<FLOW_OUTPUT>>>"
  jq -cn --argjson markers "$1" --arg ctx "$2" '{markers: $markers, context: $ctx}'
  echo "<<<END_FLOW_OUTPUT>>>"
}

if [ -n "$config_error" ]; then
  emit '["has_code_changes","has_security_changes"]' "The verify config is invalid, so the code files can't be classified; running the code reviewers on ${DIFF_DESC}: ${config_error}"
elif [ "$count" -gt 0 ]; then
  file_list=$(IFS=", "; echo "${code_files[*]}")
  ctx="Found ${count} code file(s) in ${DIFF_DESC}: ${file_list}"
  if [ "$ci_count" -gt 0 ]; then
    ci_list=$(IFS=", "; echo "${ci_files[*]}")
    ctx="${ctx}; ${ci_count} CI file(s): ${ci_list}"
  fi
  emit '["has_code_changes","has_security_changes"]' "$ctx"
elif [ "$ci_count" -gt 0 ]; then
  ci_list=$(IFS=", "; echo "${ci_files[*]}")
  emit '["has_security_changes"]' "No code files in ${DIFF_DESC}; found ${ci_count} CI file(s): ${ci_list}"
else
  emit '[]' "No code or CI files in ${DIFF_DESC}"
fi

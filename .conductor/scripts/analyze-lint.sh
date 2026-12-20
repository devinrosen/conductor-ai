#!/usr/bin/env bash
# Lint checks for a changed workspace: clippy (per changed crate, or the whole workspace
# when no crate changed), fmt, and `workflow validate` of each changed .wf file. The
# crates, the conductor command and any pre-build (a frontend build, say) come
# from .conductor/verify.toml (lib-verify-config.sh, #3569); a config error emits
# has_lint_errors. A changed file under a [path_crates] path adds the crates it lists to
# the per-crate clippy runs (#3607).
#
# Command mode (#3625): when verify.toml has a [commands] table, no cargo runs. Each
# `lint` command runs with bash -c from the repo root as check `lint: <command>` (cut to
# 60 characters), a failure reporting the full command; .wf validation is unchanged.
#
# LINT_COMPILE_ERRORS=defer (verify.wf's call, #4113): clippy also fails on code that
# doesn't compile, which is fix-verify's job, not the lint agent's. When clippy fails and
# `cargo check` of the same packages fails too, no has_lint_errors is emitted for any
# check, and verify's own checks report the errors. Unset, every failure is a lint error.
set -uo pipefail
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-verify-config.sh
source "$(lib_path lib-verify-config.sh)" || exit 1

emit_config_error() {
  local out
  out=$(jq -cn --arg ctx "Lint can't run, the verify config is invalid: $1" '{markers: ["has_lint_errors"], context: $ctx}') \
    || out="{\"markers\": [\"has_lint_errors\"], \"context\": \"verify config invalid\"}"
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$out"
  exit 0
}
if ! vc_load || ! vc_resolve_crates; then
  emit_config_error "$VC_ERROR"
fi

FAILED_CHECKS=()
FAILURE_DETAILS=""

# Each check's output goes to a log here; failing checks report the exact
# command and an error excerpt in the step context, so lint-fix-impl reruns the
# same command instead of a broader one that may pass (per-crate clippy without
# features can fail where workspace clippy, with unified features, does not).
LOG_DIR=$(mktemp -d)
trap 'rm -rf "$LOG_DIR"' EXIT

# run_check <name> <command...>
# Runs the command, echoes its output, and on failure records <name>, the
# command (CHECK_DISPLAY overrides how it is shown) and the first error lines.
run_check() {
  local name=$1
  shift
  local log
  log="$LOG_DIR/$(printf '%s' "$name" | tr -c 'A-Za-z0-9_.-' '_').log"
  "$@" >"$log" 2>&1
  local status=$?
  cat "$log"
  if [ "$status" -ne 0 ]; then
    FAILED_CHECKS+=("$name")
    local excerpt
    excerpt=$(grep -E -A 8 '^(error|warning)(\[[A-Z0-9]+\])?:' "$log" | head -60)
    [ -n "$excerpt" ] || excerpt=$(head -40 "$log")
    # rustfmt colours its diff even when writing to a file
    excerpt=$(printf '%s\n' "$excerpt" | perl -pe 's/\e\[[0-9;]*m|\e\(B//g')
    FAILURE_DETAILS+="### ${name}"$'\n'"Command: ${CHECK_DISPLAY:-$*}"$'\n'"${excerpt}"$'\n\n'
  fi
}

# run_clippy <name> <package selection...>
# A clippy check; in defer mode a failure is then classified with cargo check, which
# runs no clippy lints. --no-deps is cargo-clippy's own flag, so check doesn't get it.
DOES_NOT_COMPILE=()
run_clippy() {
  local name=$1
  shift
  local failed=${#FAILED_CHECKS[@]}
  run_check "$name" cargo clippy "$@" ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"} -- -D warnings
  [ "${LINT_COMPILE_ERRORS:-}" = "defer" ] && [ ${#FAILED_CHECKS[@]} -gt "$failed" ] || return 0
  local arg args=()
  for arg in ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"}; do
    [ "$arg" = "--no-deps" ] || args+=("$arg")
  done
  cargo check "$@" ${args[@]+"${args[@]}"} || DOES_NOT_COMPILE+=("$name")
}

# If FEATURE_BASE_BRANCH is set (passed by the workflow), diff against the
# merge-base with that branch so committed changes within the worktree are
# included. Falling back to HEAD only sees uncommitted edits, which means
# scope shrinks the moment the worktree commits — see issue #2777.
BASE="${FEATURE_BASE_BRANCH:-}"
if [ -n "$BASE" ]; then
  DIFF_TARGET=$(git merge-base HEAD "origin/$BASE" 2>/dev/null \
              || git merge-base HEAD "$BASE" 2>/dev/null \
              || echo HEAD)
else
  DIFF_TARGET=HEAD
fi

if vc_command_mode; then
  # Command mode (#3625): the configured lint commands replace clippy and fmt.
  if [ -z "$VC_CMD_LINT" ]; then
    echo "No [commands] lint commands configured; only workflow validation runs"
  fi
  while IFS=$'\t' read -r name cmd; do
    [ -n "$name" ] || continue
    CHECK_DISPLAY="$cmd" run_check "$name" bash -c "$cmd" < /dev/null
  done < <(vc_cmd_checks lint)
else
  # Run the configured pre-build if its output is missing (a crate may need
  # generated files to compile).
  vc_run_prebuild

  # Detect which workspace crates have changed files (against DIFF_TARGET above).
  CHANGED_CRATES=""
  CHANGED_FILES=$(git diff --name-only "$DIFF_TARGET")
  while IFS= read -r changed_file; do
    [ -n "$changed_file" ] || continue
    crate_of=$(vc_crate_of "$changed_file")
    [ -n "$crate_of" ] && CHANGED_CRATES="${CHANGED_CRATES}${crate_of}"$'\n'
  done <<< "$CHANGED_FILES"
  # [path_crates] (#3607): when clippy is already scoped by crate, a changed file under a
  # mapped path adds the listed crates. With no crate changed the workspace fallback below
  # already covers every crate, so the table never narrows the lint scope.
  if [ -n "$CHANGED_CRATES" ] && [ -n "$VC_PATH_CRATES" ]; then
    while IFS= read -r changed_file; do
      [ -n "$changed_file" ] || continue
      mapped=$(vc_path_crates_of "$changed_file")
      [ -n "$mapped" ] && CHANGED_CRATES="${CHANGED_CRATES}"$'\n'"${mapped}"
    done <<< "$CHANGED_FILES"
  fi
  CHANGED_CRATES=$(printf '%s' "$CHANGED_CRATES" | sed '/^$/d' | sort -u)

  if [ -z "$CHANGED_CRATES" ]; then
    # No crate-level changes detected — fall back to full workspace (matches CI)
    excludes=()
    while IFS= read -r crate; do
      [ -n "$crate" ] || continue
      if vc_prebuild_missing "$crate"; then
        echo "Warning: ${VC_PREBUILD_CREATES} not built, excluding $crate from clippy"
        excludes+=(--exclude "$crate")
      fi
    done <<< "$VC_PREBUILD_CRATES"
    run_clippy "clippy:workspace" --workspace --all-targets ${excludes[@]+"${excludes[@]}"}
  else
    # Scope clippy to changed crates only
    for crate in $CHANGED_CRATES; do
      if vc_prebuild_missing "$crate"; then
        echo "Warning: ${VC_PREBUILD_CREATES} not built, skipping $crate clippy"
        continue
      fi
      run_clippy "clippy:$crate" -p "$crate" --all-targets
    done
  fi
  run_check "fmt" cargo fmt --all --check
fi

# Validate changed or new .wf files.
#
# Static validate opens the database read-only and never migrates it (#3470), so
# the installed binary and the repo's configured conductor command (conductor-ai's
# `cargo run` build) can both run against the real home. A real database whose schema is newer than the binary makes
# validate fail with a schema error (not a validation error), shown in the check output.
validate_wf() {
  if conductor workflow validate "$1" --path .; then
    return 0
  fi
  # Fall back to the configured command when it differs from the installed one.
  [ "${VC_CONDUCTOR[*]}" != "conductor" ] || return 1
  "${VC_CONDUCTOR[@]}" workflow validate "$1" --path .
}
for f in $(git diff --name-only "$DIFF_TARGET" -- '*.wf') $(git ls-files --others --exclude-standard -- '*.wf'); do
  [ -f "$f" ] || continue
  name=$(basename "$f" .wf)
  CHECK_DISPLAY="conductor workflow validate $name --path ." run_check "wf:$name" validate_wf "$name"
done

if [ ${#DOES_NOT_COMPILE[@]} -gt 0 ]; then
  JOINED=$(IFS=','; echo "${DOES_NOT_COMPILE[*]}")
  printf '<<<FLOW_OUTPUT>>>\n{"markers": [], "context": "The code does not compile (%s); left to the verify step"}\n<<<END_FLOW_OUTPUT>>>\n' "$JOINED"
elif [ ${#FAILED_CHECKS[@]} -gt 0 ]; then
  JOINED=$(IFS=','; echo "${FAILED_CHECKS[*]}")
  CONTEXT="Failing checks: ${JOINED}. Rerun each failing check with the exact command below; a broader command (e.g. workspace clippy) can pass where it fails."$'\n\n'"${FAILURE_DETAILS}"
  # jq escapes the excerpts. If it is missing or fails, still emit the
  # marker (with the check names only) so lint failures never pass silently.
  if ! OUTPUT=$(jq -cn --arg ctx "$CONTEXT" '{markers: ["has_lint_errors"], context: $ctx}'); then
    echo "Warning: jq failed; reporting failing check names without details" >&2
    OUTPUT="{\"markers\": [\"has_lint_errors\"], \"context\": \"Failing checks: ${JOINED}\"}"
  fi
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$OUTPUT"
elif vc_command_mode && [ -z "$VC_CMD_LINT" ]; then
  cat <<'OUT'
<<<FLOW_OUTPUT>>>
{"markers": [], "context": "No lint commands are set in verify.toml [commands]; workflow validation passed"}
<<<END_FLOW_OUTPUT>>>
OUT
else
  cat <<'OUT'
<<<FLOW_OUTPUT>>>
{"markers": [], "context": "All lint checks passed"}
<<<END_FLOW_OUTPUT>>>
OUT
fi

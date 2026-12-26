#!/usr/bin/env bash
# Whether a failure was a full disk (#4449), not the change's own.
# Source this file after lib-path.sh: source "$(lib_path lib-disk-full.sh)"
#
# disk_full_in TEXT...
#   0 when any TEXT says a write failed because the disk was full: `No space left on device`
#   or `os error 28` (ENOSPC, as Rust reports it), in any case. 1 otherwise. Such a failure has
#   nothing for a fix agent to fix: a person frees space and resumes the run.
#
# DISK_FULL_EXIT
#   The exit code of `conductor pipeline verify`, `acceptance-checks` and `quick-check` when a
#   check failed on a full disk (EX_TEMPFAIL): no result was printed, and nothing was recorded.

# shellcheck disable=SC2034 # read by the scripts that source this file
DISK_FULL_EXIT=75

disk_full_in() {
  # A here-string, not a pipe: with pipefail, grep -q ending early fails the writer.
  grep -qiE 'no space left on device|os error 28' <<< "$(printf '%s\n' "$@")"
}

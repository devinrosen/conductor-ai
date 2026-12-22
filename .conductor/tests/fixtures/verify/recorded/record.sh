#!/usr/bin/env bash
# record.sh — record the expected output of each case in cases.sh (#4114):
#
#   .conductor/tests/fixtures/verify/recorded/record.sh VERIFY_SCRIPT
#
# runs VERIFY_SCRIPT (the cases were recorded from the shell verify of 0.37, since removed;
# recover it from git history at the v0.38.0 tag as .conductor/scripts/verify-legacy.sh) in
# each case's scratch repo,
# with FEATURE_BASE_BRANCH=main and an empty conductor home, and writes the normalized result
# (normalize.jq) to <case>.json next to this file. VERIFY_CONFIG_CONDUCTOR must name a conductor
# that has `pipeline verify-config` and `verify-plan` (0.29.0 or later). Rerun it only to
# re-record from the shell script; test-verify-recorded.sh compares against these files.
set -uo pipefail
script="${1:?usage: record.sh VERIFY_SCRIPT}"
script="$(cd "$(dirname "$script")" && pwd)/$(basename "$script")"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../../../lib.sh
source "$here/../../../lib.sh"
# shellcheck source=cases.sh
source "$here/cases.sh"
[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] || VERIFY_CONFIG_CONDUCTOR=$(command -v conductor)
export VERIFY_CONFIG_CONDUCTOR
rec_stub_setup
for c in $REC_CASES; do
  CONDUCTOR_HOME=$(scratch_dir)
  export CONDUCTOR_HOME
  rec_case "$c"
  out=$(FEATURE_BASE_BRANCH=main bash "$script" 2>/dev/null)
  printf '%s\n' "$out" | awk '/^<<<END_FLOW_OUTPUT>>>/ { p = 0 } p { print } /^<<<FLOW_OUTPUT>>>/ { p = 1 }' \
    | jq -S -f "$here/normalize.jq" > "$here/$c.json" || die "case $c: no result"
  echo "recorded $c"
  cd / || exit 1
done

#!/usr/bin/env bash
# verify.sh against the outputs recorded from the shell verify.sh before the Rust runner took
# over (#4114): each case in fixtures/verify/recorded/cases.sh (cargo and command mode: a pass,
# one failure, several failures, a flaky test, a time limit, no tests) runs through today's
# verify.sh, and its result, normalized by normalize.jq (which removes only the wanted
# differences that pipeline/README.md lists), must equal the recorded <case>.json.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
REC_FIXTURES="$TESTS_DIR/fixtures/verify/recorded"
# shellcheck source=fixtures/verify/recorded/cases.sh
source "$REC_FIXTURES/cases.sh"

rec_stub_setup
for c in $REC_CASES; do
  case_begin "recorded: $c matches the shell verify.sh's result"
  CONDUCTOR_HOME=$(scratch_dir)
  export CONDUCTOR_HOME
  rec_case "$c"
  run_script verify.sh FEATURE_BASE_BRANCH=main
  if require_flow_output; then
    got=$(flow_output | jq -S -f "$REC_FIXTURES/normalize.jq")
    want=$(jq -S -f "$REC_FIXTURES/normalize.jq" "$REC_FIXTURES/$c.json")
    if [ "$got" != "$want" ]; then
      fail "result differs from $c.json:"
      diff <(printf '%s\n' "$want") <(printf '%s\n' "$got") | sed 's/^/        /'
    fi
  fi
  # Every result names its stage; a run without --stage is "all".
  assert_jq '.stage == "all" and (.stages | length) == 4'
  cd / || exit 1
done

finish

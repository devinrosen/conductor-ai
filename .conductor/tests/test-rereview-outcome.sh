#!/usr/bin/env bash
# rereview-outcome.sh (#4211): resolve-base-conflict's last step passes the re-review's verdict up
# as its own marker, rereview_blocking. prepare-merge reads it no more (fix-round.sh asks the merge
# check, #4655); a copy of an older prepare-merge does.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

outcome() { run_script rereview-outcome.sh "$@"; }

case_begin "rereview-outcome: a blocking finding in the re-review emits rereview_blocking"
outcome 'PRIOR_CONTEXTS=[{"step":"resolve-base-merge","markers":[]},{"step":"review-aggregator","markers":["has_blocking_findings"]},{"step":"submit-review","markers":[]}]'
assert_exit 0
assert_marker rereview_blocking
assert_context_contains "has a blocking finding"

case_begin "rereview-outcome: an All Clear re-review emits nothing"
outcome 'PRIOR_CONTEXTS=[{"step":"review-aggregator","markers":["approved"]}]'
assert_exit 0
assert_no_markers
assert_context_contains "no blocking finding"

case_begin "rereview-outcome: the last review-aggregator entry decides"
outcome 'PRIOR_CONTEXTS=[{"step":"review-aggregator","markers":["has_blocking_findings"]},{"step":"review-aggregator","markers":[]}]'
assert_exit 0
assert_no_markers

# review_ctx FINDINGS_JSON [INCOMPLETE] — prior_contexts of a review with these blocking findings.
review_ctx() {
  jq -nc --argjson f "$1" --argjson inc "${2:-false}" '
    [{step: "review-aggregator", markers: ["has_blocking_findings"], structured_output: ({blocking_findings: $f} | tojson)},
     {step: "submit-review", markers: [], structured_output: ({review_id: 5, incomplete: $inc} | tojson)}]'
}
SO='{"reviewer":"Test Coverage","file":"tests/a.sh","line":3,"severity":"critical","sign_off":true,"message":"removed test a"}'
OTHER='{"reviewer":"Security","file":"src/b.rs","line":3,"severity":"critical","message":"unchecked path"}'

case_begin "rereview-outcome: only sign-off findings start no fix round when the merge gate asks (#4301)"
outcome ASK_SIGN_OFF=true "PRIOR_CONTEXTS=$(review_ctx "[$SO]")"
assert_exit 0
assert_no_markers
assert_context_contains "the merge gate asks a person"
for ask in ASK_SIGN_OFF=false ASK_SIGN_OFF= OTHER_VAR=1; do
  outcome "$ask" "PRIOR_CONTEXTS=$(review_ctx "[$SO]")"
  assert_exit 0
  assert_marker rereview_blocking
done

case_begin "rereview-outcome: a mixed, fileless, incomplete or unlisted blocking review still gets its round (#4301)"
for ctx in "$(review_ctx "[$SO,$OTHER]")" "$(review_ctx "[$(jq -c '.file = " "' <<< "$SO")]")" "$(review_ctx "[$SO]" true)" "$(review_ctx '[]')"; do
  outcome ASK_SIGN_OFF=true "PRIOR_CONTEXTS=$ctx"
  assert_exit 0
  assert_marker rereview_blocking
done

case_begin "rereview-outcome: no review-aggregator entry (a reused review or a dry run) emits nothing"
outcome 'PRIOR_CONTEXTS=[{"step":"review-scope","markers":["reuse_review"]}]'
assert_exit 0
assert_no_markers
assert_context_contains "No re-review result"

case_begin "rereview-outcome: an empty PRIOR_CONTEXTS emits nothing"
outcome 'PRIOR_CONTEXTS='
assert_exit 0
assert_no_markers

case_begin "rereview-outcome: PRIOR_CONTEXTS that can't be read emits nothing, with a warning"
outcome 'PRIOR_CONTEXTS=not json'
assert_exit 0
assert_no_markers
assert_stderr_contains "could not be read"

case_begin "rereview-outcome: resolve-base-conflict ends with it, and prepare-merge goes by fix-round instead (#4655)"
wf="$REPO_ROOT/.conductor/workflows"
last_step=$(grep -E '^\s*(script|call)\s' "$wf/resolve-base-conflict.wf" | tail -n 1)
assert_eq "script rereview-outcome {" "$(echo "$last_step" | sed 's/^ *//')" "resolve-base-conflict's last step"
for f in "$wf/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  # The template isn't in the extracted pipeline base, which runs these tests on its own.
  [ -f "$f" ] || continue
  grep -q 'if fix-round.fix_round {' "$f" || fail "$f doesn't read fix-round.fix_round"
  # review-aggregator is two levels down, which a caller can't read.
  for marker in resolve-base-conflict.rereview_blocking review-aggregator.has_blocking_findings; do
    if grep -qF "if $marker" "$f"; then fail "$f reads $marker"; fi
  done
done

finish

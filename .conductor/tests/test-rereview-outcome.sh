#!/usr/bin/env bash
# rereview-outcome.sh (#4211): resolve-base-conflict's last step passes the re-review's verdict up
# as its own marker, rereview_blocking, which prepare-merge's one iterate-pr fix round reads.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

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

case_begin "rereview-outcome: no review-aggregator entry (a reused review or a dry run) emits nothing"
outcome 'PRIOR_CONTEXTS=[{"step":"review-scope","markers":["reuse_review"]}]'
assert_exit 0
assert_no_markers
assert_context_contains "No re-review result"

case_begin "rereview-outcome: an unsubstituted or empty PRIOR_CONTEXTS emits nothing"
outcome 'PRIOR_CONTEXTS={{prior_contexts}}'
assert_exit 0
assert_no_markers
outcome 'PRIOR_CONTEXTS='
assert_exit 0
assert_no_markers

case_begin "rereview-outcome: PRIOR_CONTEXTS that can't be read emits nothing, with a warning"
outcome 'PRIOR_CONTEXTS=not json'
assert_exit 0
assert_no_markers
assert_stderr_contains "could not be read"

case_begin "rereview-outcome: resolve-base-conflict ends with it, and prepare-merge reads its marker"
wf="$REPO_ROOT/.conductor/workflows"
last_step=$(grep -E '^\s*(script|call)\s' "$wf/resolve-base-conflict.wf" | tail -n 1)
assert_eq "script rereview-outcome {" "$(echo "$last_step" | sed 's/^ *//')" "resolve-base-conflict's last step"
for f in "$wf/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  # The template isn't in the extracted pipeline base, which runs these tests on its own.
  [ -f "$f" ] || continue
  grep -q 'if resolve-base-conflict.rereview_blocking {' "$f" || fail "$f doesn't read resolve-base-conflict.rereview_blocking"
  if grep -q 'review-aggregator.has_blocking_findings' "$f"; then
    fail "$f still reads review-aggregator, two levels down"
  fi
done

finish

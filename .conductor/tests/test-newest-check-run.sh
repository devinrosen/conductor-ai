#!/usr/bin/env bash
# newest-check-run.py, the rule of which run of a cancelled check counts (#4775). The fixtures of
# the scripts that use it (test-ci-check-result.sh, test-release-ci-checks.sh,
# test-verify-and-merge-wait.sh) run it through lib-pr-checks.sh with a stub gh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

PY="$SCRIPTS/newest-check-run.py"
run() { python3 -I -B "$PY" "$@"; }
L1="https://github.com/o/r/actions/runs/1/job/10"
L2="https://github.com/o/r/actions/runs/2/job/20"

case_begin "list: only a cancelled check with an Actions job link, as job ID and name"
out=$(printf '%s' '[{"name":"Test","bucket":"cancel","link":"'"$L1"'"},{"name":"Lint","bucket":"pass","link":"'"$L2"'"},{"name":"X","bucket":"cancel","link":""}]' | run list)
assert_eq "10	Test" "$out" "listed checks"

case_begin "resolve: a newer run replaces the cancelled one, with its bucket"
for pair in "completed success pass" "completed failure fail" "completed cancelled cancel" "completed skipped skipping" "in_progress null pending" "queued null pending"; do
  set -- $pair
  concl="\"$2\""; [ "$2" != null ] || concl=null
  out=$(printf '%s' '{"checks":[{"name":"Test","bucket":"cancel","link":"'"$L1"'"}],"runs":{"Test":{"check_runs":[{"id":10,"status":"completed","conclusion":"cancelled","html_url":"o"},{"id":30,"status":"'"$1"'","conclusion":'"$concl"',"html_url":"n"}]}}}' | run resolve | jq -r '.[0] | "\(.bucket) \(.link)"')
  assert_eq "$3 n" "$out" "bucket of a newest run that is $1 $2"
done

case_begin "resolve: the cancelled run is itself the newest, or nothing was read: unchanged"
out=$(printf '%s' '{"checks":[{"name":"Test","bucket":"cancel","link":"'"$L1"'"}],"runs":{"Test":{"check_runs":[{"id":10,"status":"completed","conclusion":"cancelled","html_url":"o"}]}}}' | run resolve | jq -c '.[0].bucket')
assert_eq '"cancel"' "$out" "newest is the cancelled run"
out=$(printf '%s' '{"checks":[{"name":"Test","bucket":"cancel","link":"'"$L1"'"}],"runs":{}}' | run resolve | jq -c '.[0].bucket')
assert_eq '"cancel"' "$out" "no runs read"

finish

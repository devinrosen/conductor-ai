#!/usr/bin/env bash
# A repo's override of the submit-review script in another language (#4729): it builds the review with
# `conductor pipeline review-body`, changes the text and posts it, and review-stop.sh takes its
# result. A result that doesn't fit pipeline/review-result.schema.json fails review-stop with a line
# that names the script, its layer and the field.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

# The override. POSTED is the file it "posts" to.
PY_SUBMIT='#!/usr/bin/env python3
import json, os, shlex, subprocess
head = os.environ["REVIEW_HEAD"]
review = {"aggregate": json.loads(os.environ["PRIOR_OUTPUT"]), "delivery": "comment", "own_pr": False,
          "base": None, "reviewed_commit": head, "pr_head": head, "scope": {"kind": "full"},
          "previous_round": None, "detected": {"code": False, "security": False, "workflow": False},
          "sections": {"skipped_reviewers": True, "coverage": True, "since_last_review": True},
          "pipeline_notice": None, "repo_sections": None, "file_issues": False}
command = shlex.split(os.environ["VERIFY_CONFIG_CONDUCTOR"]) + ["pipeline", "review-body"]
answer = json.loads(subprocess.run(command, input=json.dumps(review), text=True, check=True,
                                   stdout=subprocess.PIPE).stdout)
with open(os.environ["POSTED"], "w") as f:
    f.write("Our own first line\n\n" + answer["body"])
result = {"markers": [], "context": "Posted", "review_id": 41, "review_url": "https://example/41",
          "event": answer["event"].upper(), "reviewed_sha": head, "incomplete": answer["incomplete"],
          "stale": answer["stale"], "overall_approved": answer["overall_approved"]}
print("<<<FLOW_OUTPUT>>>")
print(json.dumps(result))
print("<<<END_FLOW_OUTPUT>>>")'

AGGREGATE='{"markers":["has_blocking_findings"],"overall_approved":false,"summary":"s",
  "reviewed_by":"Security, Performance, Error Handling, Test Coverage",
  "blocking_findings":[{"reviewer":"Security","file":"src/a.txt","line":3,"severity":"warning","message":"unchecked path"}]}'

# py_repo — a scratch repo with the override in .conductor/scripts/submit-review.py; cd into it.
py_repo() {
  repo=$(scratch_repo)
  commit_file "$repo" .conductor/scripts/submit-review.py "$PY_SUBMIT" override
  chmod +x "$repo/.conductor/scripts/submit-review.py"
  cd "$repo" || die "cd failed"
  head=$(git rev-parse HEAD)
}

# submit — run the override as review-pr's step does; set RESULT to its output object.
submit() {
  posted="$(scratch_dir)/posted"
  RESULT=$(PRIOR_OUTPUT="$AGGREGATE" REVIEW_HEAD="$head" POSTED="$posted" python3 .conductor/scripts/submit-review.py \
    | sed -n '/^<<<FLOW_OUTPUT>>>$/,/^<<<END_FLOW_OUTPUT>>>$/p' | sed '1d;$d')
  [ -n "$RESULT" ] || fail "the override printed no result"
}

# stop_with RESULT — review-stop.sh at the round cap, after the aggregate and this step output.
stop_with() {
  run_script review-stop.sh PR_NUMBER=7 MAX_REVIEW_ROUNDS=1 "PRIOR_CONTEXTS=$(jq -cn --arg a "$AGGREGATE" --arg r "$1" '
    [{step: "review-aggregator", iteration: 0, context: "", markers: ["has_blocking_findings"], structured_output: $a},
     {step: "submit-review", iteration: 0, context: "", markers: [], structured_output: $r}]')"
}

if command -v python3 > /dev/null 2>&1; then
  case_begin "override: a python submit-review posts the built review with its own text, and review-stop records it"
  py_repo
  submit
  assert_eq "Our own first line" "$(head -n 1 "$posted")" "the posted text"
  data=$(jq -Rs '[{databaseId: 41, isMinimized: false, createdAt: "2026-01-02T00:00:00Z", url: "https://example/41",
      body: ., authorAssociation: "OWNER", author: {login: "owner", __typename: "User"}}]' "$posted" \
    | ${VERIFY_CONFIG_CONDUCTOR} pipeline posted-reviews --delivery comment)
  assert_eq "$head false unchecked path" \
    "$(jq -r '.reviews[0] | "\(.commit) \(.data.overall_approved) \(.data.blocking_findings[0].message)"' <<< "$data")" \
    "the review, read back"
  stop_with "$RESULT"
  assert_exit 0
  assert_marker stop_for_review
  assert_jq ".review_stop_head == \"$head\" and .review_stop_review_id == \"41\" and .review_stop_incomplete == \"false\""
  cd / || exit 1

  case_begin "override: a result with an empty reviewed_sha fails review-stop with the script, its layer and the field"
  py_repo
  submit
  stop_with "$(jq -c '.reviewed_sha = ""' <<< "$RESULT")"
  assert_exit 1
  assert_stderr_contains 'submit-review.py (repo): `reviewed_sha`: expected a 40-character commit, got ""'
  assert_stdout_not_contains "<<<FLOW_OUTPUT>>>"
  cd / || exit 1

  case_begin "override: a result without review_id or incomplete fails too, and review_url may be left out"
  py_repo
  submit
  for field in review_id incomplete; do
    stop_with "$(jq -c --arg f "$field" 'del(.[$f])' <<< "$RESULT")"
    assert_exit 1
    assert_stderr_contains "submit-review.py (repo): \`$field\`: expected"
    assert_stderr_contains "got nothing"
  done
  stop_with "$(jq -c 'del(.review_url)' <<< "$RESULT")"
  assert_exit 0
  assert_marker stop_for_review
  cd / || exit 1
else
  echo "SKIP  override: python3 is not installed"
fi

case_begin "a submit-review output with none of the result's fields isn't checked"
stop_with '{"markers":[],"context":"PR_NUMBER is unset"}'
assert_exit 0
assert_marker stop_for_review
assert_jq '.review_stop_head == "" and .review_stop_review_id == ""'

finish

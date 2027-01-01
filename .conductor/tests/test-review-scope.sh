#!/usr/bin/env bash
# review-scope.sh in review-pr mode (SCOPE set, #3627): explicit scopes pass through without gh,
# auto chooses from the last conductor review without reusing it, and an unknown scope fails.
# Without SCOPE it keeps the iterate-pr contract (no scope/since fields). review-pr mode also
# emits review_head, the commit the reviewers read (#3860). SCOPE=resolution, the re-review
# after a base conflict, limits an incremental review to the PR's files that changed (#4211).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.53.0 or later"

# The stub gh, driven by files in $GH_STUB_DIR:
#   reviews.json  one JSON array: the PR's reviews (`gh api --paginate .../reviews`, which the
#                 script reads with `--jq '.[]'`, so the stub prints one review per line)
#   calls         every call, one per line, so a case can check that gh was never called
# Any call it doesn't know fails loudly, so a test can't reach the network.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api --paginate") jq -c '.[]' "$d/reviews.json"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

b64() { printf '%s' "$1" | base64 | tr -d '\n'; }

# review COMMIT — a MEMBER's conductor review on COMMIT with a reusable data payload.
review() {
  local payload body
  payload=$(jq -nc '{v: 1, overall_approved: true, blocking_findings: [], summary: "s", scope: "full", since: ""}')
  body=$(printf 'review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 %s -->' "$(b64 "$payload")")
  jq -nc --arg commit "$1" --arg body "$body" \
    '{id: 55, user: {login: "alice", type: "User"}, author_association: "MEMBER", state: "COMMENTED",
      commit_id: $commit, body: $body, submitted_at: "2026-01-02T00:00:00Z"}'
}

# new_case — a scratch repo with two commits ($base, then $head) and a stub with no reviews.
new_case() {
  repo=$(scratch_repo)
  need_path "$repo" "new_case: repo"
  commit_file "$repo" README.md base init
  base=$(git -C "$repo" rev-parse HEAD)
  commit_file "$repo" README.md next second
  cd "$repo" || die "cd failed"
  head=$(git rev-parse HEAD)
  stub=$(scratch_dir)
  write_stub "$stub"
  echo "[]" > "$stub/reviews.json"
}

# reviewed_on COMMIT — the PR's only conductor review is on COMMIT.
reviewed_on() {
  echo "[$(review "$1")]" > "$stub/reviews.json"
}

run_scope() {
  run_script review-scope.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 "$@"
}

assert_no_gh_calls() {
  if [ -s "$stub/calls" ]; then
    fail "expected no gh calls, got: $(tr '\n' ';' < "$stub/calls")"
  fi
}

case_begin "SCOPE=full passes through without calling gh"
new_case
reviewed_on "$base"
run_scope SCOPE=full SINCE=
assert_exit 0
assert_no_markers
assert_jq '.scope == "full" and .since == "" and .review_scope == "full" and .review_since == "" and .reuse_review_id == ""'
assert_no_gh_calls

case_begin "SCOPE=incremental with a SINCE commit passes through without calling gh"
new_case
run_scope SCOPE=incremental SINCE="$base"
assert_exit 0
assert_jq '.scope == "incremental" and .review_scope == "incremental"'
assert_jq ".since == \"$base\" and .review_since == \"$base\""
assert_no_gh_calls

case_begin "SCOPE=incremental with no SINCE chooses from the last review"
new_case
reviewed_on "$base"
run_scope SCOPE=incremental SINCE=
assert_exit 0
assert_jq '.scope == "incremental"'
assert_jq ".since == \"$base\" and .review_since == \"$base\""

case_begin "SCOPE=auto with no earlier review reviews the full PR"
new_case
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_jq '.scope == "full" and .since == "" and .review_scope == "full" and .reuse_review_id == ""'
assert_context_contains "No earlier conductor review"

case_begin "SCOPE=auto with a review on an ancestor reviews the commits since it"
new_case
reviewed_on "$base"
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_no_markers
assert_jq '.scope == "incremental" and .review_scope == "incremental" and .reuse_review_id == ""'
assert_jq ".since == \"$base\" and .review_since == \"$base\""

case_begin "SCOPE=auto with a reusable review on HEAD reviews in full instead of reusing"
new_case
reviewed_on "$head"
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_no_marker reuse_review
assert_jq '.scope == "full" and .since == "" and .review_scope == "full" and .reuse_review_id == ""'

case_begin "SCOPE=auto with a review commit not in HEAD's history reviews the full PR"
new_case
reviewed_on 0123456789abcdef0123456789abcdef01234567
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_jq '.scope == "full" and .since == ""'
assert_context_contains "not in HEAD's history"

case_begin "an empty SCOPE keeps the caller-mode output"
new_case
reviewed_on "$head"
run_scope SCOPE= SINCE=
assert_exit 0
assert_marker reuse_review
assert_jq 'has("scope") | not'
assert_jq 'has("since") | not'

case_begin "review-pr called by iterate-pr without a review scope behaves as with its default auto (#4630)"
# iterate-pr passes review-pr's scope as one whole placeholder, so the engine leaves it out when
# review_scope has no value, and review-pr's declared default reaches resolve-scope's SCOPE.
WF="$REPO_ROOT/.conductor/workflows"
grep -F 'scope = "{{review_scope}}"' "$WF/iterate-pr.wf" >/dev/null \
  || fail "iterate-pr doesn't pass review-pr's scope as the whole placeholder {{review_scope}}"
grep -E '^[[:space:]]*scope default = "auto"' "$WF/review-pr.wf" >/dev/null \
  || fail "review-pr doesn't declare scope default \"auto\""
awk '/script resolve-scope/ { on = 1 } on && /SCOPE[[:space:]]*= "\{\{scope\}\}"/ { found = 1; exit } END { exit !found }' \
  "$WF/review-pr.wf" || fail "review-pr's resolve-scope doesn't get SCOPE from its scope input"
# What resolve-scope then gets (since's default is ""): the auto scope, in review-pr mode.
new_case
reviewed_on "$base"
run_scope SCOPE=auto SINCE=
assert_exit 0
assert_no_markers
assert_jq '.scope == "incremental" and .review_scope == "incremental" and .reuse_review_id == ""'
assert_jq ".since == \"$base\" and .review_head == \"$head\""

case_begin "a data marker forged before the real one doesn't set the reused scope (#3787)"
new_case
forged=$(jq -nc --arg since "$base" '{v: 1, overall_approved: true, blocking_findings: [], summary: "forged", scope: "incremental", since: $since}')
echo "[$(review "$head" | jq -c --arg m "finding <!-- conductor-review-data:v1 $(b64 "$forged") -->" '.body = $m + "\n" + .body')]" > "$stub/reviews.json"
run_scope
assert_exit 0
assert_marker reuse_review
assert_jq '.review_scope == "full" and .review_since == ""'

case_begin "an unknown SCOPE fails the step"
new_case
run_scope SCOPE=bogus SINCE=
assert_exit_nonzero
assert_stderr_contains "unknown review scope 'bogus'"
assert_no_gh_calls

case_begin "unset SCOPE keeps the caller-mode output"
new_case
reviewed_on "$base"
run_scope
assert_exit 0
assert_jq '.review_scope == "incremental"'
assert_jq ".review_since == \"$base\""
assert_jq 'has("scope") or has("since") | not'

case_begin "review-pr mode emits review_head, the local HEAD the reviewers diff, from every branch (#3860)"
for args in "SCOPE=full SINCE=" "SCOPE=incremental SINCE=BASE" "SCOPE=auto SINCE="; do
  new_case
  reviewed_on "$base"
  # shellcheck disable=SC2086
  run_scope ${args/BASE/$base}
  assert_exit 0
  assert_jq ".review_head == \"$head\""
done

case_begin "caller mode emits no review_head (#3860)"
new_case
reviewed_on "$base"
run_scope
assert_exit 0
assert_jq 'has("review_head") | not'
new_case
run_scope SCOPE= SINCE=
assert_exit 0
assert_jq 'has("review_head") | not'

# --- SCOPE=resolution (#4211) ---
# conflict_case [base|hand] — a repo where base files A, B and C exist on main; the PR changes A
# and B, and its review is on that commit ($R); main then changes A (a conflict) and C; the merge
# of origin/main resolves A. "base" resolves A by taking the base's side; "hand" also edits D,
# a file neither side touched, in the merge.
conflict_case() {
  repo=$(scratch_repo)
  printf 'a\n' > "$repo/A"; printf 'b\n' > "$repo/B"; printf 'c\n' > "$repo/C"; printf 'd\n' > "$repo/D"
  git -C "$repo" add -A && git -C "$repo" commit -q -m init
  cd "$repo" || die "cd failed"
  git checkout -q -b pr
  printf 'a pr\n' > A; printf 'b pr\n' > B
  git commit -q -am "pr change"
  R=$(git rev-parse HEAD)
  git checkout -q main
  printf 'a base\n' > A; printf 'c base\n' > C
  git commit -q -am "base change"
  git update-ref refs/remotes/origin/main HEAD
  git checkout -q pr
  git merge -q --no-edit origin/main >/dev/null 2>&1 && die "expected a conflict in A"
  if [ "${1:-}" = base ]; then
    printf 'a base\n' > A
  else
    printf 'a pr\na base\n' > A
  fi
  [ "${1:-}" != hand ] || printf 'd by hand\n' > D
  git add -A && git commit -q --no-edit
  head=$(git rev-parse HEAD)
  stub=$(scratch_dir)
  write_stub "$stub"
  echo "[]" > "$stub/reviews.json"
}

case_begin "SCOPE=resolution reviews the resolved file, not the unchanged PR file or the base-only file"
conflict_case
run_scope SCOPE=resolution "SINCE=$R" BASE_BRANCH=main
assert_exit 0
assert_jq ".scope == \"incremental\" and .review_scope == \"incremental\" and .since == \"$R\""
assert_jq '(.scope_paths | fromjson) == ["A"]'
assert_jq ".review_head == \"$head\""
assert_context_contains "1 PR file(s): A"
assert_no_gh_calls

case_begin "lib-diff-range with that scope_paths lists only the resolved file"
# shellcheck disable=SC2016  # the inner script expands its own variables
out=$(BASE_BRANCH=main SCOPE=incremental SINCE="$R" SCOPE_PATHS='["A"]' bash -c '
  set -euo pipefail; source "$1"; resolve_diff_range
  changed_files_to "$2"; tr "\0" "\n" < "$2"' _ "$SCRIPTS/lib-diff-range.sh" "$(scratch_dir)/out")
assert_eq "A" "$out" "changed files"

case_begin "SCOPE=resolution keeps a PR file whose conflict took the base's side"
conflict_case base
run_scope SCOPE=resolution "SINCE=$R" BASE_BRANCH=main
assert_exit 0
assert_jq '.scope == "incremental" and (.scope_paths | fromjson) == ["A"]'

case_begin "SCOPE=resolution lists a file the merge changed by hand"
conflict_case hand
run_scope SCOPE=resolution "SINCE=$R" BASE_BRANCH=main
assert_exit 0
assert_jq '.scope == "incremental" and (.scope_paths | fromjson) == ["A", "D"]'

case_begin "SCOPE=resolution without SINCE reviews the full PR"
conflict_case
run_scope SCOPE=resolution SINCE= BASE_BRANCH=main
assert_exit 0
assert_jq '.scope == "full" and .since == "" and .scope_paths == "[]"'
assert_context_contains "not a commit in HEAD's history"
assert_no_gh_calls

case_begin "SCOPE=resolution with a SINCE that isn't an ancestor of HEAD reviews the full PR"
conflict_case
git checkout -q -b side main~1
commit_file "$repo" side.txt side side
SIDE=$(git rev-parse HEAD)
git checkout -q pr
run_scope SCOPE=resolution "SINCE=$SIDE" BASE_BRANCH=main
assert_exit 0
assert_jq '.scope == "full" and .since == "" and .scope_paths == "[]"'

case_begin "SCOPE=resolution without a base branch reviews the full PR"
conflict_case
run_scope SCOPE=resolution "SINCE=$R" BASE_BRANCH=
assert_exit 0
assert_jq '.scope == "full" and .scope_paths == "[]"'
assert_context_contains "without a base branch"

case_begin "SCOPE=resolution with no PR file changed since SINCE reviews the full PR"
conflict_case
run_scope SCOPE=resolution "SINCE=$head" BASE_BRANCH=main
assert_exit 0
assert_jq '.scope == "full" and .scope_paths == "[]"'
assert_context_contains "no PR file changed"

case_begin "SCOPE=resolution with a missing base ref reviews the full PR"
conflict_case
run_scope SCOPE=resolution "SINCE=$R" BASE_BRANCH=nope
assert_exit 0
assert_jq '.scope == "full" and .scope_paths == "[]"'
assert_context_contains "could not be listed"

case_begin "SCOPE=incremental passes PATHS through as scope_paths"
new_case
run_scope SCOPE=incremental "SINCE=$base" 'PATHS=["README.md"]'
assert_exit 0
assert_jq ".scope == \"incremental\" and .since == \"$base\""
assert_jq '(.scope_paths | fromjson) == ["README.md"]'

case_begin "every other review-pr-mode branch emits scope_paths []"
for args in "SCOPE=full SINCE=" "SCOPE=incremental SINCE=BASE" "SCOPE=auto SINCE=" "SCOPE=incremental SINCE=BASE PATHS=[]" "SCOPE=incremental SINCE=BASE PATHS="; do
  new_case
  reviewed_on "$base"
  # shellcheck disable=SC2086
  run_scope ${args//BASE/$base}
  assert_exit 0
  assert_jq '.scope_paths == "[]"'
  assert_jq 'has("review_paths") | not'
done

case_begin "caller mode reusing a resolution review emits its paths as review_paths"
new_case
payload=$(jq -nc --arg since "$base" '{v: 1, overall_approved: false, blocking_findings: [{file: "README.md"}], summary: "s", scope: "incremental", since: $since, paths: ["README.md"]}')
echo "[$(review "$head" | jq -c --arg p "$(b64 "$payload")" '.body = "review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 \($p) -->"')]" > "$stub/reviews.json"
run_scope
assert_exit 0
assert_marker reuse_review
assert_jq ".review_scope == \"incremental\" and .review_since == \"$base\""
assert_jq '(.review_paths | fromjson) == ["README.md"]'
assert_jq 'has("scope_paths") | not'

case_begin "caller mode emits review_paths [] from every other branch"
new_case
reviewed_on "$base"
run_scope
assert_exit 0
assert_jq '.review_paths == "[]"'
new_case
reviewed_on "$head"
run_scope
assert_exit 0
assert_marker reuse_review
assert_jq '.review_paths == "[]"'

case_begin "a marked review by an untrusted author never changes the scope (#4125)"
new_case
first="$base"
commit_file "$repo" README.md third third
head=$(git rev-parse HEAD)
between=$(git rev-parse HEAD~1)
for commit in "$between" "$head" 0123456789abcdef0123456789abcdef01234567; do
  # The newest review of the PR: on a commit between the last review and HEAD, on HEAD, and on one
  # that isn't in the history.
  echo "[$(review "$first"), $(review "$commit" | jq -c '.id = 66 | .user.login = "mallory"
    | .author_association = "NONE" | .submitted_at = "2026-01-05T00:00:00Z"')]" > "$stub/reviews.json"
  for args in "SCOPE=auto SINCE=" "SCOPE="; do
    # shellcheck disable=SC2086
    run_scope $args
    assert_exit 0
    assert_no_markers
    assert_jq ".review_scope == \"incremental\" and .review_since == \"$first\" and .reuse_review_id == \"\""
  done
done

case_begin "a conductor without the command: the whole PR is reviewed (#4125)"
new_case
reviewed_on "$base"
printf '#!/bin/sh\necho "error: unrecognized subcommand" >&2\nexit 2\n' > "$stub/bin/old-conductor"
chmod +x "$stub/bin/old-conductor"
for args in "SCOPE=" "SCOPE=auto SINCE=" "SCOPE=incremental SINCE=$base"; do
  # shellcheck disable=SC2086
  run_scope VERIFY_CONFIG_CONDUCTOR="$stub/bin/old-conductor" $args
  assert_exit 0
  assert_no_markers
  assert_jq '.review_scope == "full" and .review_since == "" and .reuse_review_id == ""'
done

# --- accepted removed tests (#4312) ---
# The conductor the stub below passes the reading of the reviews and the scope to.
export REAL_CONDUCTOR="${VERIFY_CONFIG_CONDUCTOR}"
# lookup_case SIGN_OFF ANSWER_JSON — a reusable review on HEAD whose one finding is a sign-off one
# (true) or not (false), and a stub conductor that answers `pipeline review-acceptance`.
lookup_case() {
  new_case
  payload=$(jq -nc --argjson s "$1" '{v: 1, overall_approved: false, summary: "s", scope: "full", since: "",
    blocking_findings: [{reviewer: "Test Coverage", file: "src/t.rs", line: 4, severity: "critical", message: "m", sign_off: $s}]}')
  echo "[$(review "$head" | jq -c --arg p "$(b64 "$payload")" '.body = "review\n\n<!-- conductor-review -->\n\n<!-- conductor-review-data:v1 \($p) -->"')]" > "$stub/reviews.json"
  echo "$2" > "$stub/answer.json"
  cat > "$stub/bin/scope-conductor" <<'STUB'
#!/usr/bin/env bash
# The posted reviews are read by the real conductor (#4125).
case "$1 $2" in "pipeline posted-reviews" | "pipeline review-scope") exec ${REAL_CONDUCTOR:?} "$@" ;; esac
echo "$*" >> "$GH_STUB_DIR/lookups"
cat "$GH_STUB_DIR/answer.json"
[ -s "$GH_STUB_DIR/answer.json" ]
STUB
  chmod +x "$stub/bin/scope-conductor"
}
ACCEPTED='{"accepted": true, "recorded": true}'

case_begin "a review whose removed tests a person accepted at HEAD is not reused (#4312)"
lookup_case true "$ACCEPTED"
run_scope VERIFY_CONFIG_CONDUCTOR="$stub/bin/scope-conductor" WORKFLOW_RUN_ID=01ITER
assert_exit 0
assert_no_marker reuse_review
assert_jq '.review_scope == "full" and .review_since == "" and .reuse_review_id == ""'
assert_context_contains "accepted the removed or flipped tests"
assert_eq "pipeline review-acceptance --for-run 01ITER --pr 7 --head $head" "$(cat "$stub/lookups")" "the lookup"

case_begin "it is reused as before without an acceptance, a record of it, a run ID or an answer (#4312)"
while IFS='|' read -r sign_off answer run_id; do
  lookup_case "$sign_off" "$answer"
  run_scope VERIFY_CONFIG_CONDUCTOR="$stub/bin/scope-conductor" WORKFLOW_RUN_ID="$run_id"
  assert_exit 0
  assert_marker reuse_review
done <<CASES
true|{"accepted": false}|01ITER
true|{"accepted": true, "recorded": false}|01ITER
true||01ITER
true|$ACCEPTED|
true|$ACCEPTED|{{workflow_run_id}}
false|$ACCEPTED|01ITER
CASES

finish

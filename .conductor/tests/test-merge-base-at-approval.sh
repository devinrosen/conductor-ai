#!/usr/bin/env bash
# merge-base-at-approval.sh (#4417): ci-at-approval brings a base that moved into the approved
# commit and pushes the merge before it waits for CI, in scratch repos with a local bare origin.
# The clean merge is followed by the real acceptance-checks.sh (over stub cargo and gh, with the
# real `conductor pipeline acceptance-checks` from VERIFY_CONFIG_CONDUCTOR) and approval-outcome.sh
# on the head the step hands on. The workflow around it runs in Rust
# (workflow::tests::ci_at_approval).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.44.0 or later"

# A suite on a path only the base changes: it runs only when the merge's files count as changed.
CONFIG='after_review = "quick"
crates = ["core"]

[[test_when]]
paths = ["base/**"]
run = "tw-base"'

# write_stubs — cargo, gh and the suite in $STUB/bin; calls logs cargo and the suite. CI has no run.
write_stubs() {
  STUB=$(scratch_dir)
  export STUB
  mkdir -p "$STUB/bin"
  cat > "$STUB/bin/cargo" <<'S'
#!/usr/bin/env bash
[ "$1" != metadata ] || exit 1
echo "$*" >> "$STUB/calls"
case "$1 $2" in
  "nextest list") jq -nc '{"rust-suites": {core: {testcases: {"m::one": {ignored: false, "filter-match": {status: "matches"}}}}}}' ;;
  "nextest run") echo "     Summary [   0.1s] 1 test run: 1 passed, 0 skipped" ;;
esac
S
  cat > "$STUB/bin/tw-base" <<'S'
#!/usr/bin/env bash
echo tw-base >> "$STUB/calls"
S
  cat > "$STUB/bin/gh" <<'S'
#!/usr/bin/env bash
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "pr view") jq -n --arg h "$(git rev-parse HEAD)" '{body: "", headRefOid: $h, baseRefName: "main", isCrossRepository: false}'; exit 0 ;;
  "api repos/o/r/actions/runs?head_sha="*) echo '{"workflow_runs": []}'; exit 0 ;;
  "api repos/o/r/actions/runs/"*/artifacts*) echo '{"artifacts": []}'; exit 0 ;;
  "api --paginate") echo '{"jobs": []}'; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
S
  chmod +x "$STUB/bin/"*
  : > "$STUB/calls"
}

# new_case — a bare origin, a second clone `other` that moves the base `main`, and a work clone on
# branch `feature`, pushed to origin, whose HEAD is the approved commit APPROVED; cd into it.
new_case() {
  local root
  root=$(scratch_dir)
  need_path "$root" "new_case: root"
  origin="$root/origin.git"
  git init -q --bare "$origin" || die "init bare failed"
  git -C "$origin" symbolic-ref HEAD refs/heads/main
  other="$root/other"
  git clone -q "$origin" "$other" 2>/dev/null || die "clone failed"
  git -C "$other" config commit.gpgsign false
  git -C "$other" checkout -q -b main 2>/dev/null
  commit_file "$other" core/src/lib.rs "// core" init
  commit_file "$other" .conductor/verify.toml "$CONFIG" config
  git -C "$other" push -q origin main
  work="$root/work"
  git clone -q "$origin" "$work" 2>/dev/null || die "clone failed"
  git -C "$work" config commit.gpgsign false
  git -C "$work" checkout -q -b feature
  commit_file "$work" core/src/lib.rs "// the PR" "the PR"
  git -C "$work" push -q -u origin feature 2>/dev/null || die "push failed"
  cd "$work" || die "cd failed"
  APPROVED=$(git rev-parse HEAD)
}

# push_base FILE CONTENT — a commit on the base that the work clone doesn't have yet.
push_base() {
  commit_file "$other" "$1" "$2" "base change to $1"
  git -C "$other" push -q origin main
}

origin_feature() { git -C "$origin" rev-parse refs/heads/feature; }
field() { flow_output | jq -r ".$1"; }

# snapshot — what must not change when the step merges nothing.
snapshot() {
  BEFORE_ORIGIN=$(origin_feature)
  BEFORE_HEAD=$(git rev-parse HEAD)
  BEFORE_STATUS=$(git status --porcelain)
}

run_merge() { # [ENV=VAL...]
  run_script merge-base-at-approval.sh FEATURE_BASE_BRANCH=main HEAD_SHA="$APPROVED" \
    GIT_PUSH_RETRY_DELAYS=0 DRY_RUN=false "$@"
}

# assert_went_on MARKER REASON — nothing merged or pushed, the worktree as it was, and the run goes
# on with the approved commit.
assert_went_on() {
  assert_exit 0
  assert_marker "$1"
  assert_no_marker base_merged
  assert_no_marker pushed_new_commits
  assert_stderr_contains "$2"
  assert_stderr_contains "waiting for CI on ${APPROVED:0:7}"
  assert_eq "$BEFORE_ORIGIN" "$(origin_feature)" "origin's feature"
  assert_eq "$BEFORE_HEAD" "$(git rev-parse HEAD)" "HEAD"
  assert_eq "$BEFORE_STATUS" "$(git status --porcelain)" "git status"
  git rev-parse -q --verify MERGE_HEAD >/dev/null && fail "a merge is left in progress"
  assert_eq "$APPROVED" "$(field approval_head)" "approval_head"
  assert_eq "" "$(field approval_merged_from)" "approval_merged_from"
}

case_begin "a base that moved and merges cleanly: one merge commit is pushed, and the checks and the outcome use it"
new_case
write_stubs
push_base base/new.txt base-only
run_merge
assert_exit 0
assert_marker base_merged
assert_no_marker pushed_new_commits
merged=$(git rev-parse HEAD)
assert_eq "$merged" "$(origin_feature)" "origin's feature"
assert_eq "1" "$(git rev-list --count --first-parent "$APPROVED..$(origin_feature)")" "commits pushed on the branch"
assert_eq "$APPROVED" "$(git rev-parse HEAD^1)" "first parent"
assert_eq "$(git rev-parse origin/main)" "$(git rev-parse HEAD^2)" "second parent"
assert_eq "$merged" "$(field approval_head)" "approval_head"
assert_eq "$APPROVED" "$(field approval_merged_from)" "approval_merged_from"
assert_eq "" "$(git status --porcelain)" "git status"
assert_stderr_contains "pushed it as ${merged:0:7}"
head=$(field approval_head)
from=$(field approval_merged_from)
# approval-checks, as the workflow passes it: the local HEAD is the head it is given, and the file
# the merge brought in counts as changed, so its suite runs.
run_script acceptance-checks.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PART=checks HEAD_SHA="$head" \
  MERGED_FROM="$from" PR_NUMBER=7 BASE_BRANCH=main DRY_RUN=false ACCEPTANCE_CI_WAIT=0 \
  ACCEPTANCE_CI_GRACE=0 ACCEPTANCE_CI_POLL=1
assert_exit 0
assert_no_marker suites_failed
grep -x tw-base "$STUB/calls" > /dev/null || fail "the base's file did not count as changed: $(cat "$STUB/calls")"
# Without MERGED_FROM it wouldn't: the PR's own diff against origin/main lacks the base's file.
: > "$STUB/calls"
run_script acceptance-checks.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PART=checks HEAD_SHA="$head" \
  MERGED_FROM= PR_NUMBER=7 BASE_BRANCH=main DRY_RUN=false ACCEPTANCE_CI_WAIT=0 \
  ACCEPTANCE_CI_GRACE=0 ACCEPTANCE_CI_POLL=1
assert_exit 0
grep -x tw-base "$STUB/calls" > /dev/null && fail "the base's suite ran without MERGED_FROM"
# approval-outcome on a red wait names the merged head.
red=$(jq -nc '[{step: "wait-for-approval-checks", markers: ["checks_failed"], context: "required check failing: Test", structured_output: ({failed_checks: "Test"} | tojson)}]')
run_script approval-outcome.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 HEAD_SHA="$head" \
  CI_FIX_ROUNDS=0 PRIOR_CONTEXTS="$red"
assert_exit 0
assert_marker needs_ci_fix
flow_output | jq -e --arg t "failed on ${merged:0:7}: Test" '.ci_failures | contains($t)' > /dev/null \
  || fail "ci_failures doesn't name the merged head: $(field ci_failures)"

case_begin "a conflict is aborted, nothing is pushed, and the run goes on with the approved commit"
new_case
push_base core/src/lib.rs base-side
snapshot
run_merge
assert_went_on base_conflict_deferred "conflicts in core/src/lib.rs"
assert_context_contains "core/src/lib.rs"
assert_eq "// the PR" "$(cat "$work/core/src/lib.rs")" "core/src/lib.rs"

case_begin "a base already in the branch merges and pushes nothing"
new_case
snapshot
run_merge
assert_went_on base_up_to_date "is already in the branch"

case_begin "a failed fetch merges and pushes nothing"
new_case
push_base base/new.txt base-only
git -C "$work" remote set-url origin "$work/does-not-exist.git"
snapshot
run_merge
assert_went_on base_merge_skipped "git fetch origin main failed"

case_begin "a dirty worktree merges and pushes nothing, and the changes stay"
new_case
push_base base/new.txt base-only
echo dirty >> "$work/core/src/lib.rs"
snapshot
run_merge
assert_went_on base_merge_skipped "uncommitted changes to tracked files"
assert_stderr_contains "core/src/lib.rs"
[ -f "$work/base/new.txt" ] && fail "the base was merged into a dirty tree"

case_begin "a dry run fetches, merges and pushes nothing"
new_case
push_base base/new.txt base-only
before_base=$(git rev-parse origin/main)
snapshot
run_merge DRY_RUN=true
assert_went_on base_merge_skipped "dry run"
assert_eq "$before_base" "$(git rev-parse origin/main)" "origin/main in the worktree"

case_begin "a refused push undoes the merge and goes on with the approved commit"
new_case
push_base base/new.txt base-only
commit_file "$other" other.txt other "someone else's commit"
git -C "$other" push -q origin HEAD:refs/heads/feature --force 2>/dev/null || die "push failed"
snapshot
run_merge
assert_went_on base_merge_skipped "git push of the merge of origin/main failed"
[ -f "$work/base/new.txt" ] && fail "the merge is left in the worktree"

case_begin "a local HEAD that isn't the approved commit merges and pushes nothing"
new_case
push_base base/new.txt base-only
commit_file "$work" later.txt later "a later local commit"
snapshot
run_merge
assert_exit 0
assert_marker base_merge_skipped
assert_stderr_contains "is not the approved commit"
assert_eq "$BEFORE_ORIGIN" "$(origin_feature)" "origin's feature"
assert_eq "$BEFORE_HEAD" "$(git rev-parse HEAD)" "HEAD"
assert_eq "$APPROVED" "$(field approval_head)" "approval_head"

case_begin "no approved commit given: the local HEAD is the approved commit"
new_case
push_base base/new.txt base-only
run_merge HEAD_SHA=
assert_exit 0
assert_marker base_merged
assert_eq "$APPROVED" "$(field approval_merged_from)" "approval_merged_from"
assert_eq "$(git rev-parse HEAD)" "$(origin_feature)" "origin's feature"

case_begin "no base branch merges and pushes nothing"
new_case
snapshot
run_merge FEATURE_BASE_BRANCH=
assert_went_on base_merge_skipped "no base branch given"

finish

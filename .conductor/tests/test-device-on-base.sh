#!/usr/bin/env bash
# device-on-base.sh (#4492): may this merge leave the device suites to the base branch? gh is a
# stub. The first cases give the script a stub conductor that prints a canned answer; the last
# ones run the real `conductor pipeline device-on-base` and `pipeline verify` (VERIFY_CONFIG_CONDUCTOR,
# set by run.sh) in a command-mode scratch repo: a registered checkout holding
# [queue.branch_suites], the base branch release/x in a worktree of its own, and the PR's worktree.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$SCRIPTS/lib-criteria-proof.sh" || exit 1

STUB=$(scratch_dir)
export STUB
mkdir -p "$STUB/bin"
# The PR's body and isCrossRepository are in body and fork, an issue's body in issue-<n>.
cat > "$STUB/bin/gh" <<'S'
#!/usr/bin/env bash
echo "$*" >> "$STUB/gh"
case "$1 $2" in
  "pr view")
    [ ! -e "$STUB/fail-pr" ] || { echo "gh stub: no such PR" >&2; exit 1; }
    jq -n --rawfile b "$STUB/body" --argjson f "$(cat "$STUB/fork")" '{body: $b, headRefOid: "", isCrossRepository: $f}' ;;
  "issue view")
    [ -f "$STUB/issue-$3" ] || { echo "gh stub: no such issue" >&2; exit 1; }
    cat "$STUB/issue-$3" ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
S
chmod +x "$STUB/bin/gh"

# pr_body [PROOF(JSON)] — the PR's body, with PROOF as its list of proof tests.
pr_body() {
  rm -f "$STUB/fail-pr"
  echo false > "$STUB/fork"
  if [ -n "${1:-}" ]; then
    printf '## Summary\n\ntext\n\n%s\n\nCloses #1\n' "$(proof_section "$1")" > "$STUB/body"
  else
    printf '## Summary\n\ntext\n\nCloses #1\n' > "$STUB/body"
  fi
}

# A stub conductor: logs its arguments and the proof files, then prints $STUB_ANSWER, or fails
# like a conductor without the subcommand when $STUB_OLD is set.
cat > "$STUB/bin/stub-conductor" <<'S'
#!/usr/bin/env bash
echo "$*" > "$STUB/args"
while [ $# -gt 0 ]; do
  [ "$1" != "--proof-files" ] || cat "$2" > "$STUB/proof-files"
  shift
done
if [ -n "${STUB_OLD:-}" ]; then
  echo "error: unrecognized subcommand 'device-on-base'" >&2
  exit 2
fi
printf '%s\n' "${STUB_ANSWER:-}"
S
chmod +x "$STUB/bin/stub-conductor"

on_base() { # [ENV=VAL...]
  run_script device-on-base.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 BASE_BRANCH=release/x \
    PR_NUMBER=7 DRY_RUN=false "$@"
}
stubbed() { # [ENV=VAL...]
  rm -f "$STUB/args" "$STUB/proof-files"
  on_base VERIFY_CONFIG_CONDUCTOR="$STUB/bin/stub-conductor" "$@"
}

P=0123456789abcdef0123456789abcdef01234567
NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
YES=$(jq -cn --arg p "$P" --arg n "$NOTE" '{on_base: true, reason: "only clean merges of release/x since the device suites passed at 0123456789ab", passed_on: $p, merges_between_runs: 3, base_pattern: "release/*", note: $n}')
NO=$(jq -cn --arg p "$P" '{on_base: false, reason: "commit abc since the device suites passed touches ios/a.swift, which the device stage covers", passed_on: $p, merges_between_runs: 3, base_pattern: "release/*", note: ""}')

case_begin "device-on-base: a yes is the marker and the outputs, naming N and the commit"
pr_body
stubbed "STUB_ANSWER=$YES"
assert_exit 0
assert_marker device_on_base
assert_jq ".device_on_base == \"true\" and .device_passed_on == \"$P\" and .device_merges_between_runs == \"3\""
assert_jq '.device_on_base_note | contains("every 3 merges") and contains("last passed for this PR at 0123456789ab")'
assert_context_contains "verify-device is left to the base branch: $NOTE."
assert_eq "pipeline device-on-base --base release/x --proof-files" "$(sed -E 's/ [^ ]+$//' "$STUB/args")" "the command"

case_begin "device-on-base: a no is no marker, with the reason"
pr_body
stubbed "STUB_ANSWER=$NO"
assert_exit 0
assert_no_markers
assert_jq '.device_on_base == "false" and .device_on_base_note == ""'
assert_context_contains "The device suites run at the merge: commit abc since the device suites passed touches ios/a.swift"

case_begin "device-on-base: the files of the PR's proof tests are passed on, each once"
pr_body '[{"criterion":"a","tests":[{"file":"ios/aTests.swift","name":"testA"},{"file":"src/x_test.c","name":"x"}]},{"criterion":"b","tests":[{"file":"ios/aTests.swift","name":"testB"}]}]'
stubbed "STUB_ANSWER=$YES"
assert_marker device_on_base
assert_eq "ios/aTests.swift,src/x_test.c" "$(paste -sd, - < "$STUB/proof-files")" "the proof files"

case_begin "device-on-base: with PROOF_RULE=false (merge-prepared) no proof files are read or passed, and a fork still asks nothing"
pr_body '[{"criterion":"a","tests":[{"file":"ios/aTests.swift","name":"testA"}]}]'
stubbed "STUB_ANSWER=$YES" PROOF_RULE=false
assert_exit 0
assert_marker device_on_base
assert_eq "pipeline device-on-base --base release/x" "$(cat "$STUB/args")" "the command"
[ ! -f "$STUB/proof-files" ] || fail "proof files were passed with PROOF_RULE=false"
echo true > "$STUB/fork"
stubbed "STUB_ANSWER=$YES" PROOF_RULE=false
assert_no_markers
assert_context_contains "from a fork"
[ ! -f "$STUB/args" ] || fail "conductor was asked for a fork PR"

case_begin "device-on-base: a dry run, no PR number, an unreadable PR and a fork PR ask nothing"
pr_body
stubbed "STUB_ANSWER=$YES" DRY_RUN=true
assert_no_markers
assert_jq '.device_on_base == "false"'
[ ! -f "$STUB/args" ] || fail "conductor was asked in a dry run"
stubbed "STUB_ANSWER=$YES" PR_NUMBER=
assert_no_markers
touch "$STUB/fail-pr"
stubbed "STUB_ANSWER=$YES"
assert_exit 0
assert_no_markers
assert_stderr_contains "could not read PR #7"
pr_body
echo true > "$STUB/fork"
stubbed "STUB_ANSWER=$YES"
assert_no_markers
assert_context_contains "from a fork"
[ ! -f "$STUB/args" ] || fail "conductor was asked for a fork PR"

case_begin "device-on-base: a conductor older than 0.47.0 gives no marker, with a warning"
pr_body
stubbed STUB_OLD=1
assert_exit 0
assert_no_markers
assert_stderr_contains "older than 0.47.0"
assert_context_contains "conductor is older than 0.47.0"

case_begin "device-on-base: an answer that can't be read, or a yes without a note, gives no marker"
pr_body
stubbed "STUB_ANSWER=not json"
assert_exit 0
assert_no_markers
assert_stderr_contains "can't be read"
stubbed 'STUB_ANSWER={"on_base": "yes"}'
assert_no_markers
stubbed 'STUB_ANSWER={"on_base": true, "reason": "r", "note": ""}'
assert_no_markers

case_begin "device-on-base: the workflows skip the device stage only under the marker"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  # device-pending (and the verify-at-approval-review it calls) sits under the marker's unless.
  block=$(awk '/^    unless device-on-base\.device_on_base \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf")
  grep -qE '^      script device-pending \{' <<< "$block" || fail "$wf: device-pending isn't under unless device-on-base.device_on_base"
  grep -qF 'call workflow verify-at-approval-review' <<< "$block" || fail "$wf: verify-at-approval-review isn't under it"
  # The device part of the checks too.
  suites=$(awk '/^          unless device-on-base\.device_on_base \{/ { p = 1 } p { print } p && /^          \}/ { exit }' "$wf")
  grep -qE '^            script merged-suites \{' <<< "$suites" || fail "$wf: merged-suites isn't under unless device-on-base.device_on_base"
  grep -qF 'PART = "device"' <<< "$suites" || fail "$wf: the step under the marker isn't the device part"
  # prepare-merge's question keeps the proof rule (#4594).
  dob=$(awk '/script device-on-base \{/ { p = 1 } p && /env *=/ { print; exit }' "$wf")
  [ -n "$dob" ] || fail "$wf: no device-on-base env"
  case "$dob" in *PROOF_RULE*) fail "$wf: prepare-merge's device-on-base passes PROOF_RULE" ;; esac
  for step in post-verification merge-gate; do
    env_line=$(awk -v s="$step" '$0 ~ "script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' "$wf")
    case "$env_line" in *'DEVICE_ON_BASE_NOTE = "{{device_on_base_note}}"'*) ;; *) fail "$wf: $step doesn't get DEVICE_ON_BASE_NOTE" ;; esac
  done
done
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  synced=$(awk '/^    if sync-base\.base_synced \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf")
  first=$(grep -oE 'script [a-z-]+' <<< "$synced" | head -n 1)
  assert_eq "script device-on-base" "$first" "$wf: the first step after a base merge"
  env_of() { awk -v s="$1" '$0 ~ "script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' <<< "$synced"; }
  # merge-prepared's question leaves the proof rule out (#4594).
  case "$(env_of device-on-base)" in *'PROOF_RULE = "false"'*) ;; *) fail "$wf: device-on-base doesn't get PROOF_RULE = \"false\"" ;; esac
  case "$(env_of merged-base-suites)" in *'DEVICE_ON_BASE = "{{device_on_base}}"'*) ;; *) fail "$wf: merged-base-suites doesn't get DEVICE_ON_BASE" ;; esac
  case "$(env_of verify)" in *'VERIFY_DEVICE_ON_BASE = "{{device_on_base}}"'*) ;; *) fail "$wf: verify doesn't get VERIFY_DEVICE_ON_BASE" ;; esac
  # With after_review = "quick": the device part (merged-suites) sits under the marker's unless.
  # (It is nested one unless and one if deeper since #4617 split the checks.)
  quick=$(awk '/^                  unless device-on-base\.device_on_base \{/ { p = 1 } p { print } p && /^                  \}/ { exit }' <<< "$synced")
  grep -qE '^                    script merged-suites \{' <<< "$quick" || fail "$wf: the quick path's merged-suites isn't under unless device-on-base.device_on_base"
  post=$(awk '/script post-prepared \{/ { p = 1 } p && /env *=/ { print; exit }' "$wf")
  case "$post" in *'DEVICE_ON_BASE_NOTE = "{{device_on_base_note}}"'*) ;; *) fail "$wf: post-prepared doesn't get DEVICE_ON_BASE_NOTE" ;; esac
done

# --- the real decision -------------------------------------------------------------------------

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] || { finish; exit; }

SETTING='[queue.branch_suites]
merges_between_runs = 3
base_branch = "release/*"'

# real_case [SETTING] [EXTRA_CONFIG] — the registered checkout $main on main with SETTING (if any)
# in its working tree only, the base branch release/x checked out in $base, and the PR's
# worktree $wt on feat with a change in ios/; cd'd into $wt. Each check logs its name to $runs:
# build, lint, test, the test-stage suite `suite` and the device-stage suite `device` (ios/).
real_case() {
  local dir
  dir=$(scratch_dir)
  main=$(scratch_repo)
  runs="$dir/runs"
  base="$dir/base"
  wt="$dir/wt"
  commit_file "$main" .conductor/verify.toml "[commands]
build = \"echo build >> $runs\"
lint = [\"echo lint >> $runs\"]
test = [\"echo test >> $runs\"]

[[test_when]]
paths = [\"ios/\"]
run = \"echo suite >> $runs\"

[[test_when]]
paths = [\"ios/\"]
run = \"echo device >> $runs\"
stage = \"device\"
${2:-}" config
  commit_file "$main" src/x.c "int x;" src
  commit_file "$main" ios/a.swift "let a = 1" ios
  git -C "$main" branch release/x
  [ -z "${1:-}" ] || printf '%s\n' "$1" > "$main/.conductor/pipeline.toml"
  git -C "$main" worktree add -q "$base" release/x 2>/dev/null || die "worktree add failed"
  git -C "$main" worktree add -q -b feat "$wt" release/x 2>/dev/null || die "worktree add failed"
  publish
  commit_file "$wt" ios/a.swift "let a = 2" "the PR's change"
  cd "$wt" || die "cd failed"
  pr_body
}
publish() { git -C "$main" update-ref refs/remotes/origin/release/x "$(git -C "$base" rev-parse HEAD)"; }
# base_commit PATH TEXT — another PR's change on release/x, published to origin/release/x.
base_commit() { commit_file "$base" "$1" "$2" "base: $1"; publish; }
merge_base() { git -C "$wt" merge -q --no-edit origin/release/x > /dev/null || die "merge failed"; }
ran() { sort "$runs" 2>/dev/null | paste -sd' ' -; }
forget() { rm -f "$runs"; }
# pass_device — the full device run that passes on the PR's own changes: P.
pass_device() {
  run_script verify.sh FEATURE_BASE_BRANCH=release/x VERIFY_STAGE=device
  assert_jq '.passed'
  P=$(git rev-parse HEAD)
}
decide() { on_base "$@"; }

case_begin "device-on-base: setting on, matching base, only clean base merges since the device pass: the marker, so prepare-merge runs no device command"
real_case "$SETTING"
pass_device
base_commit ios/base.swift "let b = 1"
merge_base
forget
decide
assert_exit 0
assert_marker device_on_base
assert_jq ".device_passed_on == \"$P\" and .device_merges_between_runs == \"3\""
assert_jq ".device_on_base_note | contains(\"every 3 merges\") and contains(\"${P:0:12}\")"
assert_eq "" "$(ran)" "commands device-on-base ran"
# Without the marker the device stage would run here: device-pending finds it pending.
run_script device-pending.sh FEATURE_BASE_BRANCH=release/x
assert_marker device_pending
assert_eq "" "$(ran)" "commands device-pending ran"
cd / || exit 1

case_begin "device-on-base: in merge-prepared after the base moved, verify and merged-base-suites run build, lint and the other tests and suites, not the device ones"
real_case "$SETTING"
pass_device
base_commit ios/base.swift "let b = 1"
merge_base
from=$(git rev-parse HEAD)
base_commit src/y.c "int y;"
merge_base
decide
assert_marker device_on_base
forget
run_script merged-suites.sh MERGED_FROM="$from" HEAD_SHA="$(git rev-parse HEAD)" BASE_BRANCH=release/x ON_FAIL=report \
  DRY_RUN=false DEVICE_ON_BASE=true
assert_exit 0
assert_no_markers
assert_eq "suite" "$(ran)" "merged-base-suites"
assert_context_contains "Left to the base branch"
forget
run_script verify.sh FEATURE_BASE_BRANCH=release/x VERIFY_DEVICE_ON_BASE=true
assert_jq '.passed'
assert_eq "build lint suite test" "$(ran)" "verify"
assert_jq '[.stages[] | select(.stage == "device")][0] | .status == "on_base" and (.note | contains("every 3 merges"))'
assert_jq "[.stages[] | select(.stage == \"device\")][0].passed_on == \"$P\""
# With after_review = "quick" the device part of the checks is the merged-suites step, which sits
# under the marker (checked in the workflow case above); the build runs as before.
forget
run_script verify.sh FEATURE_BASE_BRANCH=release/x VERIFY_STAGE=build
assert_jq '.passed'
cd / || exit 1

case_begin "device-on-base: a review fix in a covered path after the device pass runs the device stage in prepare-merge"
real_case "$SETTING"
pass_device
base_commit src/y.c "int y;"
merge_base
commit_file "$wt" ios/a.swift "let a = 5" "review fix"
decide
assert_exit 0
assert_no_markers
assert_context_contains "touches ios/a.swift"
run_script device-pending.sh FEATURE_BASE_BRANCH=release/x
assert_marker device_pending
cd / || exit 1

case_begin "device-on-base: a conflict resolved by hand in a covered path runs the device stage"
real_case "$SETTING"
pass_device
base_commit ios/a.swift "let a = 3"
git merge -q --no-edit origin/release/x > /dev/null 2>&1 && fail "the merge didn't conflict"
printf 'let a = 4\n' > ios/a.swift
git add -A && git commit -q --no-edit
decide
assert_exit 0
assert_no_markers
assert_context_contains "by hand in ios/a.swift"
cd / || exit 1

case_begin "device-on-base: a listed proof test in a device-covered file keeps the stage, and a failed one still stops the merge"
real_case "$SETTING"
pass_device
base_commit src/y.c "int y;"
merge_base
PROOF='[{"criterion":"The card fits","tests":[{"file":"ios/CardTests.swift","name":"testCard"}]}]'
pr_body "$PROOF"
decide
assert_exit 0
assert_no_markers
assert_context_contains "proof test in ios/CardTests.swift"
# So the device part runs on this head, and check-proof stops on the test that failed there.
cat > "$STUB/issue-1" <<'I'
## Acceptance

- [ ] The card fits
I
run_script check-proof.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PR_NUMBER=7 LINKED_ISSUES=1 \
  HEAD_SHA="$(git rev-parse HEAD)" DRY_RUN=false PROOF_TESTS="" \
  DEVICE_PROOF_TESTS='[{"file":"ios/CardTests.swift","name":"testCard","state":"failed","why":"the device suite failed on it"}]'
assert_exit 0
assert_marker suites_failed
cd / || exit 1

case_begin "merge-prepared: with a yes answer, merged-base-suites and verify run no device suite after a clean base merge, though a proof test is in a covered file"
real_case "$SETTING"
pass_device
from=$(git rev-parse HEAD)
base_commit ios/base.swift "let b = 1"
merge_base
pr_body '[{"criterion":"The card fits","tests":[{"file":"ios/CardTests.swift","name":"testCard"}]}]'
# prepare-merge's question would run the suites for that proof test; merge-prepared's doesn't.
decide
assert_no_markers
assert_context_contains "proof test in ios/CardTests.swift"
decide PROOF_RULE=false
assert_exit 0
assert_marker device_on_base
assert_jq ".device_on_base == \"true\" and .device_passed_on == \"$P\""
forget
run_script merged-suites.sh MERGED_FROM="$from" HEAD_SHA="$(git rev-parse HEAD)" BASE_BRANCH=release/x ON_FAIL=report \
  DRY_RUN=false DEVICE_ON_BASE=true
assert_exit 0
assert_no_markers
assert_eq "suite" "$(ran)" "merged-base-suites"
forget
run_script verify.sh FEATURE_BASE_BRANCH=release/x VERIFY_DEVICE_ON_BASE=true
assert_jq '.passed'
assert_eq "build lint suite test" "$(ran)" "verify"
assert_jq '[.stages[] | select(.stage == "device")][0].status == "on_base"'
cd / || exit 1

case_begin "device-on-base: with runs_only_at_release the suites are left to the base, and the note names the release and no number"
real_case '[queue.branch_suites]
runs_only_at_release = true
base_branch = "release/*"'
pass_device
base_commit ios/base.swift "let b = 1"
merge_base
decide PROOF_RULE=false
assert_exit 0
assert_marker device_on_base
assert_jq '.device_merges_between_runs == ""'
assert_jq '.device_on_base_note | contains("at the repo'"'"'s release") and (contains("every") | not)'
cd / || exit 1

case_begin "device-on-base: without the setting, and with a base that doesn't match, the same commands run as before"
for setting in "" '[queue.branch_suites]
merges_between_runs = 3
base_branch = "main"'; do
  real_case "$setting"
  pass_device
  base_commit ios/base.swift "let b = 1"
  merge_base
  decide
  assert_exit 0
  assert_no_markers
  assert_jq '.device_on_base == "false" and .device_on_base_note == ""'
  forget
  run_script verify.sh FEATURE_BASE_BRANCH=release/x VERIFY_DEVICE_ON_BASE=true
  assert_jq '.passed'
  assert_eq "build device lint suite test" "$(ran)" "verify with VERIFY_DEVICE_ON_BASE"
  forget
  run_script merged-suites.sh MERGED_FROM="$P" HEAD_SHA="$(git rev-parse HEAD)" BASE_BRANCH=release/x ON_FAIL=report \
    DRY_RUN=false DEVICE_ON_BASE=false
  assert_eq "device suite" "$(ran)" "merged-base-suites with DEVICE_ON_BASE=false"
  cd / || exit 1
done

case_begin "device-on-base: an early check alone is no device pass"
real_case "$SETTING" 'run_early = "echo early >> '"$(scratch_dir)"'/early"'
run_script verify.sh FEATURE_BASE_BRANCH=release/x VERIFY_STAGE=device VERIFY_EARLY=true
assert_jq '.passed'
base_commit src/y.c "int y;"
merge_base
decide
assert_exit 0
assert_no_markers
assert_context_contains "an early check doesn't count"
cd / || exit 1

finish

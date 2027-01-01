#!/usr/bin/env bash
# device-pending.sh (#4117): is verify-device still to run on HEAD? A stub verify override in
# the repo layer prints a canned result for most cases; the last ones run the real verify.sh
# and `conductor pipeline verify --stage device --defer` in a command-mode scratch repo.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# new_case — a scratch repo with one commit, cd'd into, and a repo layer whose verify.sh logs
# its VERIFY_STAGE and VERIFY_DEFER and prints $STUB_RESULT (raw, so a case can print garbage).
new_case() {
  repo=$(scratch_repo)
  need_path "$repo" "new_case: repo"
  commit_file "$repo" a.txt a init
  cd "$repo" || die "cd failed"
  layer=$(scratch_dir)
  mkdir -p "$layer/scripts"
  cat > "$layer/scripts/verify.sh" <<'STUB'
#!/usr/bin/env bash
echo "${VERIFY_STAGE:-} ${VERIFY_DEFER:-}" >> "$STUB_LOG"
printf '%s\n' "$STUB_RESULT"
STUB
  log="$layer/calls"
}
# result MARKERS(JSON) STAGES(JSON) — a FLOW_OUTPUT block holding a device result.
result() {
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' \
    "$(jq -cn --argjson m "$1" --argjson s "$2" \
      '{markers: $m, context: "PASS", passed: ($m | index("has_failures") | not), checks: [],
        failures: [], failure_count: 0, stage: "device", stages: $s}')"
}
pending() { # [ENV=VAL...]
  run_script device-pending.sh "CONDUCTOR_PIPELINE_BASE=$(dirname "$SCRIPTS")" \
    "CONDUCTOR_PIPELINE_REPO=$layer" "STUB_LOG=$log" "$@"
}

SHA=0123456789abcdef0123456789abcdef01234567

case_begin "device-pending: a deferred result is pending and names the commit it last passed at"
new_case
deferred_stages='[{"stage":"device","status":"deferred","seconds":0,"passed_on":"'$SHA'"}]'
pending "STUB_RESULT=$(result '["device_pending"]' "$deferred_stages")"
assert_exit 0
assert_marker device_pending
assert_context_contains "last passed at 0123456789ab"
assert_jq ".device_pending_head == \"$(git rev-parse HEAD)\""
assert_eq "device true" "$(cat "$log")" "verify's stage and defer"

case_begin "device-pending: a deferred result with no earlier pass says so"
new_case
pending "STUB_RESULT=$(result '["device_pending"]' '[{"stage":"device","status":"deferred","seconds":0}]')"
assert_marker device_pending
assert_context_contains "hasn't passed on this branch yet"

case_begin "device-pending: a pass, a skip or nothing to run is not pending"
new_case
for stages in '[{"stage":"device","status":"pass","seconds":3}]' \
  "[{\"stage\":\"device\",\"status\":\"pass\",\"seconds\":0,\"note\":\"skipped: files unchanged since it passed at 0123456789ab\",\"passed_on\":\"$SHA\"}]" \
  '[{"stage":"device","status":"pass","seconds":0,"note":"nothing to run"}]'; do
  pending "STUB_RESULT=$(result '[]' "$stages")"
  assert_exit 0
  assert_no_markers
done
assert_context_contains "nothing to run"

case_begin "device-pending: an override that ignores VERIFY_DEFER and fails is pending"
new_case
pending "STUB_RESULT=$(result '["has_failures"]' '[{"stage":"device","status":"fail","seconds":9}]')"
assert_exit 0
assert_marker device_pending
assert_context_contains "verify-device failed"

case_begin "device-pending: a result that can't be read is pending"
new_case
pending "STUB_RESULT=not json at all"
assert_exit 0
assert_marker device_pending
assert_context_contains "could not be read"

case_begin "device-pending: a result that can't be read names the last line verify wrote to stderr"
new_case
cat > "$layer/scripts/verify.sh" <<'STUB'
#!/usr/bin/env bash
echo "first line" >&2
echo "no pipeline verify --defer (conductor older than 0.39.0)" >&2
echo "not json"
STUB
pending
assert_exit 0
assert_marker device_pending
assert_context_contains "verify said: no pipeline verify --defer"

case_begin "device-pending: verify's progress lines aren't quoted as the reason, but are passed on (#4329)"
new_case
cat > "$layer/scripts/verify.sh" <<'STUB'
#!/usr/bin/env bash
echo "the device is not connected" >&2
echo '<<<PROGRESS>>> {"doing":"UI tests","done":1,"total":2}' >&2
echo "not json"
STUB
pending
assert_exit 0
assert_marker device_pending
assert_context_contains "(verify said: the device is not connected)"
assert_stderr_contains '<<<PROGRESS>>> {"doing":"UI tests","done":1,"total":2}'

case_begin "device-pending: a dry run checks nothing"
new_case
pending "STUB_RESULT=$(result '["device_pending"]' '[]')" DRY_RUN=true
assert_exit 0
assert_no_markers
[ ! -f "$log" ] || fail "verify ran in a dry run"

# --- the real runner ---------------------------------------------------------------------

if [ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ]; then
  case_begin "device-pending: with the real runner a changed device file is pending until it passes"
  repo=$(scratch_repo)
  runs=$(scratch_dir)/device-runs
  commit_file "$repo" src/app.swift "let x = 1" init
  commit_file "$repo" .conductor/verify.toml "[commands]
device = [\"sh dev.sh\"]" config
  commit_file "$repo" dev.sh "echo ran >> $runs" script
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" src/app.swift "let x = 2" change
  cd "$repo" || die "cd failed"
  run_script device-pending.sh FEATURE_BASE_BRANCH=main
  assert_exit 0
  assert_marker device_pending
  assert_context_contains "hasn't passed on this branch yet"
  [ ! -f "$runs" ] || fail "the device check ran while deferred"
  # The approval-time run passes it; then nothing is pending.
  run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=device
  assert_jq '.passed'
  assert_eq "1" "$(wc -l < "$runs" | tr -d ' ')" "device runs"
  run_script device-pending.sh FEATURE_BASE_BRANCH=main
  assert_no_markers
  # A review fix to a covered file makes it pending again, naming the pass.
  passed=$(git rev-parse HEAD)
  commit_file "$repo" src/app.swift "let x = 3" "review fix"
  run_script device-pending.sh FEATURE_BASE_BRANCH=main
  assert_marker device_pending
  assert_context_contains "last passed at ${passed:0:12}"
  assert_eq "1" "$(wc -l < "$runs" | tr -d ' ')" "device runs"
  cd / || exit 1

  case_begin "device-pending: after an early check passed the same commit is pending, after run passed it isn't (#4470)"
  repo=$(scratch_repo)
  runs=$(scratch_dir)/device-runs
  commit_file "$repo" src/app.swift "let x = 1" init
  commit_file "$repo" .conductor/verify.toml '[commands]
test = ["true"]

[[test_when]]
paths = ["src/**"]
stage = "device"
run = "sh dev.sh full"
run_early = "sh dev.sh early"' config
  commit_file "$repo" dev.sh "echo \$1 >> $runs" script
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" src/app.swift "let x = 2" change
  cd "$repo" || die "cd failed"
  # ticket-to-pr's first verify: the early check, a pass that is still pending.
  run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=device VERIFY_EARLY=true
  assert_jq '.passed'
  assert_marker device_pending
  assert_jq '.stages[0].status == "deferred"'
  assert_eq "early" "$(cat "$runs")" "the early check ran, not run"
  run_script device-pending.sh FEATURE_BASE_BRANCH=main
  assert_exit 0
  assert_marker device_pending
  assert_eq "early" "$(cat "$runs")" "device-pending ran nothing"
  # verify-at-approval's run: `run`, remembered; then nothing is pending on the same commit.
  run_script verify.sh FEATURE_BASE_BRANCH=main VERIFY_STAGE=device
  assert_jq '.passed'
  assert_eq "early full" "$(tr '\n' ' ' < "$runs" | sed 's/ $//')" "device runs"
  run_script device-pending.sh FEATURE_BASE_BRANCH=main
  assert_no_markers
  cd / || exit 1

  case_begin "device-pending: a repo without device checks is never pending"
  repo=$(scratch_repo)
  commit_file "$repo" src/app.swift "let x = 1" init
  commit_file "$repo" .conductor/verify.toml '[commands]
test = ["true"]' config
  git -C "$repo" checkout -q -b feature
  commit_file "$repo" src/app.swift "let x = 2" change
  cd "$repo" || die "cd failed"
  run_script device-pending.sh FEATURE_BASE_BRANCH=main
  assert_exit 0
  assert_no_markers
  assert_context_contains "nothing to run"
  cd / || exit 1
fi

finish

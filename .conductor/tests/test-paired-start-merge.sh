#!/usr/bin/env bash
# The end of paired-start (#4389): paired-start-gate-info.sh (the head the person approves and what
# the prompt says), paired-start-merge.sh (only that head is merged; another one asks again) and
# paired-start-queue.sh (the printed queue command, without umbrella or queued issues, in the order
# of the blocked-by links). `gh`, `conductor` and the base's squash-merge are stubs. Not in the
# pipeline base, like the scripts.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

export GH_RETRY_DELAYS=0
APPROVED=1111111111111111111111111111111111111111
MOVED=2222222222222222222222222222222222222222

BIN=$(scratch_dir)
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
echo "gh $*" >> "$STUB_DIR/calls"
args="$*"
case "$*" in
  "pr view 77 --repo acme/host --json "*) cat "$STUB_DIR/pr.json" ;;
  "pr checks 77 --repo acme/host --required "*) cat "$STUB_DIR/checks.json" ;;
  "issue list --repo acme/host --milestone 0.46.0 --state open "*) cat "$STUB_DIR/issues.json" ;;
  *"repos/acme/host/issues/"*"/dependencies/blocked_by"*)
    n="${args##*/issues/}"
    n="${n%%/*}"
    cat "$STUB_DIR/blocked-$n.json" 2>/dev/null || echo '[]' ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
cat > "$BIN/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $*" >> "$STUB_DIR/calls"
case "$*" in
  "tickets sync host" | "tickets sync runkon") ;;
  "queue status --json") cat "$STUB_DIR/queue.json" ;;
  "queue add "*) echo "conductor stub: the script queued something" >&2; exit 1 ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh" "$BIN/conductor"

# The merge script beside a stub of the base's squash-merge.
MERGE_DIR=$(scratch_dir)
cp "$SCRIPTS/lib-path.sh" "$SCRIPTS/lib-gh-retry.sh" "$SCRIPTS/lib-paired-release.sh" \
  "$SCRIPTS/paired-start-merge.sh" "$MERGE_DIR/"
cat > "$MERGE_DIR/squash-merge.sh" <<'STUB'
echo "merge $PR_NUMBER $HEAD_SHA $BASE_BRANCH [$LINKED_ISSUES] $ON_REFUSED $DRY_RUN" >> "$STUB_DIR/calls"
STUB

setup() {
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  WT=$(scratch_repo)
  commit_file "$WT" a.txt a init
  cd "$WT" || die "cd failed"
  echo '[{"name": "Test", "bucket": "pass", "link": ""}]' > "$STUB_DIR/checks.json"
}
calls() {
  touch "$STUB_DIR/calls"
  grep -c -- "$1" "$STUB_DIR/calls" || true
}
pr_at() { printf '{"state": "%s", "headRefOid": "%s", "url": "https://example.test/77"}\n' "$1" "$2" > "$STUB_DIR/pr.json"; }
merge() { # [ENV=VAL...]
  SCRIPTS="$MERGE_DIR" run_script paired-start-merge.sh PATH="$BIN:$PATH" PR_NUMBER=77 APPROVED_HEAD="$APPROVED" \
    HOST_REPO=acme/host HOST_VERSION=0.46.0 DRY_RUN=false "$@"
}
gate_info() { # [ENV=VAL...]
  run_script paired-start-gate-info.sh PATH="$BIN:$PATH" PR_NUMBER=77 PR_URL=https://example.test/77 \
    HOST_REPO=acme/host HOST_VERSION=0.46.0 AGENT_LINES=0 SCHEMA_RAISED="" GOLDEN_FILES="" DRY_RUN=false "$@"
}
queue() { # [ENV=VAL...]
  run_script paired-start-queue.sh PATH="$BIN:$PATH" LIBRARY=runkon HOST_REPO=acme/host HOST_VERSION=0.46.0 \
    REPO_NAME=host DRY_RUN=false "$@"
}

# ---------------------------------------------------------------- step 10

case_begin "step 10: a PR head other than the approved one isn't merged, and the gate asks again"
setup
pr_at OPEN "$MOVED"
merge
assert_exit 0
assert_marker head_moved
assert_jq '.paired_merged == "false"'
assert_eq 0 "$(calls '^merge ')" "merges"
assert_context_contains "moved from the approved 111111111111 to 222222222222"

case_begin "step 10: the approved head is squash-merged at that head"
setup
pr_at OPEN "$APPROVED"
merge
assert_exit 0
assert_no_marker head_moved
assert_jq '.paired_merged == "true"'
assert_eq "merge 77 $APPROVED release/0.46.0 [] refuse false" "$(grep '^merge ' "$STUB_DIR/calls")" "the merge"

case_begin "step 10: a PR merged before passes without another merge"
setup
pr_at MERGED "$APPROVED"
merge
assert_exit 0
assert_jq '.paired_merged == "true"'
assert_eq 0 "$(calls '^merge ')" "merges"

case_begin "step 10: the gate approves the head the PR has now, and the prompt says what changed"
setup
pr_at OPEN "$MOVED"
gate_info AGENT_LINES=42 SCHEMA_RAISED="runkon-queue schema 11 to 12" GOLDEN_FILES="core/tests/snapshots/queue.snap"
assert_exit 0
assert_jq ".paired_approved_head == \"$MOVED\""
assert_jq '.paired_gate_prompt | test("An agent changed code: 42 lines")'
assert_jq '.paired_gate_prompt | test("Schema versions raised: runkon-queue schema 11 to 12")'
assert_jq '.paired_gate_prompt | test("Golden files changed: core/tests/snapshots/queue.snap")'
assert_jq '.paired_gate_prompt | test("at 222222222222, exactly")'
gate_info
assert_jq '.paired_gate_prompt | test("No agent changed code")'
assert_jq '.paired_gate_prompt | test("No schema version is raised")'
assert_jq '.paired_gate_prompt | test("No golden file changed")'

case_begin "step 10: a failing required check refuses before the gate"
setup
pr_at OPEN "$APPROVED"
echo '[{"name": "Test", "bucket": "fail", "link": ""}]' > "$STUB_DIR/checks.json"
gate_info
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: PR #77 has failing required checks at 111111111111: Test"

# ---------------------------------------------------------------- step 11

# queue_setup — open issues #5 to #9 of milestone 0.46.0: #6 is an umbrella, #8 is queued, #9 was
# queued and merged, #5 is blocked by #7, and #7 by #9.
queue_setup() {
  setup
  cat > "$STUB_DIR/issues.json" <<'JSON'
[{"number": 5, "labels": []}, {"number": 6, "labels": [{"name": "umbrella"}]},
 {"number": 7, "labels": [{"name": "qualified"}]}, {"number": 8, "labels": []}, {"number": 9, "labels": []}]
JSON
  cat > "$STUB_DIR/queue.json" <<'JSON'
{"items": [{"repo": "host", "ticket": "8", "state": "pending"},
           {"repo": "host", "ticket": "9", "state": "merged"},
           {"repo": "other", "ticket": "5", "state": "running"}]}
JSON
  echo '[{"number": 7, "repository_url": "https://api.github.com/repos/acme/host"}]' > "$STUB_DIR/blocked-5.json"
  echo '[{"number": 9, "repository_url": "https://api.github.com/repos/acme/host"}]' > "$STUB_DIR/blocked-7.json"
}

case_begin "step 11: issues labelled umbrella or already queued aren't in the printed command"
queue_setup
queue
assert_exit 0
assert_jq '.paired_queue_command == "conductor queue add host --base release/0.46.0 #9 #7 #5"'
assert_context_contains "Left out: #6 (umbrella), #8 (queued)"
assert_stderr_contains "conductor queue add host --base release/0.46.0 #9 #7 #5"
assert_eq 1 "$(calls '^conductor tickets sync host$')" "host sync"
assert_eq 1 "$(calls '^conductor tickets sync runkon$')" "library sync"
assert_eq 0 "$(calls '^conductor queue add')" "queue add runs"

case_begin "step 11: without links the order is by number, and a cycle is broken at its lowest number, after the issues outside it"
queue_setup
rm "$STUB_DIR"/blocked-*.json
queue
assert_jq '.paired_queue_command == "conductor queue add host --base release/0.46.0 #5 #7 #9"'
echo '[{"number": 5, "repository_url": "https://api.github.com/repos/acme/host"}]' > "$STUB_DIR/blocked-7.json"
echo '[{"number": 7, "repository_url": "https://api.github.com/repos/acme/host"}]' > "$STUB_DIR/blocked-5.json"
queue
assert_exit 0
assert_jq '.paired_queue_command == "conductor queue add host --base release/0.46.0 #9 #5 #7"'
assert_stderr_contains "have a cycle; it was broken at #5"

case_begin "step 11: nothing left to queue prints no command"
queue_setup
echo '[{"number": 6, "labels": [{"name": "umbrella"}]}, {"number": 8, "labels": []}]' > "$STUB_DIR/issues.json"
queue
assert_exit 0
assert_jq '.paired_queue_command == ""'
assert_context_contains "No open issue of milestone 0.46.0 is left to queue"

finish

#!/usr/bin/env bash
# paired-start-check.sh (#4389): what lets a paired milestone start, each reason that refuses it,
# all of them at once, and a failed gh call as a reason. `gh` is a stub that answers from files;
# conductor's database is a fixture. Not in the pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"
export GH_RETRY_DELAYS=0

BIN=$(scratch_dir)
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
# Answers from $GH_DIR. A `fail` file holds a pattern: a call that matches it fails.
echo "gh $*" >> "$GH_DIR/calls"
if [ -f "$GH_DIR/fail" ] && [[ "$*" == *"$(cat "$GH_DIR/fail")"* ]]; then
  echo "gh stub: HTTP 500 for $*" >&2
  exit 1
fi
case "$*" in
  "repo view "*) echo acme/host ;;
  *"repos/acme/host/milestones"*) cat "$GH_DIR/host_milestones.json" ;;
  *"repos/acme/runkon/milestones"*) cat "$GH_DIR/library_milestones.json" ;;
  "issue list --repo acme/runkon "*) cat "$GH_DIR/library_issues.json" ;;
  *"repos/acme/runkon/issues/"*"/dependencies/blocking"*)
    args="$*"
    n="${args##*/issues/}"
    n="${n%%/*}"
    cat "$GH_DIR/blocking-$n.json" 2>/dev/null || echo '[]' ;;
  *"repos/acme/host/contents/Cargo.toml?ref="*)
    args="$*"
    ref="${args##*ref=}"
    ref="${ref//\//_}"
    if [ -f "$GH_DIR/toml-$ref" ]; then cat "$GH_DIR/toml-$ref"; else echo "gh: Not Found (HTTP 404)" >&2; exit 1; fi ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh"

PLAIN_TOML='[workspace]
members = ["core"]'
PATCHED_TOML='[workspace]
members = ["core"]

[patch.crates-io]
runkon-flow = { git = "https://github.com/acme/runkon", branch = "release/0.27.0-alpha" }'

# blocks N TITLE [REPO] — library issue N blocks host issue 900 in the milestone TITLE.
blocks() {
  printf '[{"number": 900, "repository_url": "https://api.github.com/repos/%s", "milestone": {"title": "%s"}}]\n' \
    "${3:-acme/host}" "$2" > "$GH_DIR/blocking-$1.json"
}

# setup — a pairing that may start: #11 used by host issue #900, #12 labelled no-host-use, both
# open; main without a patch; no release branch yet.
setup() {
  GH_DIR=$(scratch_dir)
  export GH_DIR
  HOME_DIR=$(scratch_dir)
  LIB_DIR=$(scratch_dir)
  sqlite3 "$HOME_DIR/conductor.db" "CREATE TABLE repos (id TEXT, slug TEXT, local_path TEXT, remote_url TEXT);
    INSERT INTO repos VALUES ('r1', 'runkon', '$LIB_DIR', 'https://github.com/acme/runkon.git');" || die "sqlite3 failed"
  WT=$(scratch_repo)
  commit_file "$WT" a.txt a init
  cd "$WT" || die "cd failed"
  echo '[{"title": "0.46.0", "state": "open", "description": "Pairs with runkon 0.27.0-alpha."}]' > "$GH_DIR/host_milestones.json"
  echo '[{"title": "0.27.0-alpha", "state": "open", "description": ""}]' > "$GH_DIR/library_milestones.json"
  cat > "$GH_DIR/library_issues.json" <<'JSON'
[{"number": 11, "title": "a feature", "state": "OPEN", "labels": [{"name": "qualified"}]},
 {"number": 12, "title": "CI only", "state": "OPEN", "labels": [{"name": "no-host-use"}]}]
JSON
  blocks 11 0.46.0
  printf '%s\n' "$PLAIN_TOML" > "$GH_DIR/toml-main"
}

# add_issue JSON — adds an issue to the library milestone.
add_issue() {
  jq --argjson i "$1" '. + [$i]' "$GH_DIR/library_issues.json" > "$GH_DIR/issues.tmp" \
    && mv "$GH_DIR/issues.tmp" "$GH_DIR/library_issues.json" || die "jq failed"
}

check() { # [ENV=VAL...]
  run_script paired-start-check.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$HOME_DIR" LIBRARY=runkon \
    LIBRARY_VERSION=0.27.0-alpha HOST_VERSION=0.46.0 "$@"
}
# assert_refused TEXT — refused on purpose, with TEXT among the reasons.
assert_refused() {
  assert_exit 1
  assert_stderr_contains "FLOW_STOP: paired release: "
  assert_stderr_contains "$1"
}

case_begin "a pairing that may start passes and exports what the later steps take"
setup
check
assert_exit 0
assert_no_markers
assert_jq '.paired_library == "runkon" and .paired_library_version == "0.27.0-alpha" and .paired_host_version == "0.46.0"'
assert_jq '.paired_library_repo == "acme/runkon" and .paired_host_repo == "acme/host"'
assert_jq ".paired_library_path == \"$LIB_DIR\""
assert_jq '.paired_links == "runkon#11 by #900" and .paired_switched == "false"'
assert_context_contains "No host use: #12 CI only (no-host-use)"

case_begin "an open umbrella and an issue closed as not planned need no host, and the result says why"
setup
add_issue '{"number": 13, "title": "events channel", "state": "OPEN", "labels": [{"name": "umbrella"}]}'
add_issue '{"number": 14, "title": "a script waits", "state": "CLOSED", "stateReason": "NOT_PLANNED", "labels": []}'
check
assert_exit 0
assert_context_contains "No host use: #12 CI only (no-host-use), #13 events channel (umbrella), #14 a script waits (not planned)"
assert_jq '.paired_links == "runkon#11 by #900"'

case_begin "an issue closed as completed, or open without a label, still needs a host"
setup
add_issue '{"number": 15, "title": "done work", "state": "CLOSED", "stateReason": "COMPLETED", "labels": []}'
check
assert_refused "no issue in milestone 0.46.0 is blocked by: runkon#15 done work (link the host issue that needs it as blocked by it, or label it no-host-use)"
setup
add_issue '{"number": 16, "title": "open work", "state": "OPEN", "labels": [{"name": "qualified"}]}'
check
assert_refused "no issue in milestone 0.46.0 is blocked by: runkon#16 open work (link the host issue that needs it as blocked by it, or label it no-host-use)"

case_begin "an umbrella's parts are still checked"
setup
add_issue '{"number": 13, "title": "events channel", "state": "OPEN", "labels": [{"name": "umbrella"}]}'
add_issue '{"number": 17, "title": "a part", "state": "OPEN", "labels": [{"name": "qualified"}]}'
check
assert_refused "no issue in milestone 0.46.0 is blocked by: runkon#17 a part"
case "$STDERR" in *"runkon#13"*) fail "the umbrella #13 is a reason: $STDERR" ;; esac
blocks 17 0.46.0
check
assert_exit 0

case_begin "step 1 reason: a missing host milestone refuses"
setup
echo '[{"title": "0.45.0", "state": "open", "description": "Pairs with runkon 0.27.0-alpha."}]' > "$GH_DIR/host_milestones.json"
check
assert_refused "acme/host has no milestone 0.46.0"

case_begin "step 1 reason: a missing library milestone refuses"
setup
echo '[]' > "$GH_DIR/library_milestones.json"
check
assert_refused "acme/runkon has no milestone 0.27.0-alpha"

case_begin "step 1 reason: a closed milestone refuses, on either side"
setup
echo '[{"title": "0.46.0", "state": "closed", "description": "Pairs with runkon 0.27.0-alpha."}]' > "$GH_DIR/host_milestones.json"
check
assert_refused "acme/host's milestone 0.46.0 is closed, not open"
setup
echo '[{"title": "0.27.0-alpha", "state": "closed", "description": ""}]' > "$GH_DIR/library_milestones.json"
check
assert_refused "acme/runkon's milestone 0.27.0-alpha is closed, not open"

case_begin "step 1 reason: a host milestone that doesn't say what it pairs with refuses"
setup
echo '[{"title": "0.46.0", "state": "open", "description": "Pairs with runkon 0.27.0-alpha.1."}]' > "$GH_DIR/host_milestones.json"
check
assert_refused "the description of milestone 0.46.0 doesn't say 'Pairs with runkon 0.27.0-alpha'"

case_begin "step 1 reason: a library issue no host issue is blocked by refuses, and no-host-use excuses one"
setup
echo '[]' > "$GH_DIR/blocking-11.json"
check
assert_refused "no issue in milestone 0.46.0 is blocked by: runkon#11 a feature"
case "$STDERR" in *"runkon#12"*) fail "the no-host-use issue #12 is a reason: $STDERR" ;; esac
blocks 11 0.47.0
check
assert_refused "runkon#11 a feature"
blocks 11 0.46.0 acme/other
check
assert_refused "runkon#11 a feature"

case_begin "step 1 reason: a [patch] section on the host's main refuses"
setup
printf '%s\n' "$PATCHED_TOML" > "$GH_DIR/toml-main"
check
assert_refused "acme/host's main has a [patch] section in Cargo.toml"

case_begin "step 1 reason: an empty or invalid version refuses before anything is read from GitHub"
setup
check LIBRARY_VERSION=""
assert_refused "library_version is empty"
check HOST_VERSION=
assert_refused "host_version is empty"
check HOST_VERSION=next
assert_refused "host_version 'next' is not a version"
[ ! -f "$GH_DIR/calls" ] || fail "gh was called: $(cat "$GH_DIR/calls")"

case_begin "step 1 reason: a library conductor doesn't know refuses"
setup
check LIBRARY=other
assert_refused "other is not a repo registered with conductor"

case_begin "step 1: every reason is listed together"
setup
echo '[{"title": "0.46.0", "state": "closed", "description": "Paired with nothing."}]' > "$GH_DIR/host_milestones.json"
echo '[]' > "$GH_DIR/library_milestones.json"
echo '[]' > "$GH_DIR/blocking-11.json"
printf '%s\n' "$PATCHED_TOML" > "$GH_DIR/toml-main"
check
assert_exit 1
last=$(printf '%s\n' "$STDERR" | tail -n 1)
for want in "acme/host's milestone 0.46.0 is closed" "doesn't say 'Pairs with runkon 0.27.0-alpha'" \
  "acme/runkon has no milestone 0.27.0-alpha" "runkon#11 a feature" "acme/host's main has a [patch] section"; do
  case "$last" in
    "FLOW_STOP: "*"$want"*) ;;
    *) fail "the last line lacks [$want]: $last" ;;
  esac
done

case_begin "step 1: a failed gh call is a reason, never a pass"
for call in "repos/acme/host/milestones" "repos/acme/runkon/milestones" "issue list --repo acme/runkon" \
  "dependencies/blocking" "contents/Cargo.toml?ref=main" "contents/Cargo.toml?ref=release/0.46.0" "repo view"; do
  setup
  printf '%s' "$call" > "$GH_DIR/fail"
  check
  assert_refused "HTTP 500"
done

case_begin "step 1: a host main without Cargo.toml is a reason too"
setup
rm "$GH_DIR/toml-main"
check
assert_refused "could not read Cargo.toml on acme/host's main"

case_begin "step 1: a release branch that already takes the library's branch sets already_switched"
setup
printf '%s\n' "$PATCHED_TOML" > "$GH_DIR/toml-release_0.46.0"
check
assert_exit 0
assert_marker already_switched
assert_jq '.paired_switched == "true"'
assert_context_contains "only the queue command is left"

case_begin "step 1: a release branch on another library branch, or none, isn't switched"
setup
printf '%s\n' "$PATCHED_TOML" | sed 's/0.27.0-alpha/0.26.0-alpha/' > "$GH_DIR/toml-release_0.46.0"
check
assert_exit 0
assert_no_marker already_switched
setup
printf '%s\n' "$PLAIN_TOML" > "$GH_DIR/toml-release_0.46.0"
check
assert_exit 0
assert_no_marker already_switched

finish

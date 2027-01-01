#!/usr/bin/env bash
# paired-check.sh (#4288): what lets a library milestone be released with a host milestone, and
# each reason that refuses it. `gh` is a stub that answers from files; conductor's database is a
# fixture. Not in the pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v sqlite3 >/dev/null 2>&1 || die "sqlite3 is required"
export GH_RETRY_DELAYS=0

BIN=$(scratch_dir)
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
# Answers from $GH_DIR. A `fail` file holds a pattern: a call that matches it fails.
if [ -f "$GH_DIR/fail" ] && [[ "$*" == *"$(cat "$GH_DIR/fail")"* ]]; then
  echo "gh stub: HTTP 404 for $*" >&2
  exit 1
fi
case "$*" in
  "repo view "*) echo acme/host ;;
  *"repos/acme/host/milestones"*) cat "$GH_DIR/milestones.json" ;;
  "issue list --repo acme/host "*) cat "$GH_DIR/host_issues.json" ;;
  "issue list --repo acme/runkon "*) cat "$GH_DIR/library_issues.json" ;;
  "pr list --repo acme/host --base release/0.42.0 "*) cat "$GH_DIR/prs.json" ;;
  *"repos/acme/runkon/issues/"*"/dependencies/blocking"*)
    args="$*" # ${*##…} would cut each argument by itself
    n="${args##*/issues/}"
    n="${n%%/*}"
    cat "$GH_DIR/blocking-$n.json" 2>/dev/null || echo '[]' ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh"

# blocks N TITLE [REPO] — library issue N blocks host issue 900 in the milestone TITLE.
blocks() {
  printf '[{"number": 900, "repository_url": "https://api.github.com/repos/%s", "milestone": {"title": "%s"}}]\n' \
    "${3:-acme/host}" "$2" > "$GH_DIR/blocking-$1.json"
}

# setup — a pairing that passes: #11 used by a host issue, #12 labelled no-host-use.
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
  echo '[{"title": "0.42.0", "description": "Paired releases. Pairs with runkon 0.24.0-alpha: validated here."}]' > "$GH_DIR/milestones.json"
  echo '[]' > "$GH_DIR/host_issues.json"
  echo '[]' > "$GH_DIR/prs.json"
  cat > "$GH_DIR/library_issues.json" <<'JSON'
[{"number": 11, "title": "a feature", "state": "CLOSED", "labels": [{"name": "qualified"}]},
 {"number": 12, "title": "CI only", "state": "CLOSED", "labels": [{"name": "no-host-use"}]}]
JSON
  blocks 11 0.42.0
}

# add_issue JSON — adds an issue to the library milestone.
add_issue() {
  jq --argjson i "$1" '. + [$i]' "$GH_DIR/library_issues.json" > "$GH_DIR/issues.tmp" \
    && mv "$GH_DIR/issues.tmp" "$GH_DIR/library_issues.json" || die "jq failed"
}

# check [ENV=VAL...] — run the script with the usual inputs; a later value wins.
check() {
  run_script paired-check.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$HOME_DIR" LIBRARY=runkon \
    LIBRARY_VERSION=0.24.0-alpha HOST_VERSION=0.42.0 ALLOW_UNVALIDATED="" BASE_BRANCH=release/0.42.0 "$@"
}

case_begin "a paired milestone passes, with a no-host-use issue, and exports what the later steps take"
setup
check
assert_exit 0
assert_context_contains "runkon#11 by #900"
assert_context_contains "No host use: #12 CI only (no-host-use)"
assert_jq '.paired_library == "runkon" and .paired_library_version == "0.24.0-alpha"'
assert_jq '.paired_library_repo == "acme/runkon" and .paired_host_repo == "acme/host" and .paired_host_version == "0.42.0"'
assert_jq ".paired_library_path == \"$LIB_DIR\" and .paired_allow == \"\""

case_begin "an open umbrella and an issue closed as not planned need no host, and the result says why"
setup
add_issue '{"number": 13, "title": "events channel", "state": "OPEN", "labels": [{"name": "umbrella"}]}'
add_issue '{"number": 14, "title": "a script waits", "state": "CLOSED", "stateReason": "NOT_PLANNED", "labels": []}'
check
assert_exit 0
assert_context_contains "No host use: #12 CI only (no-host-use), #13 events channel (umbrella), #14 a script waits (not planned)"
assert_context_contains "Warning: still open in runkon, so its own release will refuse: #13 events channel"
assert_stderr_contains "has open issues, which its own release will refuse: #13 events channel"

case_begin "an issue closed as completed, or open without a label, still needs a host"
setup
add_issue '{"number": 15, "title": "done work", "state": "CLOSED", "stateReason": "COMPLETED", "labels": []}'
check
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: "
assert_stderr_contains "no issue in milestone 0.42.0 is blocked by: runkon#15 done work (link one, label it no-host-use, or pass it in allow_unvalidated)"
setup
add_issue '{"number": 16, "title": "open work", "state": "OPEN", "labels": [{"name": "qualified"}]}'
check
assert_exit 1
assert_stderr_contains "no issue in milestone 0.42.0 is blocked by: runkon#16 open work (link one, label it no-host-use, or pass it in allow_unvalidated)"

case_begin "an umbrella's parts are still checked"
setup
add_issue '{"number": 13, "title": "events channel", "state": "OPEN", "labels": [{"name": "umbrella"}]}'
add_issue '{"number": 17, "title": "a part", "state": "CLOSED", "stateReason": "COMPLETED", "labels": [{"name": "qualified"}]}'
check
assert_exit 1
assert_stderr_contains "no issue in milestone 0.42.0 is blocked by: runkon#17 a part"
case "$STDERR" in *"runkon#13"*) fail "the umbrella #13 is a reason: $STDERR" ;; esac
blocks 17 0.42.0
check
assert_exit 0

case_begin "host_version defaults to the base branch's, and the library to runkon"
setup
check HOST_VERSION= LIBRARY=""
assert_exit 0
assert_jq '.paired_host_version == "0.42.0" and .paired_library == "runkon"'

case_begin "an issue no host issue uses refuses"
setup
echo '[]' > "$GH_DIR/blocking-11.json"
check
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: "
assert_stderr_contains "no issue in milestone 0.42.0 is blocked by: runkon#11 a feature"

case_begin "a host issue in another milestone or another repo doesn't count"
setup
blocks 11 0.43.0
check
assert_exit 1
assert_stderr_contains "runkon#11 a feature"
blocks 11 0.42.0 acme/other
check
assert_exit 1
assert_stderr_contains "runkon#11 a feature"

case_begin "allow_unvalidated lets the named issue through"
setup
echo '[]' > "$GH_DIR/blocking-11.json"
check ALLOW_UNVALIDATED="#11,"
assert_exit 0
assert_context_contains "Released before a host uses it (allow_unvalidated): #11 a feature"
assert_jq '.paired_allow == "11"'

case_begin "allow_unvalidated refuses a number outside the milestone and a word"
setup
check ALLOW_UNVALIDATED="99"
assert_exit 1
assert_stderr_contains "allow_unvalidated names #99"
check ALLOW_UNVALIDATED="all"
assert_exit 1
assert_stderr_contains "not an issue number: all"

case_begin "an open host issue refuses, also with allow_unvalidated"
setup
echo '[{"number": 5, "title": "not done"}]' > "$GH_DIR/host_issues.json"
check
assert_exit 1
assert_stderr_contains "milestone 0.42.0 has open issues: #5 not done"
check ALLOW_UNVALIDATED="11"
assert_exit 1
assert_stderr_contains "milestone 0.42.0 has open issues: #5 not done"

case_begin "an open PR into the host's release branch refuses, also with allow_unvalidated"
setup
echo '[{"number": 6, "title": "late work"}]' > "$GH_DIR/prs.json"
check
assert_exit 1
assert_stderr_contains "PRs are open into release/0.42.0: #6 late work"
check ALLOW_UNVALIDATED="11"
assert_exit 1
assert_stderr_contains "PRs are open into release/0.42.0: #6 late work"

case_begin "every reason is reported at once"
setup
echo '[]' > "$GH_DIR/blocking-11.json"
echo '[{"number": 5, "title": "not done"}]' > "$GH_DIR/host_issues.json"
echo '[{"number": 6, "title": "late work"}]' > "$GH_DIR/prs.json"
check
assert_exit 1
last=$(printf '%s\n' "$STDERR" | tail -n 1)
case "$last" in
  "FLOW_STOP: "*"#5 not done"*"#6 late work"*"runkon#11"*) ;;
  *) fail "the last line lacks a reason: $last" ;;
esac

case_begin "a milestone that doesn't say what it pairs with refuses"
setup
echo '[{"title": "0.42.0", "description": "Pairs with runkon 0.24.0-alpha.1."}]' > "$GH_DIR/milestones.json"
check
assert_exit 1
assert_stderr_contains "doesn't say 'Pairs with runkon 0.24.0-alpha'"
echo '[{"title": "0.42.0", "description": "Pairs with runkon 0.24.0-alpha."}]' > "$GH_DIR/milestones.json"
check
assert_exit 0

case_begin "a missing host milestone refuses"
setup
echo '[{"title": "0.41.0", "description": ""}]' > "$GH_DIR/milestones.json"
check
assert_exit 1
assert_stderr_contains "acme/host has no milestone 0.42.0"

case_begin "a failed gh call is a reason, never a pass"
for call in "milestones" "issue list --repo acme/host" "issue list --repo acme/runkon" "pr list" "dependencies/blocking" "repo view"; do
  setup
  printf '%s' "$call" > "$GH_DIR/fail"
  check
  assert_exit 1
  assert_stderr_contains "FLOW_STOP: paired release: "
  assert_stderr_contains "HTTP 404"
done

case_begin "an open library issue is only a warning"
setup
echo '[{"number": 11, "title": "a feature", "state": "OPEN", "labels": []}]' > "$GH_DIR/library_issues.json"
check
assert_exit 0
assert_context_contains "Warning: still open in runkon"

case_begin "an empty library milestone refuses"
setup
echo '[]' > "$GH_DIR/library_issues.json"
check
assert_exit 1
assert_stderr_contains "milestone 0.24.0-alpha has no issues"

case_begin "the versions are checked before anything is read from GitHub"
setup
check LIBRARY_VERSION=""
assert_exit 1
assert_stderr_contains "library_version is empty"
check LIBRARY_VERSION="next"
assert_exit 1
assert_stderr_contains "'next' is not a version"
check HOST_VERSION=0.43.0
assert_exit 1
assert_stderr_contains "host_version 0.43.0 doesn't match the run's base branch release/0.42.0"
check BASE_BRANCH=main
assert_exit 1
assert_stderr_contains "the run's base branch is 'main'"

case_begin "a library conductor doesn't know refuses"
setup
check LIBRARY=other
assert_exit 1
assert_stderr_contains "other is not a repo registered with conductor"

case_begin "the worktree host-release needs refuses"
setup
d="$(scratch_dir)/chore-release-0.42.0"
git clone -q "$WT" "$d" 2>/dev/null || die "clone failed"
cd "$d" || die "cd failed"
check
assert_exit 1
assert_stderr_contains "start paired-release in chore-paired-0.42.0"

finish

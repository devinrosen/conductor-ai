#!/usr/bin/env bash
# push-and-pr.sh with real git against a local bare origin and a stub gh (#3586): a PR
# created from a built body or --fill always gets --title, the ticket link, an existing PR,
# and whether the step created the PR (#3629: the pr_created marker and field).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# The built body comes from pr-body.sh, a wrapper around `conductor pipeline pr-body` (#3708).
[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

OLDEST="feat(x): oldest subject"
URL="https://github.com/o/r/pull/7"

# Stub gh, driven by files in $GH_STUB_DIR:
#   calls         every call, one line each
#   create_args   the arguments of the last `gh pr create`, one per line
#   created_body  a copy of its --body-file (the script deletes its temp file on exit)
#   body          the PR's current body (`gh pr view --json body`)
#   edited        the body `gh pr edit --body-file -` received
#   create.exists / create.fail / edit.fail   make that call fail
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="$GH_STUB_DIR"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "pr create")
    shift 2
    : > "$d/create_args"
    : > "$d/body"
    while [ $# -gt 0 ]; do
      printf '%s\n' "$1" >> "$d/create_args"
      if [ "$1" = "--body-file" ]; then
        cp "$2" "$d/created_body"
        cp "$2" "$d/body"
      fi
      shift
    done
    if [ -e "$d/create.exists" ]; then
      echo 'a pull request for branch "feature" into branch "main" already exists:' >&2
      exit 1
    fi
    if [ -e "$d/create.fail" ]; then
      echo "gh stub: HTTP 422 validation failed" >&2
      exit 1
    fi
    echo "https://github.com/o/r/pull/7"
    ;;
  "pr view")
    case "$*" in
      *"--json url"*) echo "https://github.com/o/r/pull/7" ;;
      *"--json body"*) cat "$d/body" ;;
      *) echo "gh stub: unexpected pr view" >&2; exit 1 ;;
    esac
    ;;
  "pr edit")
    if [ -e "$d/edit.fail" ]; then
      echo "gh stub: HTTP 500" >&2
      exit 1
    fi
    cat > "$d/edited"
    ;;
  *)
    echo "gh stub: unexpected call: $*" >&2
    exit 1
    ;;
esac
STUB
  chmod +x "$1/bin/gh"
}

# new_case — a bare origin with main, a work clone on `feature` with two commits (oldest
# first); a fresh stub dir; cd into the work clone.
new_case() {
  local root other
  root=$(scratch_dir)
  origin="$root/origin.git"
  git init -q --bare "$origin" || die "init bare failed"
  git -C "$origin" symbolic-ref HEAD refs/heads/main
  other="$root/other"
  git clone -q "$origin" "$other" 2>/dev/null || die "clone failed"
  git -C "$other" config commit.gpgsign false
  git -C "$other" checkout -q -b main 2>/dev/null
  commit_file "$other" base.txt base "base init"
  git -C "$other" push -q origin main
  work="$root/work"
  git clone -q "$origin" "$work" 2>/dev/null || die "clone failed"
  git -C "$work" config commit.gpgsign false
  git -C "$work" checkout -q -b feature
  commit_file "$work" a.txt a "$OLDEST"
  commit_file "$work" b.txt b "fix: newer subject"
  stub="$root/stub"
  write_stub "$stub"
  cd "$work" || die "cd failed"
}

run_pap() { # [ENV=VAL...]
  run_script push-and-pr.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" \
    FEATURE_BASE_BRANCH=main GIT_PUSH_RETRY_DELAYS="" "$@"
}

has_arg() { grep -qxF -- "$1" "$stub/create_args"; }
arg_after() { awk -v f="$1" 'p { print; exit } $0 == f { p = 1 }' "$stub/create_args"; }
has_call() { grep -q -- "$1" "$stub/calls" 2>/dev/null; }

entry() {
  jq -nc --arg step "$1" --arg ctx "$2" --arg so "${3:-}" \
    '{step:$step, iteration:0, context:$ctx, markers:[]} + (if $so == "" then {} else {structured_output:$so} end)'
}
contexts() { printf '%s\n' "$@" | jq -sc .; }
PLAN='{"summary":"Plan summary text.","risks":[],"tasks":[]}'
CTX=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder.')")

case_begin "a built body creates the PR with --body-file and the oldest commit's subject as --title"
new_case
run_pap "PRIOR_CONTEXTS=$CTX"
assert_exit 0
assert_marker pr_created
assert_jq '.markers == ["pr_created"] and .pr_created == "true"'
assert_context_contains "PR created at"
has_arg --body-file || fail "pr create has no --body-file"
has_arg --fill && fail "pr create has --fill with a built body"
assert_eq "$OLDEST" "$(arg_after --title)" "--title"
assert_eq main "$(arg_after --base)" "--base"
grep -q "Plan summary text." "$stub/created_body" || fail "body lacks the plan summary"
grep -q "conductor-summary-head:" "$stub/created_body" || fail "body lacks the summary-head comment"
assert_context_contains "$URL"
assert_jq ".pr_url == \"$URL\" and .pr_number == \"7\""
assert_eq "$(git -C "$work" rev-parse HEAD)" "$(git -C "$origin" rev-parse feature 2>/dev/null)" "pushed head"

case_begin "the tests an agent listed as proof reach the PR, above the summary-head comment and the Closes line (#4365)"
source "$SCRIPTS/lib-criteria-proof.sh"
PROOF='[{"criterion":"It holds","tests":[{"file":"a.rs","name":"a::tests::holds"}]}]'
new_case
run_pap TICKET_SOURCE_ID=42 "PRIOR_CONTEXTS=$(contexts "$(entry plan x "$PLAN")" \
  "$(entry implement 'Changed the builder.' "$(jq -nc --argjson p "$PROOF" '{context: "x", proof: $p}')")")"
assert_exit 0
for f in created_body edited; do
  assert_eq "$PROOF" "$(proof_from_body "$(cat "$stub/$f")")" "the list in $f"
done
order=$(grep -oE '^(## Proof|<!-- conductor-summary-head|Closes #42)' "$stub/edited" | paste -sd '|' -)
assert_eq "## Proof|<!-- conductor-summary-head|Closes #42" "$order" "the order at the end of the body"

# --- ## Measurements (#4522) ----------------------------------------------------------------
MEAS_CRIT="The PR gives the time of the import before and after"
MEAS_PLAN=$(jq -nc --arg c "$MEAS_CRIT" '{summary: "Plan summary text.", risks: [], tasks: [],
  measurements: [{criterion: $c, command: "time ./import big.csv", commits: ["origin/main", "HEAD"]}]}')
MEAS_TAKEN=$(jq -nc --arg c "$MEAS_CRIT" '{context: "Changed the builder.", measurements: [{criterion: $c,
  command: "time ./import big.csv", commit: "before abc1234, after def5678",
  result: "| | real |\n| --- | --- |\n| before | 4.12 s |\n| after | 0.96 s |", load_avg: "before 1.9, after 2.1"}]}')
MEAS_VERIFY='{"markers":[],"context":"PASS","passed":true,"checks":[{"name":"run.sh","status":"pass","summary":"all passed"}]}'

case_begin "a plan with one measurement and an implementation that wrote it opens the PR with the section filled in"
new_case
run_pap TICKET_SOURCE_ID=42 "PRIOR_CONTEXTS=$(contexts "$(entry plan x "$MEAS_PLAN")" \
  "$(entry implement 'Changed the builder.' "$MEAS_TAKEN")" "$(entry verify PASS "$MEAS_VERIFY")")"
assert_exit 0
assert_marker pr_created
body=$(cat "$stub/created_body")
for text in "## Measurements" "**$MEAS_CRIT**" '- Command: `time ./import big.csv`' \
  '- Commit: `before abc1234, after def5678`' "- 1-minute load average: before 1.9, after 2.1" \
  "| before | 4.12 s |" "| after | 0.96 s |"; do
  grep -qF -- "$text" <<< "$body" || fail "the PR body lacks [$text]: $body"
done
grep -qF "No measurement for:" <<< "$body" && fail "the PR body names a missing measurement: $body"
order=$(grep -oE '^(## Implementation|## Measurements|## Verification)$' <<< "$body" | paste -sd '|' -)
assert_eq "## Implementation|## Measurements|## Verification" "$order" "the order of the sections"

case_begin "an entry missing after that try opens the PR with a line that names it"
new_case
run_pap "PRIOR_CONTEXTS=$(contexts "$(entry plan x "$MEAS_PLAN")" "$(entry implement 'Changed the builder.' '{"context":"c"}')" \
  "$(entry verify PASS "$MEAS_VERIFY")" "$(entry check-measurements x '{"markers":["measurements_missing"],"missing_measurements":"1. x"}')" \
  "$(entry take-measurements 'Could not take it.' '{"context":"Could not take it.","measurements":[]}')")"
assert_exit 0
assert_marker pr_created
body=$(cat "$stub/created_body")
grep -qxF "## Measurements" <<< "$body" || fail "the PR body has no ## Measurements: $body"
grep -qxF "No measurement for: $MEAS_CRIT (the plan asked for it)." <<< "$body" \
  || fail "the PR body does not name the missing measurement: $body"

case_begin "a ticket without such a criterion gives an empty list, and the PR has no \`## Measurements\` section"
new_case
run_pap "PRIOR_CONTEXTS=$(contexts "$(entry plan x '{"summary":"Plan summary text.","risks":[],"tasks":[],"measurements":[]}')" \
  "$(entry implement 'Changed the builder.' '{"context":"c"}')" "$(entry verify PASS "$MEAS_VERIFY")")"
assert_exit 0
assert_marker pr_created
grep -q "Plan summary text." "$stub/created_body" || fail "body lacks the plan summary"
grep -qF "## Measurements" "$stub/created_body" && fail "the PR body has a ## Measurements section: $(cat "$stub/created_body")"
grep -qF "No measurement for:" "$stub/created_body" && fail "the PR body names a missing measurement"

case_begin "no usable contexts falls back to --fill, still with --title"
new_case
run_pap 'PRIOR_CONTEXTS=[]'
assert_exit 0
has_arg --fill || fail "pr create has no --fill"
has_arg --body-file && fail "pr create has --body-file without contexts"
assert_eq "$OLDEST" "$(arg_after --title)" "--title"
assert_stderr_contains "no plan or implement summary"

case_begin "unparseable PRIOR_CONTEXTS warns and falls back to --fill with --title"
new_case
run_pap "PRIOR_CONTEXTS=not json"
assert_exit 0
has_arg --fill || fail "pr create has no --fill"
assert_eq "$OLDEST" "$(arg_after --title)" "--title"
assert_stderr_contains "WARNING"

case_begin "a numeric TICKET_SOURCE_ID appends Closes #N with gh pr edit"
new_case
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=42
assert_exit 0
[ -f "$stub/edited" ] || fail "gh pr edit was not called"
tail -n 1 "$stub/edited" | grep -x "Closes #42" >/dev/null || fail "edited body does not end with Closes #42"
grep -q "Plan summary text." "$stub/edited" || fail "edited body lost the plan summary"

# no_ticket_warning_absent — neither stderr nor the context carries the no-ticket warning.
no_ticket_warning_absent() {
  case "$STDERR" in
    *"no ticket linked"*) fail "stderr has the no-ticket warning: $STDERR" ;;
  esac
  assert_jq '(.context | contains("no ticket linked")) | not'
}

case_begin "a numeric TICKET_SOURCE_ID gives no no-ticket warning"
new_case
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=42
assert_exit 0
no_ticket_warning_absent

case_begin "an empty TICKET_SOURCE_ID (ticket-to-pr with no ticket) warns that the PR has no Closes line"
new_case
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=
assert_exit 0
assert_marker pr_created
assert_stderr_contains "no ticket linked: the PR has no Closes line"
assert_context_contains "PR created at"
assert_context_contains "warning: no ticket linked: the PR has no Closes line"
has_call "pr edit" && fail "gh pr edit was called"

case_begin "an unsubstituted TICKET_SOURCE_ID placeholder warns too"
new_case
run_pap "PRIOR_CONTEXTS=$CTX" 'TICKET_SOURCE_ID={{ticket_source_id}}'
assert_exit 0
assert_stderr_contains "no ticket linked: the PR has no Closes line"
assert_context_contains "warning: no ticket linked: the PR has no Closes line"
has_call "pr edit" && fail "gh pr edit was called"

case_begin "an unset TICKET_SOURCE_ID (a workflow with no ticket) gives no warning"
new_case
unset TICKET_SOURCE_ID
run_pap "PRIOR_CONTEXTS=$CTX"
assert_exit 0
no_ticket_warning_absent

case_begin "a Jira-key TICKET_SOURCE_ID gives no no-ticket warning"
new_case
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=PROJ-1
assert_exit 0
no_ticket_warning_absent

case_begin "an existing PR with an empty TICKET_SOURCE_ID gives no warning"
new_case
touch "$stub/create.exists"
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=
assert_exit 0
no_ticket_warning_absent

case_begin "a body that already links the ticket is not edited"
new_case
CTX_LINK=$(contexts "$(entry plan x "$PLAN")" "$(entry implement 'Changed the builder. Closes #42')")
run_pap "PRIOR_CONTEXTS=$CTX_LINK" TICKET_SOURCE_ID=42
assert_exit 0
has_call "pr edit" && fail "gh pr edit was called"

case_begin "a non-numeric TICKET_SOURCE_ID adds no link"
new_case
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=TKT-12
assert_exit 0
has_call "pr edit" && fail "gh pr edit was called"

case_begin "an existing PR reuses its URL and leaves the body alone"
new_case
touch "$stub/create.exists"
run_pap "PRIOR_CONTEXTS=$CTX" TICKET_SOURCE_ID=42
assert_exit 0
has_call "pr view --json url" || fail "gh pr view --json url was not called"
has_call "pr edit" && fail "gh pr edit was called"
assert_context_contains "$URL"
assert_context_contains "already open"
assert_jq ".pr_url == \"$URL\" and .pr_number == \"7\""
assert_no_marker pr_created
assert_jq '.pr_created == "false"'

case_begin "another pr create failure fails the step with gh's error"
new_case
touch "$stub/create.fail"
run_pap "PRIOR_CONTEXTS=$CTX"
assert_exit_nonzero
assert_stderr_contains "HTTP 422"

case_begin "no commits ahead of base gives no_changes and no gh call"
new_case
git -C "$work" reset -q --hard origin/main
run_pap "PRIOR_CONTEXTS=$CTX"
assert_exit 0
assert_marker no_changes
assert_no_marker pr_created
assert_jq '.pr_created == "false"'
[ ! -s "$stub/calls" ] || fail "gh was called: $(cat "$stub/calls")"

case_begin "two repo files for pr-body are named on stderr, and the PR is still created (#4127)"
new_case
twice=$(scratch_dir)
mkdir -p "$twice/scripts"
cp "$SCRIPTS/pr-body.sh" "$twice/scripts/"
cp "$SCRIPTS/pr-body.sh" "$twice/scripts/pr-body.py"
run_pap "PRIOR_CONTEXTS=$CTX" CONDUCTOR_PIPELINE_BASE="$(dirname "$SCRIPTS")" CONDUCTOR_PIPELINE_REPO="$twice"
assert_exit 0
assert_marker pr_created
assert_stderr_contains "pr-body.py"
assert_stderr_contains "pr-body.sh"
assert_stderr_contains "could not build the plan decisions"

finish

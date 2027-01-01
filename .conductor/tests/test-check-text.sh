#!/usr/bin/env bash
# lib-check-text.sh and the scripts that call it before posting (#4176): a text naming a private
# registered repo is refused and nothing is posted (create-gh-issue.sh, post-verification.sh);
# an older conductor without `github check-text` posts with a warning; any other error refuses.
# CHECK_TEXT_CONDUCTOR is a stub here: check-text itself (the names, the visibilities, the exit
# codes) is tested in Rust (conductor-core's private_names, conductor-cli's github handler).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh, driven by files in $GH_STUB_DIR:
#   calls    written: every call
#   comment  written: the body of `gh pr comment`
# `gh repo view` prints o/r, `gh api` (the PR's comments) prints [], `gh issue create` prints a URL.
write_gh_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "api "*) echo "[]"; exit 0 ;;
  "issue create") echo "https://github.com/o/r/issues/9"; exit 0 ;;
  "pr comment")
    while [ $# -gt 0 ]; do [ "$1" = "--body-file" ] && cp "$2" "$d/comment"; shift; done
    exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

# write_check_stub FILE RC [STDOUT] [STDERR] — a check-text conductor that records its arguments
# and the text in FILE.args and FILE.text, prints STDOUT and STDERR and exits RC.
write_check_stub() {
  cat > "$1" <<STUB
#!/usr/bin/env bash
echo "\$*" > "$1.args"
while [ \$# -gt 0 ]; do [ "\$1" = "--file" ] && cp "\$2" "$1.text"; shift; done
printf '%b' '${3:-}'
printf '%b' '${4:-}' >&2
exit $2
STUB
  chmod +x "$1"
}

new_case() {
  stub=$(scratch_dir)
  write_gh_stub "$stub"
  : > "$stub/calls"
  check="$stub/check-text"
}

REFUSED_OUT='match: secret-repo (slug of the private registered repo `secret-repo`)\n'
REFUSED_ERR='refused to post to o/r: the text names a private registered repo\n'

DRAFT='{"title":"Crash seen in secret-repo","labels":["bug"],"body":"It crashed in secret-repo.","context":"x"}'

run_create() {
  run_script create-gh-issue.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" \
    CHECK_TEXT_CONDUCTOR="$check" "PRIOR_OUTPUT=$DRAFT"
}

posted_issue() { grep -c '^issue create' "$stub/calls"; }

# --- create-gh-issue.sh ---

case_begin "create-gh-issue: a refused text files no issue and names the match"
new_case
write_check_stub "$check" 1 "$REFUSED_OUT" "$REFUSED_ERR"
run_create
assert_exit 1
assert_eq 0 "$(posted_issue)" "issues created"
assert_context_contains "names a private registered repo"
assert_context_contains "secret-repo"
assert_stderr_contains "match: secret-repo"
assert_eq "github check-text --file" "$(cut -d' ' -f1-3 "$check.args")" "check-text arguments"
assert_eq "yes" "$(grep -q -- '--repo o/r' "$check.args" && echo yes || echo no)" "target passed"
assert_eq "yes" "$(grep -q 'Crash seen in secret-repo' "$check.text" && grep -q 'It crashed in secret-repo.' "$check.text" && echo yes || echo no)" "title and body checked"

case_begin "create-gh-issue: an allowed text is filed"
new_case
write_check_stub "$check" 0
run_create
assert_exit 0
assert_marker issue_created
assert_eq 1 "$(posted_issue)" "issues created"

case_begin "create-gh-issue: a conductor without github check-text posts with a warning"
new_case
write_check_stub "$check" 2 "" "error: unrecognized subcommand 'github'\n"
run_create
assert_exit 0
assert_eq 1 "$(posted_issue)" "issues created"
assert_stderr_contains "the text was not checked"

case_begin "create-gh-issue: a missing conductor (exit 127) posts with a warning"
new_case
write_check_stub "$check" 127
run_create
assert_exit 0
assert_eq 1 "$(posted_issue)" "issues created"
assert_stderr_contains "the text was not checked"

case_begin "create-gh-issue: an unexpected check-text error refuses (fail closed)"
new_case
write_check_stub "$check" 3 "" "error: database is locked\n"
run_create
assert_exit 1
assert_eq 0 "$(posted_issue)" "issues created"
assert_stderr_contains "check-text failed (exit 3)"
assert_stderr_contains "database is locked"

case_begin "create-gh-issue: a usage error (exit 2) refuses"
new_case
write_check_stub "$check" 2 "" "error: unknown target\n"
run_create
assert_exit 1
assert_eq 0 "$(posted_issue)" "issues created"

# --- post-verification.sh (a PR comment) ---

pv_case() {
  new_case
  repo=$(scratch_repo)
  commit_file "$repo" README.md base init
  cd "$repo" || die "cd failed"
  head=$(git rev-parse HEAD)
}

REPORT='{"verified":true,"criteria":[{"criterion":"it works","status":"pass","evidence":"reproduced in secret-repo"}],"summary":"ok"}'

run_pv() {
  run_script post-verification.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    CHECK_TEXT_CONDUCTOR="$check" PR_NUMBER=7 HEAD_SHA="$head" PRIOR_OUTPUT="$REPORT"
}

case_begin "post-verification: a refused report is not posted and the step fails"
pv_case
write_check_stub "$check" 1 "$REFUSED_OUT" "$REFUSED_ERR"
run_pv
assert_exit 1
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"
assert_stderr_contains "did not post the report on PR #7"
assert_stderr_contains "secret-repo"
assert_eq "yes" "$(grep -q 'reproduced in secret-repo' "$check.text" && echo yes || echo no)" "the report was checked"

case_begin "post-verification: an allowed report is posted"
pv_case
write_check_stub "$check" 0
run_pv
assert_exit 0
assert_eq "yes" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment posted"

cd / || true
finish

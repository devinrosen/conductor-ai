#!/usr/bin/env bash
# validate-workflows.sh: the conductor command and --templates come from the repo's
# .conductor/verify.toml (#3569), with a stub conductor in scratch repos.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB_DIR=$(scratch_dir)
export STUB_DIR
mkdir -p "$STUB_DIR/bin"
# validate_out: the file's content is the validate output; the stub exits non-zero.
cat > "$STUB_DIR/bin/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $*" >> "$STUB_DIR/calls"
if [ -f "$STUB_DIR/validate_out" ]; then
  cat "$STUB_DIR/validate_out"
  exit 1
fi
echo "2/2 workflow(s) passed"
STUB
chmod +x "$STUB_DIR/bin/conductor"
export PATH="$STUB_DIR/bin:$PATH"

# new_repo CONFIG — scratch repo with origin/main, a config (none for NONE) on main and a
# feature branch; cd's into it.
new_repo() {
  repo=$(scratch_repo)
  rm -f "$STUB_DIR/calls" "$STUB_DIR/validate_out"
  commit_file "$repo" README.md base init
  [ "$1" = NONE ] || commit_file "$repo" .conductor/verify.toml "$1" config
  git -C "$repo" update-ref refs/remotes/origin/main HEAD
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
}
validate() { run_script validate-workflows.sh BASE_BRANCH=main; }

case_begin "no config: the installed conductor, without --templates"
new_repo NONE
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
validate
assert_exit 0
assert_jq '.approved == true'
assert_eq "conductor workflow validate --all --path ." "$(cat "$STUB_DIR/calls")" "conductor call"

case_begin "templates configured: --templates is passed"
new_repo 'templates = "tpl"'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
validate
assert_eq "conductor workflow validate --all --templates --path ." "$(cat "$STUB_DIR/calls")" "conductor call"

case_begin "a configured conductor command is used"
new_repo 'conductor = "conductor --verbose"'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
validate
assert_eq "conductor --verbose workflow validate --all --path ." "$(cat "$STUB_DIR/calls")" "conductor call"

case_begin "a template finding maps to the configured directory"
new_repo 'templates = "tpl"'
commit_file "$repo" tpl/t.wft "template" change
printf 'FAIL  template:t\n  ✗ unknown gate type\n1/2 workflow(s) passed\n' > "$STUB_DIR/validate_out"
validate
assert_marker has_review_issues
assert_jq '.approved == false and (.findings | length) == 1 and .findings[0].file == "tpl/t.wft" and .findings[0].severity == "critical"'

case_begin "a template finding the PR does not touch lands on a changed pipeline file"
new_repo 'templates = "tpl"'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
printf 'FAIL  template:t\n  ✗ unknown gate type\n' > "$STUB_DIR/validate_out"
validate
assert_jq '.findings[0].file == ".conductor/workflows/x.wf" and (.findings[0].message | contains("in tpl/t.wft"))'

case_begin "a workflow finding names its file"
new_repo NONE
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
printf 'FAIL  x\n  ✗ bad step\n' > "$STUB_DIR/validate_out"
validate
assert_jq '.findings[0].file == ".conductor/workflows/x.wf"'

case_begin "a config error is one blocking finding and validate is not run"
new_repo 'templates = nope'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
validate
assert_exit 0
assert_marker has_review_issues
assert_jq '.approved == false and (.findings | length) == 1 and (.findings[0].message | contains(".conductor/verify.toml:1")) and .findings[0].file == ".conductor/workflows/x.wf"'
[ ! -e "$STUB_DIR/calls" ] || fail "conductor ran: $(cat "$STUB_DIR/calls")"

case_begin "a malformed [acceptance] probe_copy is one blocking finding naming its line (#4194)"
new_repo '[acceptance]
probe_copy = ["../outside"]'
commit_file "$repo" .conductor/workflows/x.wf "workflow x {}" change
validate
assert_exit 0
assert_marker has_review_issues
assert_jq '.approved == false and (.findings | length) == 1 and (.findings[0].message | contains(".conductor/verify.toml:2")) and (.findings[0].message | contains("probe_copy entries"))'
[ ! -e "$STUB_DIR/calls" ] || fail "conductor ran: $(cat "$STUB_DIR/calls")"

finish

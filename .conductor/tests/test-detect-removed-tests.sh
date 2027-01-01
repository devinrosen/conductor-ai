#!/usr/bin/env bash
# detect-removed-tests.sh: the tests a PR removes, renames, moves or flips, for the Test
# Coverage reviewer and the PR body (#3986). A real git repo with origin/main and a PR branch, a
# real conductor (run.sh exports VERIFY_CONFIG_CONDUCTOR) and a stub gh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.34.0 or later"

GH_DIR=$(scratch_dir)
export GH_STUB_DIR="$GH_DIR"
mkdir -p "$GH_DIR/bin"
cat > "$GH_DIR/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
case "$1 $2" in
  "pr view") cat "$d/body.md"; exit 0 ;;
  "pr edit")
    while [ "$#" -gt 0 ]; do
      [ "$1" = "--body-file" ] && { cp "$2" "$d/edited.md"; break; }
      shift
    done
    exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
chmod +x "$GH_DIR/bin/gh"

BODY="## Summary

s

## Risks and open questions

- r

Closes #42"

# new_repo — a repo whose main (and origin/main) has the base commit; the caller adds files
# with base_file, then calls pr_branch. cd's into it.
new_repo() {
  REPO=$(scratch_repo)
  cd "$REPO" || die "cd failed"
  commit_file "$REPO" README.md "readme" init
}
base_file() { commit_file "$REPO" "$1" "$2" "base $1"; }
# pr_branch — origin/main at the base, then a PR branch.
pr_branch() {
  git -C "$REPO" update-ref refs/remotes/origin/main HEAD
  git -C "$REPO" checkout -q -b pr
}
pr_file() { commit_file "$REPO" "$1" "$2" "pr $1"; }
pr_rm() { git -C "$REPO" rm -q "$1" && git -C "$REPO" commit -q -m "rm $1"; }

# detect [ENV=VAL...] — run the step with the stub gh and a PR body of $BODY (or body.md as set).
detect() {
  find "$GH_DIR" -maxdepth 1 -type f \( -name calls -o -name edited.md \) -delete
  [ -f "$GH_DIR/body.md" ] || printf '%s\n' "$BODY" > "$GH_DIR/body.md"
  run_script detect-removed-tests.sh BASE_BRANCH=main PR_NUMBER=7 TICKET_SOURCE_ID=42 \
    "PATH=$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" "$@"
}
reset_body() { printf '%s\n' "${1:-$BODY}" > "$GH_DIR/body.md"; }
list() { flow_output | jq -r '.removed_tests'; }
edited() { cat "$GH_DIR/edited.md" 2>/dev/null; }
assert_list_contains() {
  case "$(list)" in *"$1"*) ;; *) fail "removed_tests does not contain [$1]: $(list)" ;; esac
}
assert_list_not_contains() {
  case "$(list)" in *"$1"*) fail "removed_tests contains [$1]: $(list)" ;; esac
}
assert_edited_contains() {
  case "$(edited)" in *"$1"*) ;; *) fail "edited body does not contain [$1]: $(edited)" ;; esac
}
assert_no_edit() {
  [ ! -e "$GH_DIR/edited.md" ] || fail "the body was edited: $(edited)"
}

RS_BASE='#[cfg(test)]
mod tests {
    #[test]
    fn keeps_order() {
        assert!(true);
    }

    #[test]
    fn gone_test() {}
}'

# --- Rust ------------------------------------------------------------------------------------

case_begin "rust: a removed #[test] is listed, marked and put in the PR body"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[cfg(test)]
mod tests {
    #[test]
    fn keeps_order() {
        assert!(true);
    }
}'
reset_body
detect
assert_exit 0
assert_marker has_removed_tests
assert_jq '.removed_tests_count == "1"'
assert_list_contains "Ticket: #42"
assert_list_contains "**Removed** (each needs a cited decision):"
assert_list_contains '`src/lib.rs:9` (line in the base): `gone_test`'
assert_edited_contains "## Removed or changed tests"
assert_edited_contains '- Removed: `src/lib.rs`: `gone_test`'
case "$(edited)" in
  *"## Summary"*"## Removed or changed tests"*"## Risks and open questions"*"Closes #42"*) ;;
  *) fail "section not before Risks: $(edited)" ;;
esac

case_begin "rust: runkon#274's two renames are flipped"
new_repo
base_file runkon-flow/src/engine/tests.rs '#[test]
fn resume_re_runs_the_stopping_script_step() {}

/// Fix the cause, then resume.
#[test]
fn resume_re_runs_a_call_workflow_step_whose_child_stopped() {}'
pr_branch
pr_file runkon-flow/src/engine/tests.rs '#[test]
fn resume_refuses_a_run_a_script_step_stopped() {}

#[test]
fn resume_refuses_a_run_whose_call_workflow_child_stopped() {}'
reset_body
detect
assert_exit 0
assert_marker has_removed_tests
assert_jq '.removed_tests_count == "2"'
assert_list_contains "**Flipped** (each needs a cited decision):"
assert_list_contains '`resume_re_runs_the_stopping_script_step` → `resume_refuses_a_run_a_script_step_stopped`'
assert_list_contains '`resume_re_runs_a_call_workflow_step_whose_child_stopped` → `resume_refuses_a_run_whose_call_workflow_child_stopped`'
assert_list_not_contains "**Removed**"
assert_edited_contains '- Flipped: `runkon-flow/src/engine/tests.rs`: `resume_re_runs_the_stopping_script_step` → `resume_refuses_a_run_a_script_step_stopped`'

case_begin "rust: a pure rename is listed but not marked"
new_repo
base_file src/cli.rs '#[test]
fn parses_empty_input() {}'
pr_branch
pr_file src/cli.rs '#[test]
fn parses_an_empty_input_string() {}'
reset_body
detect
assert_exit 0
assert_no_marker has_removed_tests
assert_jq '.removed_tests_count == "0"'
assert_list_contains "**Renamed** (expectation kept, never blocks):"
assert_edited_contains '- Renamed: `src/cli.rs`: `parses_empty_input` → `parses_an_empty_input_string`'
assert_edited_contains "don't block"

case_begin "rust: a #[tokio::test] moved to another file is moved, not removed"
new_repo
base_file src/a.rs '#[tokio::test]
async fn serves_health() {}

#[test]
fn stays() {}'
pr_branch
pr_file src/a.rs '#[test]
fn stays() {}'
pr_file src/b.rs '#[tokio::test]
async fn serves_health() {}'
reset_body
detect
assert_exit 0
assert_no_marker has_removed_tests
assert_list_contains "**Moved** (never blocks):"
assert_list_contains '`serves_health` from `src/a.rs` to `src/b.rs`'
assert_list_not_contains "**Removed**"

case_begin "rust: a body-only edit and an added test report nothing and leave the body alone"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[cfg(test)]
mod tests {
    #[test]
    fn keeps_order() {
        assert_eq!(1, 1);
    }

    #[test]
    fn gone_test() { let _ = 2; }

    #[test]
    fn added_test() {}
}'
reset_body
detect
assert_exit 0
assert_no_markers
assert_jq '.removed_tests == "None." and .removed_tests_count == "0" and .removed_tests_listed == "true"'
assert_no_edit

case_begin "rust: a deleted helper in tests/common/mod.rs reports nothing"
new_repo
base_file crate/tests/common/mod.rs 'pub fn setup() {}
pub fn conductor_cmd() {}'
pr_branch
pr_rm crate/tests/common/mod.rs
reset_body
detect
assert_exit 0
assert_no_markers
assert_jq '.removed_tests == "None."'

# --- Swift and TS ----------------------------------------------------------------------------

case_begin "swift: an XCTest flipped and a @Test removed"
new_repo
base_file Tests/TokenTests.swift 'final class TokenTests: XCTestCase {
    func testAcceptsValidToken() throws {}
}

@Test func parsesEmptyInput() {}'
pr_branch
pr_file Tests/TokenTests.swift 'final class TokenTests: XCTestCase {
    func testRejectsValidToken() throws {}
}'
reset_body
detect
assert_exit 0
assert_marker has_removed_tests
assert_jq '.removed_tests_count == "2"'
assert_list_contains '`testAcceptsValidToken` → `testRejectsValidToken`'
assert_list_contains '`parsesEmptyInput`'

case_begin "ts: an it() flipped and a test() removed"
new_repo
base_file src/auth.test.ts "describe('auth', () => {
  it('allows access for admins', () => {});
  test(\"keeps the session\", () => {});
});"
pr_branch
pr_file src/auth.test.ts "describe('auth', () => {
  it('denies access for admins', () => {});
});"
reset_body
detect
assert_exit 0
assert_marker has_removed_tests
assert_jq '.removed_tests_count == "2"'
assert_list_contains '`allows access for admins` → `denies access for admins`'
assert_list_contains '`keeps the session`'

# --- [[test_pattern]] ------------------------------------------------------------------------

case_begin "a [[test_pattern]] from the base branch's verify.toml is applied"
new_repo
base_file .conductor/verify.toml "[[test_pattern]]
paths = [\"**/*.kt\"]
pattern = '^\\s*@Test\\s+fun\\s+(\\w+)'"
base_file app/FooTest.kt '  @Test fun returnsOk() {}
  @Test fun keepsState() {}'
pr_branch
pr_file app/FooTest.kt '  @Test fun keepsState() {}'
reset_body
detect
assert_exit 0
assert_marker has_removed_tests
assert_list_contains '`returnsOk`'

case_begin "a [[test_pattern]] added only on the PR branch is ignored"
new_repo
base_file spec/thing_spec.rb '  it "works" do
  end'
pr_branch
pr_file .conductor/verify.toml "[[test_pattern]]
paths = [\"spec/**\"]
pattern = '^\\s*it\\s+\"([^\"]+)\"'"
pr_file spec/thing_spec.rb '# emptied'
reset_body
detect
assert_exit 0
assert_no_markers
assert_jq '.removed_tests == "None."'

case_begin "an invalid base verify.toml is reported and the built-ins still run"
new_repo
base_file .conductor/verify.toml "[[test_pattern]]
paths = [\"**/*.kt\"]
pattern = 'no group'"
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[test]
fn keeps_order() {}'
reset_body
detect
assert_exit 0
assert_marker has_removed_tests
assert_list_contains '`gone_test`'
assert_list_contains "entries were not used"
assert_stderr_contains "needs a capture group"
assert_jq '.removed_tests_listed == "false"'

# --- the PR body -----------------------------------------------------------------------------

case_begin "body: an existing section is removed when the list is empty"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs "$RS_BASE

// a comment"
reset_body "## Summary

s

## Removed or changed tests

lead

- Removed: \`src/lib.rs\`: \`gone_test\`

## Risks and open questions

- r"
detect
assert_exit 0
assert_no_markers
assert_context_contains "Removed the ## Removed or changed tests section"
case "$(edited)" in
  *"Removed or changed tests"*) fail "section kept: $(edited)" ;;
  *"## Summary"*"## Risks and open questions"*) ;;
  *) fail "unexpected body: $(edited)" ;;
esac

case_begin "body: an unchanged section is not edited again"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[test]
fn keeps_order() {}'
reset_body
detect
assert_exit 0
first=$(edited)
[ -n "$first" ] || fail "the first run did not edit the body"
reset_body "$first"
detect
assert_exit 0
assert_no_edit
assert_context_contains "PR body unchanged"
case "$(cat "$GH_DIR/calls" 2>/dev/null)" in *"pr edit"*) fail "gh pr edit ran: $(cat "$GH_DIR/calls")" ;; esac

case_begin "body: DRY_RUN=true lists the tests but makes no gh call"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[test]
fn keeps_order() {}'
reset_body
detect DRY_RUN=true
assert_exit 0
assert_marker has_removed_tests
assert_context_contains "Dry run"
[ ! -e "$GH_DIR/calls" ] || fail "gh was called: $(cat "$GH_DIR/calls")"

# --- failing open ----------------------------------------------------------------------------

case_begin "an older conductor exits 0 with a note, no marker and no edit"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[test]
fn keeps_order() {}'
OLD_DIR=$(scratch_dir)
cat > "$OLD_DIR/conductor" <<'STUB'
#!/usr/bin/env bash
echo "error: unrecognized subcommand 'removed-tests'" >&2
exit 2
STUB
chmod +x "$OLD_DIR/conductor"
reset_body
detect "VERIFY_CONFIG_CONDUCTOR=$OLD_DIR/conductor"
assert_exit 0
assert_no_markers
assert_jq '.removed_tests_count == "0"'
assert_jq '.removed_tests_listed == "false"'
assert_list_contains "No list:"
assert_list_contains "conductor older than 0.34.0"
assert_no_edit

case_begin "a conductor without accepted-tests lists every test as before (#4312)"
new_repo
base_file src/lib.rs "$RS_BASE"
pr_branch
pr_file src/lib.rs '#[test]
fn keeps_order() {}'
cat > "$OLD_DIR/conductor" <<STUB
#!/usr/bin/env bash
case "\$*" in *accepted-tests*) echo "error: unrecognized subcommand 'accepted-tests'" >&2; exit 2 ;; esac
exec "$VERIFY_CONFIG_CONDUCTOR" "\$@"
STUB
reset_body
detect "VERIFY_CONFIG_CONDUCTOR=$OLD_DIR/conductor" WORKFLOW_RUN_ID=01REVIEW
assert_exit 0
assert_marker has_removed_tests
assert_jq '.removed_tests_count == "1" and .removed_tests_listed == "true"'
assert_list_contains '`gone_test`'
assert_list_not_contains "Accepted by a person"
assert_stderr_contains "conductor older than 0.44.0"
assert_edited_contains '- Removed: `src/lib.rs`: `gone_test`'

case_begin "no BASE_BRANCH: a note, exit 0"
new_repo
pr_branch
reset_body
detect BASE_BRANCH=
assert_exit 0
assert_no_markers
assert_list_contains "BASE_BRANCH is not set"

finish

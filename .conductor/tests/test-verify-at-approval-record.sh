#!/usr/bin/env bash
# The record of a verify at approval that passed with nothing to push (#4412): verify-at-approval
# and verify-at-approval-review run update-pr-smokes.sh with ONLY_PR_HEAD=true, which writes the
# `## Verification` record only for a pass of exactly the PR's head on a clean tree, and leaves
# the body as it is otherwise. Then prepare-merge's acceptance-checks.sh skips the checks it
# names, in both parts. The real conductor (VERIFY_CONFIG_CONDUCTOR, set by run.sh) renders,
# splices and plans the checks, over a scratch repo in cargo mode with stubs for cargo, gh and
# one device suite, as in test-acceptance-checks.sh. The workflow wiring is in conductor-core's
# workflow::tests::device_at_approval.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.44.0 or later"

CONFIG='crates = ["core", "cli"]

[[test_when]]
paths = ["ui/**"]
run = "tw-ui"
stage = "device"'
DEVICE='test_when: tw-ui'
# The checks acceptance-checks asks for on a change to core/ and ui/, as verify names them.
NAMES='["test targets compile","cargo fmt","cargo clippy -p core","cargo nextest -p core","test_when: tw-ui"]'

# The stubs, driven by files in $STUB:
#   calls     written: one line per cargo call but `metadata`, and per tw-ui run
#   gh        written: one line per gh call
#   body      the PR's body; `gh pr edit --body-file` writes it back
#   pr-head   the PR's headRefOid on GitHub
#   fork      the PR's isCrossRepository
write_stubs() {
  mkdir -p "$STUB/bin"
  cat > "$STUB/bin/cargo" <<'S'
#!/usr/bin/env bash
[ "$1" != metadata ] || { echo "stub: no metadata" >&2; exit 1; }
echo "$*" >> "$STUB/calls"
case "$1 $2" in
  "nextest list") echo "error: no such command" >&2; exit 101 ;;
  "nextest run") echo "     Summary [   0.1s] 3 tests run: 3 passed, 0 skipped"; exit 0 ;;
esac
exit 0
S
  cat > "$STUB/bin/tw-ui" <<'S'
#!/usr/bin/env bash
echo "tw-ui" >> "$STUB/calls"
S
  cat > "$STUB/bin/gh" <<'S'
#!/usr/bin/env bash
echo "$*" >> "$STUB/gh"
case "$1 $2" in
  "repo view") echo "o/r"; exit 0 ;;
  "pr view")
    q=""
    while [ "$#" -gt 0 ]; do
      [ "$1" != "--jq" ] || { q=$2; break; }
      shift
    done
    view=$(jq -n --rawfile b "$STUB/body" --arg h "$(cat "$STUB/pr-head")" --argjson f "$(cat "$STUB/fork")" \
      '{body: $b, headRefOid: $h, isCrossRepository: $f}')
    if [ -n "$q" ]; then jq -r "$q" <<< "$view"; else printf '%s\n' "$view"; fi
    exit 0 ;;
  "pr edit")
    while [ "$#" -gt 0 ]; do
      [ "$1" != "--body-file" ] || { cp "$2" "$STUB/body"; exit 0; }
      shift
    done
    exit 1 ;;
  "api repos/o/r/actions/runs?head_sha="*) echo '{"workflow_runs":[]}'; exit 0 ;;
  "api repos/o/r/actions/runs/"*/artifacts*) echo '{"artifacts":[]}'; exit 0 ;;
  "api --paginate") echo '{"jobs":[]}'; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
S
  chmod +x "$STUB/bin/"*
}

# new_repo — a repo with crates core and cli on main, and on branch feature a change to
# core/src/lib.rs (OLD_SHA) and then to ui/App.swift (HEAD_SHA). The PR's head on GitHub is
# HEAD_SHA, and its body records a verify of OLD_SHA. cd's into it.
new_repo() {
  STUB=$(scratch_dir)
  export STUB
  write_stubs
  : > "$STUB/calls"
  : > "$STUB/gh"
  echo false > "$STUB/fork"
  repo=$(scratch_repo)
  commit_file "$repo" core/src/lib.rs "// core" init
  commit_file "$repo" cli/src/lib.rs "// cli" cli
  commit_file "$repo" .conductor/verify.toml "$CONFIG" config
  git -C "$repo" checkout -q -b feature
  cd "$repo" || die "cd failed"
  commit_file "$repo" core/src/lib.rs "// core changed" "change core"
  OLD_SHA=$(git rev-parse HEAD)
  commit_file "$repo" ui/App.swift "// ui" "change ui"
  HEAD_SHA=$(git rev-parse HEAD)
  echo "$HEAD_SHA" > "$STUB/pr-head"
  printf '%s\n' "## Summary" "" "s" "" "## Verification" "" "The verify step passed at \`$OLD_SHA\`:" "" "- cargo fmt" "" \
    "<!-- conductor:verified-sha $OLD_SHA -->" "<!-- conductor:verified-passed [\"cargo fmt\"] -->" "" \
    "## Risks and open questions" "" "- r" > "$STUB/body"
  cp "$STUB/body" "$STUB/body.before"
}

# verify_entry PASSED TESTED_SHA — verify's entry in PRIOR_CONTEXTS: every check of NAMES passed
# (or the last one failed), with the commit it tested (none when TESTED_SHA is empty).
verify_entry() {
  jq -nc --argjson passed "$1" --arg sha "$2" --argjson names "$NAMES" '
    {step: "verify", iteration: 0, context: (if $passed then "PASS" else "FAIL" end), markers: [],
     structured_output: ({passed: $passed, smokes: [],
       checks: ($names | to_entries | map({name: .value,
         status: (if $passed or .key < (($names | length) - 1) then "pass" else "fail" end), summary: ""}))}
       + (if $sha == "" then {} else {tested_sha: $sha} end) | tojson)}'
}
QUICK_ENTRY() {
  jq -nc --arg sha "$1" '{step: "quick-check", iteration: 0, context: "PASS", markers: ["quick_passed"],
    structured_output: ({mode: "quick", passed: true, head: $sha, checks: [{name: "cargo fmt", status: "pass", summary: ""}]} | tojson)}'
}

# record ENTRY [ENV=VAL...] — the step record-verified-head runs: update-pr-smokes.sh with
# ONLY_PR_HEAD=true (unless ENV overrides it) after that verify.
record() {
  local entry="$1"
  shift
  : > "$STUB/gh"
  run_script update-pr-smokes.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS="" PR_NUMBER=7 \
    "PRIOR_CONTEXTS=[$entry]" ONLY_PR_HEAD=true "$@"
}
checks() { # PART [ENV=VAL...]
  local part="$1"
  shift
  run_script acceptance-checks.sh PATH="$STUB/bin:$PATH" GH_RETRY_DELAYS=0 PART="$part" HEAD_SHA="$HEAD_SHA" \
    PR_NUMBER=7 BASE_BRANCH=main DRY_RUN=false ACCEPTANCE_CI_WAIT=0 ACCEPTANCE_CI_POLL=1 "$@"
}
edits() { grep -c '^pr edit' "$STUB/gh"; }
assert_body_unchanged() {
  assert_eq 0 "$(edits)" "pr edit calls"
  cmp -s "$STUB/body.before" "$STUB/body" || fail "the body changed: $(cat "$STUB/body")"
}
assert_records() { # SHA
  local body
  body=$(cat "$STUB/body")
  case "$body" in *"<!-- conductor:verified-sha $1 -->"*) ;; *) fail "no record of ${1:0:7}: $body" ;; esac
}

# --- a pass on the PR's head with nothing to push -------------------------------------------------

case_begin "a verify that passed on the PR's head with nothing to push records that head and its passed checks"
new_repo
record "$(verify_entry true "$HEAD_SHA")"
assert_exit 0
assert_no_markers
assert_context_contains "Updated the ## Verification section of PR #7."
assert_eq 1 "$(edits)" "pr edit calls"
assert_records "$HEAD_SHA"
body=$(cat "$STUB/body")
passed=$(printf '%s\n' "$body" | sed -n -E 's/^<!-- conductor:verified-passed (.*) -->$/\1/p')
assert_eq "$(jq -c 'sort' <<< "$NAMES")" "$(jq -c 'sort' <<< "${passed:-null}" 2>/dev/null)" "the passed checks"
case "$body" in *"$OLD_SHA"*) fail "the old record is left: $body" ;; esac
case "$body" in *"Commits followed it"*) fail "the head was flagged as not tested: $body" ;; esac
case "$body" in "## Summary"*"## Verification"*"## Risks and open questions"*"- r"*) ;; *) fail "the rest of the body changed: $body" ;; esac
verified=$(bash "$SCRIPTS/verified-sha.sh" --body-file "$STUB/body" --head "$HEAD_SHA")
assert_eq true "$(jq -r .skip <<< "$verified")" "verified-sha.sh skip for the head"

case_begin "acceptance-checks then runs none of those checks again, in both parts"
new_repo
record "$(verify_entry true "$HEAD_SHA")"
assert_exit 0
assert_records "$HEAD_SHA"
: > "$STUB/calls"
checks checks
assert_exit 0
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run by part checks"
assert_context_contains "0 ran here"
for name in "cargo fmt" "cargo clippy -p core" "cargo nextest -p core" "$DEVICE"; do
  row=$(flow_output | jq -r .checks_report | grep -F "| \`$name\` |")
  case "$row" in *"verify passed it on this commit"*) ;; *) fail "the row of $name: ${row:-none}" ;; esac
done
evidence=$(flow_output | jq -r .checks_evidence)
checks device EVIDENCE="$evidence"
assert_exit 0
assert_no_markers
assert_eq "" "$(cat "$STUB/calls")" "commands run by part device"
assert_context_contains "0 ran here"

# --- the body stays as it is -----------------------------------------------------------------------

case_begin "a tested commit that isn't the PR's head changes nothing in the body"
new_repo
record "$(verify_entry true "$OLD_SHA")"
assert_exit 0
assert_body_unchanged
assert_context_contains "verify tested ${OLD_SHA:0:7}, not HEAD ${HEAD_SHA:0:7}; PR body unchanged."

case_begin "a local head that isn't the PR's head on GitHub changes nothing in the body"
new_repo
echo "$OLD_SHA" > "$STUB/pr-head"
record "$(verify_entry true "$HEAD_SHA")"
assert_exit 0
assert_body_unchanged
assert_context_contains "is not the head of PR #7 (${OLD_SHA:0:7}); PR body unchanged."

case_begin "a tree with changes changes nothing in the body"
new_repo
echo "// edited" > core/src/lib.rs
record "$(verify_entry true "$HEAD_SHA")"
assert_exit 0
assert_body_unchanged
assert_context_contains "The tree has changes"
assert_context_contains "core/src/lib.rs"

case_begin "a verify that recorded no tested commit changes nothing in the body"
new_repo
record "$(verify_entry true "")"
assert_exit 0
assert_body_unchanged
assert_context_contains "PR body unchanged."

case_begin "a quick check of the head changes nothing in the body"
new_repo
record "$(QUICK_ENTRY "$HEAD_SHA")"
assert_exit 0
assert_body_unchanged
assert_context_contains "No verify record for HEAD; PR body unchanged."

case_begin "a failed verify records nothing"
new_repo
record "$(verify_entry false "$HEAD_SHA")"
assert_exit 0
assert_body_unchanged
assert_context_contains "PR body unchanged."

# --- without ONLY_PR_HEAD ---------------------------------------------------------------------------

case_begin "without ONLY_PR_HEAD, after a push, the record is written as before"
new_repo
echo "$OLD_SHA" > "$STUB/pr-head"
record "$(verify_entry true "$HEAD_SHA")" ONLY_PR_HEAD=
assert_exit 0
assert_eq 1 "$(edits)" "pr edit calls"
assert_records "$HEAD_SHA"
if grep -q 'headRefOid' "$STUB/gh"; then fail "the PR's head was read: $(cat "$STUB/gh")"; fi

finish

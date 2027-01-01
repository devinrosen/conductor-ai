#!/usr/bin/env bash
# smoke-workflows.sh (which workflows get a dry-run smoke, how results are classified)
# and update-pr-smokes.sh (the PR body's ## Smokes section), #3453.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# update-pr-smokes.sh renders and splices through `conductor pipeline pr-body` (#3708).
[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

# --- smoke-workflows.sh ----------------------------------------------------------

# new_repo — a scratch repo with workflows: child (called by parent, in two call
# forms), parent (called by grand), grand, child-x (not called by parent), other, and
# the templates child.wft and orphan.wft. cd's into it.
new_repo() {
  repo=$(scratch_repo)
  commit_file "$repo" .conductor/workflows/child.wf "workflow child {
  do {
    script a { run = \"a.sh\" }
  }
}" init
  commit_file "$repo" .conductor/workflows/parent.wf "workflow parent {
  do {
    call workflow child
    call workflow child {
      inputs = {}
    }
  }
}" parent
  commit_file "$repo" .conductor/workflows/grand.wf "workflow grand {
  do {
    call workflow parent
  }
}" grand
  commit_file "$repo" .conductor/workflows/child-x.wf "workflow child-x {
  do {
    script a { run = \"a.sh\" }
  }
}" childx
  commit_file "$repo" .conductor/workflows/other.wf "workflow other {
  do {
    call workflow child-x
  }
}" other
  commit_file "$repo" conductor-core/templates/child.wft "t" tmpl
  commit_file "$repo" conductor-core/templates/orphan.wft "t" tmpl2
  # The repo's verify config (#3569): the templates directory and a smoke input.
  commit_file "$repo" .conductor/verify.toml 'templates = "conductor-core/templates"

[smoke_inputs]
analyze-ux = ["repo=conductor-ai"]' config
  cd "$repo" || die "cd failed"
}

# detect PATH... — the targets for the given changed paths.
detect() {
  STDOUT=$(printf '%s\n' "$@" | SMOKE_DETECT_ONLY=1 bash "$SCRIPTS/smoke-workflows.sh" 2>&1)
  EXIT=$?
}

case_begin "changed child pulls in its callers transitively, not a name that merely starts with it"
new_repo
detect .conductor/workflows/child.wf
assert_exit 0
assert_eq "child changed
parent calls child
grand calls parent, which calls child" "$STDOUT" "targets"

case_begin "changed child-x does not pull in parent"
new_repo
detect .conductor/workflows/child-x.wf
assert_eq "child-x changed
other calls child-x" "$STDOUT" "targets"

case_begin "a changed template maps to the same-name workflow and its callers"
new_repo
detect conductor-core/templates/child.wft
assert_eq "child changed
parent calls child
grand calls parent, which calls child" "$STDOUT" "targets"

case_begin "a configured templates directory in another place maps templates there"
new_repo
commit_file "$repo" .conductor/verify.toml 'templates = "tpl/"' config
commit_file "$repo" tpl/child.wft "t" tmpl
detect tpl/child.wft
assert_eq "child changed
parent calls child
grand calls parent, which calls child" "$STDOUT" "targets"
detect conductor-core/templates/child.wft
assert_eq "" "$STDOUT" "targets for the old directory"

case_begin "no templates directory configured: .wft changes are not targets"
new_repo
git rm -q .conductor/verify.toml
git commit -q -m "no config"
detect conductor-core/templates/child.wft conductor-core/templates/orphan.wft
assert_eq "" "$STDOUT" "targets"

case_begin "a config error fails smoke-workflows with the message"
new_repo
commit_file "$repo" .conductor/verify.toml 'templates = unquoted' bad
detect .conductor/workflows/child.wf
assert_exit 1
assert_stdout_contains ".conductor/verify.toml:1"

case_begin "a template with no workflow is skipped by name"
new_repo
detect conductor-core/templates/orphan.wft
assert_stdout_contains "skip template orphan"
assert_stdout_not_contains "changed"

case_begin "parent and child both changed are each listed once"
new_repo
detect .conductor/workflows/child.wf .conductor/workflows/parent.wf .conductor/workflows/child.wf
assert_eq "child changed
parent changed
grand calls parent" "$STDOUT" "targets"

case_begin "a change two levels below the top smokes the top-level workflows"
new_repo
commit_file "$repo" .conductor/workflows/top-a.wf "workflow top-a {
  do {
    call workflow grand
  }
}" topa
commit_file "$repo" .conductor/workflows/top-b.wf "workflow top-b {
  do {
    call workflow grand
  }
}" topb
detect .conductor/workflows/parent.wf
assert_eq "parent changed
grand calls parent
top-a calls grand, which calls parent
top-b calls grand, which calls parent" "$STDOUT" "targets"

case_begin "a call loop ends and lists each workflow once"
new_repo
commit_file "$repo" .conductor/workflows/child.wf "workflow child {
  do {
    call workflow grand
  }
}" loop
detect .conductor/workflows/parent.wf
assert_exit 0
assert_eq "parent changed
grand calls parent
child calls grand, which calls parent" "$STDOUT" "targets"

case_begin "a workflow reached two ways is listed once with the shortest chain"
new_repo
commit_file "$repo" .conductor/workflows/top.wf "workflow top {
  do {
    call workflow parent
    call workflow child
  }
}" top
detect .conductor/workflows/child.wf
assert_eq "child changed
parent calls child
top calls child
grand calls parent, which calls child" "$STDOUT" "targets"

case_begin "non-pipeline changes give no targets"
new_repo
detect conductor-core/src/lib.rs README.md .conductor/scripts/foo.sh .conductor/tests/test-x.sh
assert_exit 0
assert_eq "" "$STDOUT" "targets"

case_begin "a deleted workflow and a subdirectory file are ignored"
new_repo
detect .conductor/workflows/gone.wf .conductor/workflows/sub/child.wf
assert_eq "" "$STDOUT" "targets"

case_begin "the name on the workflow line wins over the file stem"
new_repo
commit_file "$repo" .conductor/workflows/stem.wf "workflow real-name {
}" stem
detect .conductor/workflows/stem.wf
assert_eq "real-name changed" "$STDOUT" "targets"

case_begin "SMOKE_PLAN gives the targets as they are, and stdin is not read"
new_repo
plan_file=$(mktemp "$TEST_TMP/plan.XXXXXX")
printf '%s\n' '{"smokes":[{"workflow":"grand","reason":"calls parent"}],"smoke_skips":[{"workflow":"template t","detail":"no workflow"}],"crates":[]}' > "$plan_file"
STDOUT=$(printf '%s\n' .conductor/workflows/child.wf | SMOKE_PLAN="$plan_file" SMOKE_DETECT_ONLY=1 bash "$SCRIPTS/smoke-workflows.sh" 2>&1)
EXIT=$?
assert_exit 0
assert_eq "grand calls parent
skip template t: no workflow" "$STDOUT" "targets"
rm -f "$plan_file"

# --- stub conductor -----------------------------------------------------------------
# The stub logs its args and prints the contents of $SMOKE_STUB_DIR/<workflow>.out
# (default: a JSON pass object), exiting with <workflow>.rc (default 0). It answers the
# guard's `pipeline schema-versions` without logging it: `calls` holds only the smokes.
STUB_DIR=$(scratch_dir)
export SMOKE_STUB_DIR="$STUB_DIR"
write_schema_versions_stub "$STUB_DIR/versions"
cat > "$STUB_DIR/conductor" <<'STUB'
#!/usr/bin/env bash
[ "$*" != "pipeline schema-versions" ] || exec "$SMOKE_STUB_DIR/versions"
echo "$*" >> "$SMOKE_STUB_DIR/calls"
echo "${CONDUCTOR_HOME:-}|${CONDUCTOR_DB_PATH-unset}" > "$SMOKE_STUB_DIR/env"
[ -f "$CONDUCTOR_HOME/conductor.db" ] && sqlite3 -readonly "$CONDUCTOR_HOME/conductor.db" "SELECT v FROM marker" > "$SMOKE_STUB_DIR/marker"
name="$3"
[ -f "$SMOKE_STUB_DIR/drain" ] && cat > /dev/null
if [ -f "$SMOKE_STUB_DIR/$name.out" ]; then cat "$SMOKE_STUB_DIR/$name.out"; else
  echo "{\"workflow\":\"$name\",\"status\":\"pass\",\"run_id\":\"01RUN$name\",\"stopped_at\":{\"workflow\":\"$name\",\"step\":\"a\",\"kind\":\"agent\"},\"warnings\":[],\"error\":null,\"missing_inputs\":[]}"
fi
[ -f "$SMOKE_STUB_DIR/$name.rc" ] && exit "$(cat "$SMOKE_STUB_DIR/$name.rc")"
exit 0
STUB
chmod +x "$STUB_DIR/conductor"

# stub_reset — forget calls and canned output from the previous case.
stub_reset() {
  find "$STUB_DIR" -maxdepth 1 \( -name calls -o -name drain -o -name env -o -name marker -o -name '*.out' -o -name '*.rc' \) -type f -delete
}

# stub_result WORKFLOW RC LINE — canned conductor output and exit code for one workflow.
stub_result() {
  printf '%s\n' "$3" > "$STUB_DIR/$1.out"
  echo "$2" > "$STUB_DIR/$1.rc"
}

# smoke PATH... — run with the stub; set STDOUT and EXIT.
smoke() {
  STDOUT=$(printf '%s\n' "$@" | SMOKE_CONDUCTOR="$STUB_DIR/conductor" bash "$SCRIPTS/smoke-workflows.sh" 2>/dev/null)
  EXIT=$?
}
smokes_jq() { printf '%s' "$STDOUT" | jq -e "$1" >/dev/null 2>&1 || fail "jq check failed: $1; stdout: $STDOUT"; }

case_begin "passing smokes carry the run ID and the reason"
new_repo
stub_reset
smoke .conductor/workflows/child.wf
assert_exit 0
smokes_jq '.smokes | length == 3'
smokes_jq '.smokes[0] | .workflow == "child" and .reason == "changed" and .status == "pass" and .run_id == "01RUNchild"'
smokes_jq '.smokes[1] | .workflow == "parent" and .reason == "calls child" and .status == "pass"'
smokes_jq '.smokes[2] | .workflow == "grand" and .reason == "calls parent, which calls child" and .status == "pass"'
assert_eq "workflow validate child --dry-run --json --path .
workflow validate parent --dry-run --json --path .
workflow validate grand --dry-run --json --path ." "$(cat "$STUB_DIR/calls")" "conductor calls"

case_begin "a missing required input is a skip naming the input, not a failure"
new_repo
stub_reset
stub_result parent 1 '{"workflow":"parent","status":"fail","run_id":null,"stopped_at":null,"warnings":[],"error":"Missing required input: '"'ticket_id'"' (no ticket linked)","missing_inputs":["ticket_id"]}'
smoke .conductor/workflows/parent.wf
assert_exit 0
smokes_jq '.smokes[0] | .workflow == "parent" and .status == "skip" and (.detail | contains("ticket_id"))'

case_begin "any other failed status fails the script and keeps the run ID and error"
new_repo
stub_reset
stub_result child 1 '{"workflow":"child","status":"fail","run_id":"01RUNBAD","stopped_at":{"workflow":"child","step":"s","kind":"failed"},"warnings":[],"error":"boom","missing_inputs":[]}'
smoke .conductor/workflows/child.wf
assert_exit 1
smokes_jq '.smokes[0] | .status == "fail" and .run_id == "01RUNBAD" and (.detail | contains("boom"))'
smokes_jq '.smokes[1].status == "pass"'

case_begin "a static failure object fails"
new_repo
stub_reset
stub_result child 1 '{"workflow":"child","status":"fail","run_id":null,"stopped_at":null,"warnings":[],"error":"unknown agent","missing_inputs":[]}'
smoke .conductor/workflows/child-x.wf .conductor/workflows/child.wf
assert_exit 1
smokes_jq '[.smokes[] | select(.workflow == "child")][0] | .status == "fail" and (.detail | contains("unknown agent"))'

case_begin "output with no JSON fails and keeps the text"
new_repo
stub_reset
stub_result child 1 "error: could not compile"
smoke .conductor/workflows/child.wf
assert_exit 1
smokes_jq '.smokes[0] | .status == "fail" and (.detail | contains("could not compile"))'

case_begin "a status skip object is a skip with its error as the detail"
new_repo
stub_reset
stub_result child 0 '{"workflow":"child","status":"skip","run_id":null,"stopped_at":null,"warnings":[],"error":"needs a worktree","missing_inputs":[]}'
smoke .conductor/workflows/child-x.wf
assert_exit 0
smokes_jq '[.smokes[] | select(.workflow == "child-x")][0] | .status == "pass"'
smoke .conductor/workflows/child.wf
smokes_jq '.smokes[0] | .status == "skip" and (.detail | contains("needs a worktree"))'

case_begin "a pass with warnings puts them in the detail"
new_repo
stub_reset
stub_result child 0 '{"workflow":"child","status":"pass","run_id":"01RUNW","stopped_at":null,"warnings":["env E uses input opt"],"error":null,"missing_inputs":[]}'
smoke .conductor/workflows/child.wf
assert_exit 0
smokes_jq '.smokes[0] | .status == "pass" and .run_id == "01RUNW" and (.detail | contains("ran to completion") and contains("env E uses input opt"))'

case_begin "a human SMOKE PASS line alone is not read: it fails"
new_repo
stub_reset
stub_result child 0 "SMOKE PASS  child  stopped at agent step 'a'  (run 01RUNTXT)"
smoke .conductor/workflows/child.wf
assert_exit 1
smokes_jq '.smokes[0] | .status == "fail"'

case_begin "no pipeline change: empty list, exit 0, no conductor call"
new_repo
stub_reset
smoke conductor-core/src/lib.rs
assert_exit 0
assert_eq '{"smokes":[]}' "$STDOUT" "output"
[ ! -e "$STUB_DIR/calls" ] || fail "conductor was called with nothing to smoke"

case_begin "a workflow in the inputs table gets its --input arg"
new_repo
stub_reset
commit_file "$repo" .conductor/workflows/analyze-ux.wf "workflow analyze-ux {
}" ux
smoke .conductor/workflows/analyze-ux.wf
assert_exit 0
assert_eq "workflow validate analyze-ux --dry-run --json --path . --input repo=conductor-ai" "$(cat "$STUB_DIR/calls")" "conductor calls"

case_begin "smoke_inputs: several inputs, none for other workflows"
new_repo
stub_reset
commit_file "$repo" .conductor/verify.toml 'conductor = "stubconductor"

[smoke_inputs]
child = ["repo=x", "note=two words"]' config
smoke .conductor/workflows/child-x.wf
assert_exit 0
assert_eq "workflow validate child-x --dry-run --json --path .
workflow validate other --dry-run --json --path ." "$(cat "$STUB_DIR/calls")" "conductor calls without inputs"
stub_reset
smoke .conductor/workflows/child.wf
assert_eq "workflow validate child --dry-run --json --path . --input repo=x --input note=two words
workflow validate parent --dry-run --json --path .
workflow validate grand --dry-run --json --path ." "$(cat "$STUB_DIR/calls")" "conductor calls with inputs"

case_begin "SMOKE_INPUTS reaches every smoke as --input, after the [smoke_inputs] rows"
new_repo
stub_reset
commit_file "$repo" .conductor/verify.toml '[smoke_inputs]
child = ["repo=x"]' config
STDOUT=$(printf '%s\n' .conductor/workflows/child.wf | SMOKE_INPUTS="ticket_id=01TICKET
mode=fast" SMOKE_CONDUCTOR="$STUB_DIR/conductor" bash "$SCRIPTS/smoke-workflows.sh" 2>/dev/null)
EXIT=$?
assert_exit 0
assert_eq "workflow validate child --dry-run --json --path . --input repo=x --input ticket_id=01TICKET --input mode=fast
workflow validate parent --dry-run --json --path . --input ticket_id=01TICKET --input mode=fast
workflow validate grand --dry-run --json --path . --input ticket_id=01TICKET --input mode=fast" "$(cat "$STUB_DIR/calls")" "conductor calls"

case_begin "SMOKE_INPUTS: a key [smoke_inputs] sets for the workflow keeps the config value; blank lines are ignored"
new_repo
stub_reset
commit_file "$repo" .conductor/verify.toml '[smoke_inputs]
child = ["ticket_id=01CONFIG"]' config
STDOUT=$(printf '%s\n' .conductor/workflows/child.wf | SMOKE_INPUTS="
ticket_id=01ENV

" SMOKE_CONDUCTOR="$STUB_DIR/conductor" bash "$SCRIPTS/smoke-workflows.sh" 2>/dev/null)
EXIT=$?
assert_exit 0
assert_eq "workflow validate child --dry-run --json --path . --input ticket_id=01CONFIG
workflow validate parent --dry-run --json --path . --input ticket_id=01ENV
workflow validate grand --dry-run --json --path . --input ticket_id=01ENV" "$(cat "$STUB_DIR/calls")" "conductor calls"

case_begin "an orphan template is a named skip and makes no call"
new_repo
stub_reset
smoke conductor-core/templates/orphan.wft
assert_exit 0
smokes_jq '.smokes | length == 1 and .[0].status == "skip" and (.[0].workflow | contains("orphan"))'
[ ! -e "$STUB_DIR/calls" ] || fail "conductor was called for an orphan template"

case_begin "a conductor that drains stdin does not drop the remaining targets"
new_repo
stub_reset
touch "$STUB_DIR/drain"
smoke .conductor/workflows/child.wf
assert_exit 0
smokes_jq '.smokes | length == 3 and all(.status == "pass")'
assert_eq "workflow validate child --dry-run --json --path .
workflow validate parent --dry-run --json --path .
workflow validate grand --dry-run --json --path ." "$(cat "$STUB_DIR/calls")" "conductor calls"

# --- the real database (#3469) ------------------------------------------------------
# smoke_home HOME PATH... — like smoke, with CONDUCTOR_HOME set to HOME.
smoke_home() {
  local h="$1"
  shift
  STDOUT=$(printf '%s\n' "$@" | CONDUCTOR_HOME="$h" SMOKE_CONDUCTOR="$STUB_DIR/conductor" bash "$SCRIPTS/smoke-workflows.sh" 2>/dev/null)
  EXIT=$?
}
# with_schema N — commit a migrations.rs declaring LATEST_SCHEMA_VERSION = N to $repo.
with_schema() {
  commit_file "$repo" conductor-base/src/db_base/migrations.rs "pub const LATEST_SCHEMA_VERSION: u32 = $1;" schema
}

case_begin "same schema: smokes run on the real home with no db_note"
new_repo
stub_reset
with_schema 89
home=$(scratch_conductor_home 89)
smoke_home "$home" .conductor/workflows/child-x.wf
assert_exit 0
assert_eq "$home|unset" "$(cat "$STUB_DIR/env")" "conductor env"
smokes_jq '.smokes | length == 2 and all(.status == "pass") and all(has("db_note") | not)'

case_begin "branch adds a migration: smokes run on a copy, say so, and the real database is untouched"
new_repo
stub_reset
with_schema 90
home=$(scratch_conductor_home 89)
before=$(cksum < "$home/conductor.db")
smoke_home "$home" .conductor/workflows/child-x.wf
assert_exit 0
env_home=$(cut -d'|' -f1 < "$STUB_DIR/env")
[ "$env_home" != "$home" ] || fail "the smoke ran on the real home"
assert_eq "real-data" "$(cat "$STUB_DIR/marker" 2>/dev/null)" "copy holds the real data"
[ ! -e "$env_home" ] || fail "the copy was not removed: $env_home"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "real database bytes"
smokes_jq '.smokes | length == 2 and all(.status == "pass") and all(.db_note | contains("89 to 90"))'

case_begin "branch raises only runkon-queue's schema: smokes run on a copy, and the real database is untouched"
new_repo
stub_reset
with_schema 89
home=$(scratch_conductor_home 89 7 3)
before=$(cksum < "$home/conductor.db")
export STUB_QUEUE_SCHEMA=8 STUB_POOL_SCHEMA=3
smoke_home "$home" .conductor/workflows/child-x.wf
unset STUB_QUEUE_SCHEMA STUB_POOL_SCHEMA
assert_exit 0
env_home=$(cut -d'|' -f1 < "$STUB_DIR/env")
[ "$env_home" != "$home" ] || fail "the smoke ran on the real home"
assert_eq "real-data" "$(cat "$STUB_DIR/marker" 2>/dev/null)" "copy holds the real data"
assert_eq "$before" "$(cksum < "$home/conductor.db")" "real database bytes"
smokes_jq '.smokes | length == 2 and all(.status == "pass") and all(.db_note | contains("runkon-queue schema 7 to 8"))'

case_begin "real database newer than the branch: every smoke skipped with the reason, no call"
new_repo
stub_reset
with_schema 88
smoke_home "$(scratch_conductor_home 89)" .conductor/workflows/child-x.wf
assert_exit 0
smokes_jq '.smokes | length == 2 and all(.status == "skip") and all(.detail | contains("merge the base"))'
[ ! -e "$STUB_DIR/calls" ] || fail "conductor was called against a newer database"

case_begin "unreadable database: every smoke skipped, no call"
new_repo
stub_reset
with_schema 89
home=$(scratch_dir)
echo junk > "$home/conductor.db"
smoke_home "$home" .conductor/workflows/child.wf
assert_exit 0
smokes_jq '.smokes | length == 3 and all(.status == "skip") and all(.detail | contains("could not read"))'
[ ! -e "$STUB_DIR/calls" ] || fail "conductor was called against an unreadable database"

# --- update-pr-smokes.sh ------------------------------------------------------------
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
    [ -f "$d/fail_edit" ] && { echo "boom" >&2; exit 1; }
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

SMOKE_VERIFY=$(jq -nc '{step:"verify", iteration:0, context:"PASS", markers:[], structured_output: ({passed:true, checks:[], smokes:[{workflow:"child",reason:"changed",status:"pass",run_id:"01RUNNEW",detail:""}]} | tojson)}')
NOSMOKE_VERIFY=$(jq -nc '{step:"verify", iteration:0, context:"PASS", markers:[], structured_output: ({passed:true, checks:[], smokes:[]} | tojson)}')

# update BODY VERIFY_ENTRY [ENV=VAL...] — run update-pr-smokes.sh on a PR with that body.
update() {
  find "$GH_DIR" -maxdepth 1 -type f \( -name calls -o -name edited.md -o -name fail_edit \) -delete
  printf '%s\n' "$1" > "$GH_DIR/body.md"
  local entry="$2"
  shift 2
  run_script update-pr-smokes.sh PR_NUMBER=7 "PRIOR_CONTEXTS=[$entry]" "PATH=$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" "$@"
}

case_begin "update-pr-smokes: no smokes in verify means no gh call"
update "## Summary

s" "$NOSMOKE_VERIFY"
assert_exit 0
[ ! -e "$GH_DIR/calls" ] || fail "gh was called: $(cat "$GH_DIR/calls")"

case_begin "update-pr-smokes: an existing section is replaced, the rest intact"
update "## Summary

s

## Smokes

- \`child\` (changed): pass, run \`01RUNOLD\`

## Risks and open questions

- r" "$SMOKE_VERIFY"
assert_exit 0
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *01RUNNEW*) ;; *) fail "new run ID missing: $edited" ;; esac
case "$edited" in *01RUNOLD*) fail "old section kept: $edited" ;; esac
case "$edited" in *"## Summary"*"## Smokes"*"## Risks and open questions"*"- r"*) ;; *) fail "sections out of order: $edited" ;; esac

case_begin "update-pr-smokes: with no section it is inserted before the Closes line"
update "## Summary

s

Closes #3453" "$SMOKE_VERIFY"
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *"## Smokes"*"Closes #3453"*) ;; *) fail "expected Smokes before Closes: $edited" ;; esac

case_begin "update-pr-smokes: with neither it is appended"
update "## Summary

s" "$SMOKE_VERIFY"
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *"## Summary"*"## Smokes"*01RUNNEW*) ;; *) fail "expected Smokes appended: $edited" ;; esac

case_begin "update-pr-smokes: a gh edit failure warns and exits 0"
update "## Summary

s" "$SMOKE_VERIFY"
touch "$GH_DIR/fail_edit"
run_script update-pr-smokes.sh PR_NUMBER=7 "PRIOR_CONTEXTS=[$SMOKE_VERIFY]" "PATH=$GH_DIR/bin:$PATH" GH_RETRY_DELAYS=""
assert_exit 0
assert_stderr_contains "could not update"

case_begin "update-pr-smokes: a conductor that can't splice warns, exits 0 and edits nothing (#3708)"
printf '%s\n' "## Summary" > "$GH_DIR/body.md"
rm -f "$GH_DIR/calls" "$GH_DIR/edited.md" "$GH_DIR/fail_edit"
SPLICE_DIR=$(scratch_dir)
cat > "$SPLICE_DIR/conductor" <<STUB
#!/usr/bin/env bash
case " \$* " in
  *" --replace-in "*) echo "splice stub: boom" >&2; exit 3 ;;
esac
exec ${VERIFY_CONFIG_CONDUCTOR} "\$@"
STUB
chmod +x "$SPLICE_DIR/conductor"
run_script update-pr-smokes.sh PR_NUMBER=7 "PRIOR_CONTEXTS=[$SMOKE_VERIFY]" "PATH=$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" \
  "VERIFY_CONFIG_CONDUCTOR=$SPLICE_DIR/conductor"
assert_exit 0
assert_stderr_contains "could not put the smokes in the body of PR #7"
assert_stderr_contains "splice stub: boom"
assert_stdout_contains "PR body not updated"
[ ! -e "$GH_DIR/edited.md" ] || fail "the body was edited: $(cat "$GH_DIR/edited.md")"

case_begin "update-pr-smokes: a splice that succeeds with no output says so, not 'failed (exit 0)', and shows its stderr"
printf '%s\n' "## Summary" > "$GH_DIR/body.md"
rm -f "$GH_DIR/calls" "$GH_DIR/edited.md" "$GH_DIR/fail_edit"
EMPTY_DIR=$(scratch_dir)
cat > "$EMPTY_DIR/conductor" <<STUB
#!/usr/bin/env bash
case " \$* " in
  *" --replace-in "*) echo "empty stub: nothing to say" >&2; exit 0 ;;
esac
exec ${VERIFY_CONFIG_CONDUCTOR} "\$@"
STUB
chmod +x "$EMPTY_DIR/conductor"
run_script update-pr-smokes.sh PR_NUMBER=7 "PRIOR_CONTEXTS=[$SMOKE_VERIFY]" "PATH=$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" \
  "VERIFY_CONFIG_CONDUCTOR=$EMPTY_DIR/conductor"
assert_exit 0
assert_stderr_contains "printed an empty body"
assert_stderr_contains "empty stub: nothing to say"
assert_stdout_contains "PR body not updated"
[ ! -e "$GH_DIR/edited.md" ] || fail "the body was edited: $(cat "$GH_DIR/edited.md")"

case_begin "update-pr-smokes: a pr-body.sh failure warns and is not reported as no smokes"
printf '%s\n' "## Summary" > "$GH_DIR/body.md"
rm -f "$GH_DIR/calls" "$GH_DIR/edited.md"
run_script update-pr-smokes.sh PR_NUMBER=7 "PRIOR_CONTEXTS=not json" "PATH=$GH_DIR/bin:$PATH" GH_RETRY_DELAYS=""
assert_exit 0
assert_stderr_contains "pr-body.sh failed"
assert_stdout_contains "Could not render smokes"
assert_stdout_not_contains "No workflow smokes"
[ ! -e "$GH_DIR/calls" ] || fail "gh was called: $(cat "$GH_DIR/calls")"

# --- update-pr-smokes.sh: the ## Verification record (#4022) ---------------------------
TESTED=0123456789abcdef0123456789abcdef01234567
LATER=89abcdef0123456789abcdef0123456789abcdef
SHA_VERIFY=$(jq -nc --arg sha "$TESTED" '{step:"verify", iteration:0, context:"PASS", markers:[], structured_output: ({passed:true, tested_sha:$sha, checks:[{name:"cargo clippy --workspace",status:"pass",summary:""}], smokes:[]} | tojson)}')
BOTH_VERIFY=$(jq -nc --arg sha "$TESTED" '{step:"verify", iteration:0, context:"PASS", markers:[], structured_output: ({passed:true, tested_sha:$sha, checks:[{name:"cargo clippy",status:"pass",summary:""}], smokes:[{workflow:"child",reason:"changed",status:"pass",run_id:"01RUNNEW",detail:""}]} | tojson)}')
OLD_VERIFICATION="## Summary

s

## Verification

The verify step passed at \`fedcba9876543210fedcba9876543210fedcba98\`:

- cargo clippy

<!-- conductor:verified-sha fedcba9876543210fedcba9876543210fedcba98 -->
<!-- conductor:verified-passed [\"cargo clippy\"] -->

## Smokes

- \`child\` (changed): pass, run \`01RUNOLD\`

## Risks and open questions

- r"

case_begin "update-pr-smokes: a verify with a tested commit refreshes ## Verification alone"
update "$OLD_VERIFICATION" "$SHA_VERIFY" "PR_BODY_HEAD=$LATER"
assert_exit 0
assert_context_contains "Updated the ## Verification section of PR #7."
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *"<!-- conductor:verified-sha $TESTED -->"*) ;; *) fail "new record missing: $edited" ;; esac
case "$edited" in *fedcba98765*) fail "old record kept: $edited" ;; esac
case "$edited" in *"Commits followed it: \`$LATER\`"*) ;; *) fail "later head not flagged: $edited" ;; esac
case "$edited" in *'cargo clippy -\u002dworkspace'*) ;; *) fail "-- not escaped in the passed list: $edited" ;; esac
case "$edited" in *"## Verification"*"## Smokes"*01RUNOLD*"## Risks"*) ;; *) fail "sections out of order or Smokes touched: $edited" ;; esac
assert_eq "1" "$(grep -c '^pr edit' "$GH_DIR/calls")" "pr edit calls"

case_begin "update-pr-smokes: smokes and verification go in with one edit, verification before smokes"
update "## Summary

s

Closes #9" "$BOTH_VERIFY" "PR_BODY_HEAD=$TESTED"
assert_exit 0
assert_context_contains "Updated the ## Verification and ## Smokes sections of PR #7."
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *"## Verification"*"<!-- conductor:verified-sha $TESTED -->"*"## Smokes"*01RUNNEW*"Closes #9"*) ;; *) fail "expected Verification, then Smokes, then Closes: $edited" ;; esac
case "$edited" in *"Commits followed it"*) fail "the tested head was flagged: $edited" ;; esac
assert_eq "1" "$(grep -c '^pr edit' "$GH_DIR/calls")" "pr edit calls"

case_begin "update-pr-smokes: a conductor that rejects --section verification warns and still updates the smokes"
OLDV_DIR=$(scratch_dir)
cat > "$OLDV_DIR/conductor" <<STUB
#!/usr/bin/env bash
case " \$* " in
  *" --section verification "*) echo "error: invalid value 'verification' for '--section <SECTION>'" >&2; exit 2 ;;
esac
exec ${VERIFY_CONFIG_CONDUCTOR} "\$@"
STUB
chmod +x "$OLDV_DIR/conductor"
update "## Summary

s" "$BOTH_VERIFY" "PR_BODY_HEAD=$TESTED" "VERIFY_CONFIG_CONDUCTOR=$OLDV_DIR/conductor"
assert_exit 0
assert_stderr_contains "could not put the verification record in the body of PR #7"
assert_context_contains "Updated the ## Smokes section of PR #7."
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *01RUNNEW*) ;; *) fail "smokes not updated: $edited" ;; esac
case "$edited" in *"## Verification"*) fail "verification spliced: $edited" ;; esac

# A quick check and CI at the approval (#4367).
QUICK=$(jq -nc --arg sha "$TESTED" '{step:"quick-check", iteration:0, context:"PASS", markers:["quick_passed"], structured_output: ({mode:"quick", passed:true, head:$sha, checks:[{name:"cargo clippy",status:"pass",summary:""}]} | tojson)}')
APPROVAL=$(jq -nc --arg sha "$TESTED" '{step:"approval-checks", iteration:0, context:"ran", markers:[], structured_output: ({markers:[], checks_report:"| check | result |", checks_evidence:({head:$sha} | tojson)} | tojson)}')
RECORDED="## Summary

s

## Verification

The verify step passed at \`$TESTED\`:

- cargo clippy

<!-- conductor:verified-sha $TESTED -->
<!-- conductor:verified-passed [\"cargo clippy\"] -->"

case_begin "update-pr-smokes: a quick check replaces the record of an older commit (#4367)"
update "$OLD_VERIFICATION" "$QUICK" "PR_BODY_HEAD=$TESTED"
assert_exit 0
assert_context_contains "Updated the ## Verification section of PR #7."
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *"<!-- conductor:quick-check $TESTED -->"*) ;; *) fail "the quick check is missing: $edited" ;; esac
case "$edited" in *conductor:verified-*) fail "a verify record is left: $edited" ;; esac
case "$edited" in *"## Smokes"*01RUNOLD*) ;; *) fail "Smokes touched: $edited" ;; esac

case_begin "update-pr-smokes: the approval's section replaces an older record, never one of the approved commit (#4367)"
update "$OLD_VERIFICATION" "$APPROVAL" "PR_BODY_HEAD=$TESTED"
assert_exit 0
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
case "$edited" in *"| check | result |"*"<!-- conductor:quick-check $TESTED -->"*) ;; *) fail "the table is missing: $edited" ;; esac
update "$RECORDED" "$APPROVAL" "PR_BODY_HEAD=$TESTED"
assert_exit 0
assert_context_contains "already records that verify passed on ${TESTED:0:7}"
[ ! -e "$GH_DIR/edited.md" ] || fail "the record was replaced: $(cat "$GH_DIR/edited.md")"

case_begin "update-pr-smokes: a verify without a tested commit leaves ## Verification alone"
update "$OLD_VERIFICATION" "$NOSMOKE_VERIFY" "PR_BODY_HEAD=$LATER"
assert_exit 0
assert_context_contains "No workflow smokes in this cycle; PR body unchanged."
[ ! -e "$GH_DIR/calls" ] || fail "gh was called: $(cat "$GH_DIR/calls")"

case_begin "update-pr-smokes: no verify at all leaves the body alone"
update "$OLD_VERIFICATION" "$(jq -nc '{step:"plan", iteration:0, context:"x", markers:[], structured_output:({summary:"S."}|tojson)}')" "PR_BODY_HEAD=$LATER"
assert_exit 0
assert_context_contains "PR body unchanged"
[ ! -e "$GH_DIR/calls" ] || fail "gh was called: $(cat "$GH_DIR/calls")"

# --- update-pr-smokes.sh: ## Proof of the criteria (#4365) -----------------------------------
source "$SCRIPTS/lib-criteria-proof.sh" || exit 1
OLD_PROOF='[{"criterion":"It holds","tests":[{"file":"a.rs","name":"old"}]}]'
NEW_PROOF='[{"criterion":"It holds","tests":[{"file":"a.rs","name":"renamed --> x"}]}]'
FIX_ENTRY=$(jq -nc --argjson p "$NEW_PROOF" '{step:"address-reviews", iteration:0, context:"x", markers:[], structured_output: ({context: "x", proof: $p} | tojson)}')
PROOF_BODY=$(proof_splice "$OLD_VERIFICATION" "$(proof_section "$OLD_PROOF")")

case_begin "update-pr-smokes: a fix that changed a listed test replaces the proof alone (#4365)"
update "$PROOF_BODY" "$FIX_ENTRY"
assert_exit 0
assert_context_contains "Updated the ## Proof of the criteria section of PR #7."
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
assert_eq "$NEW_PROOF" "$(proof_from_body "$edited")" "the list"
assert_eq "$(proof_splice "$OLD_VERIFICATION" "$(proof_section "$NEW_PROOF")")" "$edited" "the rest of the body"

case_begin "update-pr-smokes: the proof, the record and the smokes go in with one edit (#4365)"
update "$PROOF_BODY" "$FIX_ENTRY,$BOTH_VERIFY" "PR_BODY_HEAD=$TESTED"
assert_exit 0
assert_context_contains "Updated the ## Proof of the criteria, ## Verification and ## Smokes sections of PR #7."
edited=$(cat "$GH_DIR/edited.md" 2>/dev/null)
assert_eq "$NEW_PROOF" "$(proof_from_body "$edited")" "the list"
order=$(grep -E '^## ' <<< "$edited" | tr '\n' '|')
assert_eq "## Summary|## Proof of the criteria|## Verification|## Smokes|## Risks and open questions|" "$order" "section order"
case "$edited" in *01RUNNEW*) ;; *) fail "the smokes weren't updated: $edited" ;; esac
assert_eq "1" "$(grep -c '^pr edit' "$GH_DIR/calls")" "pr edit calls"

case_begin "update-pr-smokes: a cycle without a proof leaves the body's list alone (#4365)"
update "$PROOF_BODY" "$BOTH_VERIFY" "PR_BODY_HEAD=$TESTED"
assert_exit 0
assert_eq "$OLD_PROOF" "$(proof_from_body "$(cat "$GH_DIR/edited.md")")" "the list after both splices"

finish

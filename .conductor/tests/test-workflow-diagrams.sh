#!/usr/bin/env bash
# workflow-diagrams.sh: the PR description's ## Workflow diagrams section (#4283).
#
# The drawing itself is conductor-core's workflow::diagram, tested in Rust. Here a stub
# conductor (WORKFLOW_DIAGRAM_CONDUCTOR) draws a file as its lines, so the cases cover which
# files are drawn and how (added, changed, deleted, unchanged, a template that doesn't parse),
# the caps, the off switch and an older conductor, on any installed conductor.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUB_DIR=$(scratch_dir)
# The stub: `workflow diagram (--file|--template-file) PATH [--no-validate]`. It logs its
# arguments to STUB_LOG, fails on a file holding BROKEN, prints 25,000 more characters for a
# file holding BIG, and leaves out `//` lines, so a comment-only change draws the same.
cat > "$STUB_DIR/conductor" <<'STUB'
#!/usr/bin/env bash
[ -z "${STUB_LOG:-}" ] || echo "$*" >> "$STUB_LOG"
if [ "${1:-} ${2:-}" != "workflow diagram" ]; then
  echo "error: unrecognized subcommand '${1:-}'" >&2
  exit 2
fi
shift 2
path=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --file | --template-file) path=$2; shift 2 ;;
    *) shift ;;
  esac
done
if grep -q BROKEN "$path"; then
  echo "error: $path: parse error at line 1" >&2
  echo "second line" >&2
  exit 1
fi
printf 'flowchart TD\n'
if grep -q BIG "$path"; then
  head -c 25000 /dev/zero | tr '\0' 'x'
  printf '\n'
fi
grep -v '^//' "$path" | sed 's/^/  %% /'
STUB
chmod +x "$STUB_DIR/conductor"

# A conductor that predates the subcommand, as clap reports it.
cat > "$STUB_DIR/old-conductor" <<'STUB'
#!/usr/bin/env bash
echo "error: unrecognized subcommand 'diagram'" >&2
exit 2
STUB
chmod +x "$STUB_DIR/old-conductor"

# new_repo — a repo whose main has .conductor/workflows/{one,two}.wf, checked out on a
# feature branch; print its path.
new_repo() {
  local r
  r=$(scratch_repo) || exit 1
  commit_file "$r" .conductor/workflows/one.wf "workflow one { step-a }" "one" >/dev/null
  commit_file "$r" .conductor/workflows/two.wf "workflow two { step-b }" "two" >/dev/null
  git -C "$r" checkout -q -b feat
  echo "$r"
}

# diagrams REPO [ENV=VAL...] — run workflow-diagrams.sh in REPO against main with the stub.
diagrams() {
  local r=$1
  shift
  STUB_LOG="$TEST_TMP/stub.log"
  : > "$STUB_LOG"
  STDOUT=$(cd "$r" && env PR_BODY_BASE=main "WORKFLOW_DIAGRAM_CONDUCTOR=$STUB_DIR/conductor" \
    "STUB_LOG=$STUB_LOG" "$@" bash "$SCRIPTS/workflow-diagrams.sh" 2>"$TEST_TMP/stderr")
  EXIT=$?
  STDERR=$(cat "$TEST_TMP/stderr")
}

# count TEXT — how many lines of STDOUT contain TEXT.
count() { printf '%s\n' "$STDOUT" | grep -cF -- "$1"; }

case_begin "an added workflow shows only the PR's diagram"
R=$(new_repo)
commit_file "$R" .conductor/workflows/three.wf "workflow three { step-c }" "three"
diagrams "$R"
assert_exit 0
case "$STDOUT" in "## Workflow diagrams"*) ;; *) fail "expected the heading first: $STDOUT" ;; esac
assert_stdout_contains "<details><summary><code>.conductor/workflows/three.wf</code> (added)</summary>"
assert_stdout_contains '```mermaid'
assert_stdout_contains "workflow three { step-c }"
assert_stdout_contains "</details>"
assert_stdout_not_contains "**Base"
assert_stdout_not_contains "one.wf"
assert_eq "1" "$(count '```mermaid')" "diagrams"

case_begin "a changed workflow shows the base's diagram, unvalidated, and the PR's"
R=$(new_repo)
commit_file "$R" .conductor/workflows/one.wf "workflow one { step-a step-new }" "change"
diagrams "$R"
assert_exit 0
assert_stdout_contains "<code>.conductor/workflows/one.wf</code> (changed)"
assert_stdout_contains "**Base (\`main\`)**"
assert_stdout_contains "**This PR**"
assert_stdout_contains "workflow one { step-a }"
assert_stdout_contains "workflow one { step-a step-new }"
assert_eq "2" "$(count '```mermaid')" "diagrams"
grep -q -- "--file .conductor/workflows/one.wf$" "$STUB_LOG" \
  || fail "the PR's side is drawn from the working tree, validated: $(cat "$STUB_LOG")"
grep -q -- "--file .*/one.wf --no-validate$" "$STUB_LOG" \
  || fail "the base's side is drawn with --no-validate: $(cat "$STUB_LOG")"

case_begin "a deleted workflow is one line"
R=$(new_repo)
git -C "$R" rm -q .conductor/workflows/two.wf
git -C "$R" commit -q -m "delete"
diagrams "$R"
assert_exit 0
assert_stdout_contains "- \`.conductor/workflows/two.wf\`: deleted by this PR."
assert_stdout_not_contains '```mermaid'

case_begin "a change that draws the same diagram shows it once"
R=$(new_repo)
commit_file "$R" .conductor/workflows/one.wf "// a comment
workflow one { step-a }" "comment"
diagrams "$R"
assert_exit 0
assert_stdout_contains "The diagram is unchanged."
assert_eq "1" "$(count '```mermaid')" "diagrams"
assert_stdout_not_contains "**Base"

case_begin "a template that doesn't parse is listed, not drawn, and a .wf error is named"
R=$(new_repo)
commit_file "$R" conductor-core/templates/t.wft "BROKEN template" "template"
commit_file "$R" conductor-core/templates/good.wft "workflow good { x }" "good template"
commit_file "$R" .conductor/workflows/bad.wf "BROKEN workflow" "bad"
diagrams "$R"
assert_exit 0
assert_stdout_contains "- \`conductor-core/templates/t.wft\`: template, not drawn."
assert_stdout_contains "- \`.conductor/workflows/bad.wf\`: could not draw: error: .conductor/workflows/bad.wf: parse error at line 1"
assert_stdout_not_contains "second line"
assert_stdout_contains "<code>conductor-core/templates/good.wft</code> (added)"
grep -q -- "--template-file conductor-core/templates/good.wft$" "$STUB_LOG" \
  || fail "a template is drawn with --template-file: $(cat "$STUB_LOG")"

case_begin "past 5 diagrams, the rest are listed with the command that draws them"
R=$(new_repo)
for i in 1 2 3 4 5 6 7; do
  commit_file "$R" ".conductor/workflows/w$i.wf" "workflow w$i { s }" "w$i"
done
diagrams "$R"
assert_exit 0
assert_eq "5" "$(count '<details>')" "drawn"
assert_stdout_contains "Not drawn here (size cap):"
assert_stdout_contains "- \`.conductor/workflows/w6.wf\`: \`conductor workflow diagram --file .conductor/workflows/w6.wf\`"
assert_stdout_contains "- \`.conductor/workflows/w7.wf\`: \`conductor workflow diagram --file .conductor/workflows/w7.wf\`"
assert_eq "0" "$(grep -c -- "w7.wf" "$STUB_LOG")" "a file past the cap is not drawn"

case_begin "past 60,000 characters, the rest are listed"
R=$(new_repo)
for i in 1 2 3; do
  commit_file "$R" ".conductor/workflows/big$i.wf" "workflow big$i { BIG }" "big$i"
done
diagrams "$R"
assert_exit 0
assert_eq "2" "$(count '<details>')" "drawn"
assert_stdout_contains "- \`.conductor/workflows/big3.wf\`: \`conductor workflow diagram --file .conductor/workflows/big3.wf\`"
[ "${#STDOUT}" -lt 60500 ] || fail "section is ${#STDOUT} characters"

case_begin "PR_BODY_ROOM lowers the cap to what the body leaves"
R=$(new_repo)
commit_file "$R" .conductor/workflows/three.wf "workflow three { step-c }" "three"
diagrams "$R" PR_BODY_ROOM=50
assert_exit 0
assert_stdout_not_contains '```mermaid'
assert_stdout_contains "Not drawn here (size cap):"
assert_stdout_contains "\`conductor workflow diagram --file .conductor/workflows/three.wf\`"

case_begin "[pr_body] workflow_diagrams = false leaves the section out"
R=$(new_repo)
commit_file "$R" .conductor/workflows/three.wf "workflow three { step-c }" "three"
commit_file "$R" .conductor/pipeline.toml '[pr_body]
workflow_diagrams = false  # off' "off"
diagrams "$R"
assert_exit 0
assert_eq "" "$STDOUT" "stdout"
assert_eq "" "$(cat "$STUB_LOG")" "conductor calls"
# Any other value, or the key in another table, leaves it on.
commit_file "$R" .conductor/pipeline.toml '[ci]
workflow_diagrams = false
[pr_body]
workflow_diagrams = true' "on"
diagrams "$R"
assert_stdout_contains "## Workflow diagrams"

case_begin "no PR_BODY_BASE, or no workflow change: nothing"
R=$(new_repo)
commit_file "$R" .conductor/workflows/three.wf "workflow three { step-c }" "three"
diagrams "$R" PR_BODY_BASE=
assert_exit 0
assert_eq "" "$STDOUT" "stdout without a base"
R=$(new_repo)
commit_file "$R" README.md "readme" "docs"
commit_file "$R" .conductor/workflows/nested/x.wf "workflow x { s }" "nested"
diagrams "$R"
assert_exit 0
assert_eq "" "$STDOUT" "stdout without a workflow change"

case_begin "an older conductor: no section, exit 0, one note on stderr"
R=$(new_repo)
commit_file "$R" .conductor/workflows/three.wf "workflow three { step-c }" "three"
diagrams "$R" "WORKFLOW_DIAGRAM_CONDUCTOR=$STUB_DIR/old-conductor"
assert_exit 0
assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "has no \`workflow diagram\` (conductor older than 0.41.0)"

finish

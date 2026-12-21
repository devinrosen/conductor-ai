#!/usr/bin/env bash
# Rules every brief that lets an agent edit and commit files must carry (#4142): the `sed -i`
# rule (BSD sed on macOS reads `sed -i -E` as the backup suffix -E and leaves `<file>-E`) and
# the clean-worktree rule (`git status --short` before finishing, scratch work under $TMPDIR).
# A stray untracked file makes the queue's merge refuse. The briefs are found by their
# `can_commit: true` frontmatter, so a new editing brief can't miss the rules.
# Every brief that posts to GitHub must name `conductor github check-text` (#4176).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

AGENTS="$(cd "$SCRIPTS/.." && pwd)/agents"

# frontmatter FILE — print the lines between the first two `---` lines.
frontmatter() {
  awk 'NR == 1 && $0 != "---" { exit } NR > 1 && $0 == "---" { exit } NR > 1 { print }' "$1"
}

case_begin "every can_commit: true brief carries the sed -i and clean-worktree rules"
found=0
for brief in "$AGENTS"/*.md; do
  [ -f "$brief" ] || continue
  fm=$(frontmatter "$brief")
  grep -E '^can_commit:[[:space:]]*true[[:space:]]*$' >/dev/null <<< "$fm" || continue
  found=$((found + 1))
  name=$(basename "$brief")
  grep -F "sed -i ''" "$brief" >/dev/null || fail "$name has no \`sed -i ''\` (the BSD form)"
  grep -F '`sed -i -E' "$brief" >/dev/null || fail "$name does not name the forbidden \`sed -i -E\`"
  grep -F 'git status --short' "$brief" >/dev/null || fail "$name does not say to run \`git status --short\`"
  grep -F '$TMPDIR' "$brief" >/dev/null || fail "$name does not put scratch work under \$TMPDIR"
done
[ "$found" -gt 0 ] || fail "no can_commit: true brief found under $AGENTS"

# The ready check cites the ticket guide's sections by name (#4172). A renamed heading would
# leave the citations pointing nowhere, so each cited name must be in the brief and be a `## `
# heading in the guide.
PROMPTS="$(cd "$SCRIPTS/.." && pwd)/prompts"
GUIDE="$PROMPTS/writing-tickets.md"
ASSESS="$AGENTS/assess-ticket-readiness.md"

case_begin "every section assess-ticket-readiness cites is a heading in the ticket guide"
if [ ! -f "$GUIDE" ]; then
  fail "no ticket guide at $GUIDE"
elif [ ! -f "$ASSESS" ]; then
  fail "no assess-ticket-readiness brief at $ASSESS"
else
  for section in "Numbers and limits" "Provable criteria" "By-hand checks" "Investigations" \
    "Reversals" "Blockers"; do
    grep -F "*$section*" "$ASSESS" >/dev/null || fail "assess-ticket-readiness.md does not cite *$section*"
    grep -x -F "## $section" "$GUIDE" >/dev/null || fail "writing-tickets.md has no '## $section' heading"
  done
fi

# Every brief that posts to GitHub (an issue, a comment, a PR or a review) must tell the agent to
# run `conductor github check-text` first (#4176), so text naming a private registered repo isn't
# posted to a public one. The briefs are found by the posting commands they contain.
POSTS='gh issue (create|comment)|gh issue edit.*--body|gh pr (create|comment|review)|gh pr edit.*--body|conductor_create_gh_issue'
case_begin "every brief that posts to GitHub names conductor github check-text"
found=0
for brief in "$AGENTS"/*.md "$AGENTS"/../workflows/*/agents/*.md; do
  [ -f "$brief" ] || continue
  grep -E "$POSTS" "$brief" >/dev/null || continue
  found=$((found + 1))
  grep -F 'conductor github check-text' "$brief" >/dev/null \
    || fail "$(basename "$(dirname "$brief")")/$(basename "$brief") posts to GitHub but does not name \`conductor github check-text\`"
done
[ "$found" -gt 0 ] || fail "no posting brief found under $AGENTS"

finish

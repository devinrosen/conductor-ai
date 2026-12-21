#!/usr/bin/env bash
# Rules every brief that lets an agent edit and commit files must carry (#4142): the `sed -i`
# rule (BSD sed on macOS reads `sed -i -E` as the backup suffix -E and leaves `<file>-E`) and
# the clean-worktree rule (`git status --short` before finishing, scratch work under $TMPDIR).
# A stray untracked file makes the queue's merge refuse. The briefs are found by their
# `can_commit: true` frontmatter, so a new editing brief can't miss the rules.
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

finish

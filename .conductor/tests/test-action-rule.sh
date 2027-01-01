#!/usr/bin/env bash
# The rule "One function for each action" (#4736) is written once, in docs/interfaces.md, and the
# plan, the implementation and the review reach it by its name: developer-context.md and
# repo-context.md must name the section and its file, and the section must have that name. The
# real repo first, then copies of it with one of the three broken. It checks the names, not the
# wording. Excluded from the pipeline base (pipeline/base.toml), whose prompts are neutral.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

RULE="One function for each action"
RULE_DOC="docs/interfaces.md"
DEVELOPER=".conductor/prompts/developer-context.md"
REVIEWER=".conductor/prompts/repo-context.md"

# check_rule ROOT — print one line per problem, starting with the file it is in.
check_rule() {
  local root=$1 f
  if ! grep -qxF "## $RULE" "$root/$RULE_DOC" 2>/dev/null; then
    echo "$RULE_DOC: no section \"## $RULE\""
  fi
  for f in "$DEVELOPER" "$REVIEWER"; do
    if ! grep -F "$RULE" "$root/$f" 2>/dev/null | grep -F "$RULE_DOC" >/dev/null; then
      echo "$f: no line names \"$RULE\" and $RULE_DOC"
    fi
  done
}

# broken_copy FILE — print a new root with copies of the three files, the rule's name replaced
# in FILE.
broken_copy() {
  local root f
  root=$(scratch_dir)
  mkdir -p "$root/docs" "$root/.conductor/prompts"
  for f in "$RULE_DOC" "$DEVELOPER" "$REVIEWER"; do
    cp "$REPO_ROOT/$f" "$root/$f" || die "can't copy $f"
  done
  sed "s/$RULE/Another name/" "$REPO_ROOT/$1" > "$root/$1"
  echo "$root"
}

case_begin "the plan and review prompts name the rule's section, and docs/interfaces.md has it"
assert_eq "" "$(check_rule "$REPO_ROOT")" "problems"

case_begin "a developer-context.md that doesn't name the section is reported"
assert_eq "$DEVELOPER: no line names \"$RULE\" and $RULE_DOC" \
  "$(check_rule "$(broken_copy "$DEVELOPER")")" "problems"

case_begin "a repo-context.md that doesn't name the section is reported"
assert_eq "$REVIEWER: no line names \"$RULE\" and $RULE_DOC" \
  "$(check_rule "$(broken_copy "$REVIEWER")")" "problems"

case_begin "a docs/interfaces.md without a section of that name is reported"
assert_eq "$RULE_DOC: no section \"## $RULE\"" \
  "$(check_rule "$(broken_copy "$RULE_DOC")")" "problems"

finish

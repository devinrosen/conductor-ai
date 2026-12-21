#!/usr/bin/env bash
# Fail when a tracked file's contents or path matches a private name (#4195): the owner's
# private downstream repo names and ticket keys must not land in this public repo.
#
# The names are private too, so the list never lives in the repo. It is read from
# $CONDUCTOR_PRIVATE_NAMES when set, else $HOME/.conductor/private-names.txt: one
# case-insensitive extended regex per line, with `#` comment lines and blank lines ignored.
# Without a list (CI, another machine) the check prints why and passes.
#
# Output is redacted, because verify puts it in the PR's Verification section: a hit prints
# its path and line and the number of the pattern it matched, never the line's text, and any
# part of a path that matches a pattern is printed as <redacted>.
#
# Usage: scripts/check-private-names.sh [REPO_DIR]   (default: the current directory)
# Exit: 0 no match or no list, 1 a match, 2 a usage error, not a git repo or a bad pattern.
set -uo pipefail

if [ $# -gt 1 ]; then
  echo "usage: $0 [REPO_DIR]" >&2
  exit 2
fi
DIR="${1:-.}"

if ! git -C "$DIR" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "check-private-names: not a git work tree: $DIR" >&2
  exit 2
fi

LIST="${CONDUCTOR_PRIVATE_NAMES:-$HOME/.conductor/private-names.txt}"
if [ ! -f "$LIST" ] || [ ! -r "$LIST" ]; then
  echo "check-private-names: skipped: no name list at $LIST"
  exit 0
fi

WORK=$(mktemp -d "${TMPDIR:-/tmp}/check-private-names.XXXXXX") || exit 2
trap 'rm -rf "$WORK"' EXIT

# The live patterns: no comments, no blank lines, no trailing whitespace.
PATTERNS="$WORK/patterns"
sed -e 's/[[:space:]]*$//' -e '/^[[:space:]]*#/d' -e '/^[[:space:]]*$/d' "$LIST" > "$PATTERNS"
P_COUNT=$(wc -l < "$PATTERNS" | tr -d ' ')
if [ "$P_COUNT" -eq 0 ]; then
  echo "check-private-names: skipped: the name list at $LIST is empty"
  exit 0
fi

# redact — replace every part of each stdin line that matches a pattern with <redacted>.
redact() {
  PATTERNS_FILE="$PATTERNS" perl -e '
    open(my $f, "<", $ENV{PATTERNS_FILE}) or die;
    my @p = <$f>; chomp @p;
    while (my $l = <STDIN>) { for my $p (@p) { $l =~ s/$p/<redacted>/gi } print $l }'
}

HITS="$WORK/hits"
: > "$HITS"
FILES="$WORK/files"
: > "$FILES"
git -C "$DIR" ls-files > "$WORK/tracked" || exit 2
F_COUNT=$(wc -l < "$WORK/tracked" | tr -d ' ')

n=0
while IFS= read -r pat; do
  n=$((n + 1))
  # Contents: keep only path:line from each hit, never the text.
  git -C "$DIR" grep -n -I -i -E -e "$pat" > "$WORK/grep" 2> "$WORK/err"
  rc=$?
  if [ $rc -gt 1 ]; then
    echo "check-private-names: name-list pattern $n is not a valid regex" >&2
    exit 2
  fi
  if [ $rc -eq 0 ]; then
    cut -d: -f1,2 "$WORK/grep" | while IFS= read -r loc; do
      printf '%s\t%s: matches name-list pattern %s\n' "${loc%%:*}" "$loc" "$n"
    done >> "$HITS"
  fi
  # Paths.
  grep -i -E -e "$pat" "$WORK/tracked" > "$WORK/paths" 2> "$WORK/err"
  rc=$?
  if [ $rc -gt 1 ]; then
    echo "check-private-names: name-list pattern $n is not a valid regex" >&2
    exit 2
  fi
  if [ $rc -eq 0 ]; then
    while IFS= read -r path; do
      printf '%s\t%s: path matches name-list pattern %s\n' "$path" "$path" "$n"
    done < "$WORK/paths" >> "$HITS"
  fi
done < "$PATTERNS"

if [ ! -s "$HITS" ]; then
  echo "check-private-names: no matches ($P_COUNT patterns, $F_COUNT tracked files)"
  exit 0
fi

cut -f1 "$HITS" | sort -u > "$FILES"
H_COUNT=$(wc -l < "$HITS" | tr -d ' ')
M_COUNT=$(wc -l < "$FILES" | tr -d ' ')
cut -f2- "$HITS" | redact
echo "check-private-names: $H_COUNT match(es) in $M_COUNT tracked file(s)"
exit 1

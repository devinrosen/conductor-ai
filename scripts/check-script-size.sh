#!/usr/bin/env bash
# Hold the bash scripts of the pipeline to a size (#4426): a bash script in .conductor/scripts/
# may have at most 200 lines of code. Longer logic belongs in Python, a TOML setting or a
# `conductor pipeline` command: pipeline/README.md, "Which language a piece belongs in".
#
# A line of code is any line that isn't blank, whitespace only or a comment only (its first
# non-space character is `#`, the shebang too). A heredoc line that starts with `#` doesn't count
# either; that is accepted for a size limit.
#
# The scripts longer than 200 when the check came in are on a list, LIST_FILE, one
# `<file name> <limit>` per line (`#` comments and blank lines ignored), each held to its limit.
# A limit is never raised. A listed script at 200 or less, or one that is gone, must leave the
# list, and the check fails until it does.
#
# This check is conductor-ai's own: it and its list are in the root scripts/ folder, which the
# pipeline base never holds.
#
# Usage: scripts/check-script-size.sh [SCRIPTS_DIR [LIST_FILE]]
#   (defaults: <repo>/.conductor/scripts and <repo>/scripts/script-size-limits.txt)
# Exit: 0 every script within its limit, 1 a violation (all are reported), 2 a usage error, a
# missing folder or list, or a malformed list line.
set -uo pipefail

LIMIT=200
RULE="pipeline/README.md#which-language-a-piece-belongs-in"

if [ $# -gt 2 ]; then
  echo "usage: $0 [SCRIPTS_DIR [LIST_FILE]]" >&2
  exit 2
fi
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
DIR="${1:-$REPO/.conductor/scripts}"
LIST="${2:-$REPO/scripts/script-size-limits.txt}"
LIST_NAME="scripts/script-size-limits.txt"

if [ ! -d "$DIR" ]; then
  echo "check-script-size: not a folder: $DIR" >&2
  exit 2
fi
if [ ! -f "$LIST" ] || [ ! -r "$LIST" ]; then
  echo "check-script-size: no list at $LIST" >&2
  exit 2
fi

# code_lines FILE — the number of lines of code in FILE.
code_lines() {
  grep -cvE '^[[:space:]]*(#.*)?$' "$1"
}

# The list, read and checked first: a malformed line stops the check before any verdict.
# LISTED holds " name limit" pairs, one per line (bash 3.2: no associative arrays).
LISTED=""
listed_count=0
line_no=0
while IFS= read -r line || [ -n "$line" ]; do
  line_no=$((line_no + 1))
  # Blank and whitespace-only lines, then comment lines.
  case "$line" in
    *[![:space:]]*) ;;
    *) continue ;;
  esac
  case "${line#"${line%%[![:space:]]*}"}" in
    '#'*) continue ;;
  esac
  set -f
  # shellcheck disable=SC2086
  set -- $line
  set +f
  if [ $# -ne 2 ]; then
    echo "check-script-size: $LIST line $line_no: expected '<file name> <limit>': $line" >&2
    exit 2
  fi
  case "$2" in
    '' | *[!0-9]*)
      echo "check-script-size: $LIST line $line_no: the limit is not a number: $line" >&2
      exit 2
      ;;
  esac
  case "$1" in
    */*)
      echo "check-script-size: $LIST line $line_no: a file name, not a path: $line" >&2
      exit 2
      ;;
  esac
  LISTED="$LISTED$1 $2
"
  listed_count=$((listed_count + 1))
done < "$LIST"

# listed_limit NAME — print NAME's limit from the list; fails when it isn't listed.
listed_limit() {
  printf '%s' "$LISTED" | awk -v n="$1" '$1 == n { print $2; found = 1; exit } END { exit !found }'
}

failed=0
count=0
for f in "$DIR"/*.sh; do
  [ -f "$f" ] || continue
  count=$((count + 1))
  name=$(basename "$f")
  size=$(code_lines "$f")
  if limit=$(listed_limit "$name"); then
    if [ "$size" -le "$LIMIT" ]; then
      echo "$name: $size lines of code, $LIMIT or less: take it off the list in $LIST_NAME."
      failed=1
    elif [ "$size" -gt "$limit" ]; then
      echo "$name: $size lines of code, over its listed limit of $limit in $LIST_NAME. A listed" \
        "limit is never raised: move its policy to Python, a TOML setting or a conductor" \
        "pipeline command, or shorten it ($RULE)."
      failed=1
    fi
  elif [ "$size" -gt "$LIMIT" ]; then
    echo "$name: $size lines of code, over the limit of $LIMIT for a bash script in" \
      ".conductor/scripts/. Move its policy to Python, a TOML setting or a conductor pipeline" \
      "command, or shorten it ($RULE)."
    failed=1
  fi
done

# Listed scripts that are gone.
while read -r name _; do
  [ -n "$name" ] || continue
  if [ ! -f "$DIR/$name" ]; then
    echo "$name is on the list in $LIST_NAME but doesn't exist: take it off the list."
    failed=1
  fi
done <<EOF
$LISTED
EOF

if [ "$failed" -ne 0 ]; then
  exit 1
fi
echo "$count bash scripts, $listed_count listed, all within their limits"

#!/usr/bin/env bash
# scripts/check-private-names.sh (#4195) against a scratch repo and a made-up name list: a
# planted name in a file's contents or path fails, redacted, and passes again once removed;
# untracked files don't count; no list, a missing list and a comment-only list skip.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

command -v perl >/dev/null 2>&1 || die "perl is required"

CHECK="$REPO_ROOT/scripts/check-private-names.sh"
EMPTY_HOME=$(scratch_dir)

LIST=$(scratch_dir)/names.txt
printf '%s\n' '# made-up names, never real ones' '' 'secret-widget' 'ZZQ-[0-9]+   ' > "$LIST"

# check REPO [ENV=VAL...] — run the check on REPO with HOME at an empty dir and the given
# environment; set STDOUT and EXIT.
check() {
  local repo="$1"
  shift
  STDOUT=$(env HOME="$EMPTY_HOME" "$@" bash "$CHECK" "$repo" 2>&1)
  EXIT=$?
}

# assert_no_name — the output never holds the planted name, in any case.
assert_no_name() {
  if printf '%s' "$STDOUT" | grep -i -E -e 'secret-widget|zzq-[0-9]' >/dev/null; then
    fail "the output shows a name: $STDOUT"
  fi
}

REPO=$(scratch_repo)
commit_file "$REPO" README.md "a public repo" "init"
commit_file "$REPO" src/lib.rs "fn main() {}" "code"

case_begin "a clean repo passes"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 0
assert_stdout_contains "no matches (2 patterns, 2 tracked files)"

case_begin "a name in a file's contents fails, with the path and line but not the name"
commit_file "$REPO" docs/guide.md "line one
see Secret-Widget for details" "plant"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 1
assert_stdout_contains "docs/guide.md:2: matches name-list pattern 1"
assert_stdout_contains "1 match(es) in 1 tracked file(s)"
assert_no_name

case_begin "a name in a path fails, with the path redacted"
commit_file "$REPO" fixtures/secret-widget-app/config.toml "x = 1" "plant path"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 1
assert_stdout_contains "fixtures/<redacted>-app/config.toml: path matches name-list pattern 1"
assert_no_name

case_begin "a ticket key fails in either case"
git -C "$REPO" rm -q -r docs fixtures && git -C "$REPO" commit -q -m "remove plants"
commit_file "$REPO" src/tests.rs 'let a = "zzq-42"; let b = "ZZQ-7";' "plant key"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 1
assert_stdout_contains "src/tests.rs:1: matches name-list pattern 2"
assert_no_name

case_begin "the repo passes again once the plant is removed"
commit_file "$REPO" src/tests.rs 'let a = "TKT-42";' "remove key"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 0
assert_stdout_contains "no matches"

case_begin "an untracked file doesn't count"
echo "secret-widget" > "$REPO/notes.txt"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 0
assert_stdout_contains "no matches"
rm -f "$REPO/notes.txt"

case_begin "no list skips: the variable unset and none under HOME"
check "$REPO"
assert_exit 0
assert_stdout_contains "skipped: no name list at $EMPTY_HOME/.conductor/private-names.txt"

case_begin "the list under HOME is used when the variable is unset"
mkdir -p "$EMPTY_HOME/.conductor" && cp "$LIST" "$EMPTY_HOME/.conductor/private-names.txt"
echo "secret-widget" > "$REPO/x.md" && git -C "$REPO" add x.md
check "$REPO"
assert_exit 1
assert_no_name
git -C "$REPO" rm -q -f x.md
rm -f "$EMPTY_HOME/.conductor/private-names.txt"

case_begin "a variable naming a missing file skips and names the path"
check "$REPO" CONDUCTOR_PRIVATE_NAMES=/nonexistent/names.txt
assert_exit 0
assert_stdout_contains "skipped: no name list at /nonexistent/names.txt"

case_begin "a list of only comments and blank lines skips"
COMMENTS=$(scratch_dir)/names.txt
printf '%s\n' '# secret-widget' '' '   ' > "$COMMENTS"
commit_file "$REPO" docs/plant.md "secret-widget" "plant again"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$COMMENTS"
assert_exit 0
assert_stdout_contains "is empty"

case_begin "a pattern grep rejects exits 2"
BAD=$(scratch_dir)/names.txt
printf '%s\n' 'abc[' > "$BAD"
check "$REPO" CONDUCTOR_PRIVATE_NAMES="$BAD"
assert_exit 2

case_begin "a directory that isn't a git repo exits 2"
check "$(scratch_dir)" CONDUCTOR_PRIVATE_NAMES="$LIST"
assert_exit 2

finish

#!/usr/bin/env bash
# lib-dirty-tree.sh unit cases: the list of files a refusal for uncommitted changes names, and
# the mark on a likely `sed -i` backup (#4142).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
source "$SCRIPTS/lib-dirty-tree.sh" || exit 1

# fresh — a new repo with tracked src/a.rs, b.txt and docs/c.md; cd's into it.
fresh() {
  repo=$(scratch_repo)
  commit_file "$repo" src/a.rs "fn a() {}" "a"
  commit_file "$repo" b.txt "b" "b"
  commit_file "$repo" docs/c.md "c" "c"
  cd "$repo" || die "cd failed"
}

case_begin "a clean tree gives empty output"
fresh
assert_eq "" "$(dirty_files)" "clean tree"

case_begin "-E, -e and .bak next to a tracked file are marked as sed backups"
fresh
touch src/a.rs-E b.txt-e docs/c.md.bak
got=$(dirty_files)
for pair in "src/a.rs-E:src/a.rs" "b.txt-e:b.txt" "docs/c.md.bak:docs/c.md"; do
  case "$got" in
    *"\`${pair%%:*}\` (untracked; likely a \`sed -i\` backup of \`${pair#*:}\`: delete it)"*) ;;
    *) fail "${pair%%:*} not marked: $got" ;;
  esac
done

case_begin "an -E file with no tracked file of that name is listed unmarked"
fresh
touch foo-E
mkdir -p dir && touch dir/x && git add dir && git commit -q -m dir && touch dir-E
got=$(dirty_files)
case "$got" in *likely*) fail "marked without a tracked file: $got" ;; esac
case "$got" in *'`foo-E` (untracked)'*) ;; *) fail "foo-E not listed: $got" ;; esac
case "$got" in *'`dir-E` (untracked)'*) ;; *) fail "dir-E not listed: $got" ;; esac

case_begin "a modified tracked file is listed"
fresh
echo changed > b.txt
assert_eq '`b.txt`' "$(dirty_files)" "modified file"

case_begin "a rename lists only the new path, not its source"
fresh
git mv b.txt moved.txt
assert_eq '`moved.txt`' "$(dirty_files)" "renamed file"

case_begin "more than 10 entries are capped with 'and N more'"
fresh
for i in 01 02 03 04 05 06 07 08 09 10 11 12 13; do touch "n$i.txt"; done
got=$(dirty_files)
case "$got" in *'`n10.txt` (untracked) and 3 more') ;; *) fail "cap: $got" ;; esac
case "$got" in *n11.txt*) fail "an entry past the cap is named: $got" ;; esac

case_begin "--untracked-files=no hides untracked files"
fresh
echo changed > b.txt
touch src/a.rs-E
assert_eq '`b.txt`' "$(dirty_files --untracked-files=no)" "tracked only"

case_begin "outside a repository it prints nothing and succeeds"
cd "$(scratch_dir)" || die "cd failed"
got=$(GIT_CEILING_DIRECTORIES="$PWD/.." dirty_files)
assert_eq "0" "$?" "exit"
assert_eq "" "$got" "output"

finish

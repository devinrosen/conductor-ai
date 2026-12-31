#!/usr/bin/env bash
# lib-verify-and-merge.sh's setup (#4739): the stubs, the repository and its origin are made once per
# test file, and still no case sees what another one changed.
set -uo pipefail
source "$(dirname "$0")/lib.sh"
source "$(dirname "$0")/lib-verify-and-merge.sh"

# The case after this one checks that none of these changes are there.
case_begin "new_case: a case can commit, push to origin and replace a stub"
new_case
first_repo=$repo first_origin=$origin first_stub=$stub first_head=$head
first_base=$(git -C "$origin" rev-parse release/0.22.2)
commit_file "$repo" leftover.txt x "a commit of the first case"
git push -q origin feature
base_commit base-leftover.txt
rm "$stub/bin/gh"
printf '#!/bin/sh\necho replaced\n' > "$stub/bin/gh"
chmod +x "$stub/bin/gh"
[ "$(git rev-parse HEAD)" != "$first_head" ] || fail "the commit didn't move HEAD"
assert_eq "$(git rev-parse HEAD)" "$(git -C "$origin" rev-parse feature)" "origin's feature"
assert_eq "$(git rev-parse main)" "$(git -C "$origin" rev-parse release/0.22.2)" "origin's base"
[ "$(git -C "$origin" rev-parse release/0.22.2)" != "$first_base" ] || fail "the push didn't move origin's base"
assert_eq replaced "$(GH_STUB_DIR="$stub" "$stub/bin/gh" repo view)" "the replaced stub"

case_begin "new_case: a commit, a push to origin and a replaced stub of the case before aren't there"
new_case
[ "$repo" != "$first_repo" ] || fail "the same repository"
[ "$origin" != "$first_origin" ] || fail "the same origin"
[ "$stub" != "$first_stub" ] || fail "the same stub folder"
assert_eq "$first_head" "$head" "head"
assert_eq "$head" "$(git rev-parse HEAD)" "HEAD"
assert_eq feature "$(git symbolic-ref --short HEAD)" "branch"
[ ! -e leftover.txt ] || fail "the first case's file is there"
git diff-index --quiet HEAD || fail "the index is stale or the worktree changed"
assert_eq "" "$(git status --porcelain)" "git status"
assert_eq "$origin" "$(git remote get-url origin)" "origin URL"
assert_eq "" "$(git -C "$origin" for-each-ref refs/heads/feature)" "origin's feature"
assert_eq "$first_base" "$(git -C "$origin" rev-parse release/0.22.2)" "origin's base"
assert_eq "$first_base" "$(git rev-parse main)" "main"
[ -L "$stub/bin/gh" ] || fail "bin/gh is not a link"
assert_eq o/r "$(GH_STUB_DIR="$stub" "$stub/bin/gh" repo view)" "the shared stub"

# Root can write to a read-only file.
if [ "$(id -u)" -ne 0 ]; then
  case_begin "write_stub: writing through a stub's link fails and leaves the shared stub alone"
  new_case
  so_conductor
  answer_conductor
  for name in gh sleep date so-conductor answer-conductor; do
    before=$(cat "$stub/bin/$name")
    if (echo x > "$stub/bin/$name") 2>/dev/null; then fail "the write through bin/$name worked"; fi
    assert_eq "$before" "$(cat "$SHARED_STUBS/$name")" "the shared $name"
  done
fi

finish

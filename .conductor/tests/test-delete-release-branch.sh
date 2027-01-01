#!/usr/bin/env bash
# delete-release-branch.sh (#4783), the `release` workflow's step after the merge, against a
# scratch bare origin and a stub gh: it deletes release/<version> on origin (leased on the approved
# head) and in the checkout, keeps either with a reason, and always exits 0.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

B=release/1.2.3

# The stub gh, driven by files in $GH_STUB_DIR:
#   calls       written: every call's arguments, one line each
#   base.json   `pr list --base <branch> --state open` (default [])
#   head.json   `pr list --head <branch> --state open` (default [])
#   gh_fail     when it exists, every call fails
# Any other call fails loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
echo "$*" >> "$d/calls"
[ ! -f "$d/gh_fail" ] || { echo "HTTP 401: Bad credentials" >&2; exit 1; }
or() { if [ -f "$d/$1" ]; then cat "$d/$1"; else echo '[]'; fi; }
case " $* " in
  " pr list "*" --base "*" --state open "*) or base.json; exit 0 ;;
  " pr list "*" --head "*" --state open "*) or head.json; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

# new_release — a scratch bare origin with main and release/1.2.3 (one commit ahead), and a clone
# with a local release/1.2.3 and HEAD on chore/release-1.2.3, as the run's worktree. Sets ORIGIN,
# WT, STUB and APPROVED (the branch's tip); cds into WT.
new_release() {
  local seed
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  seed=$(scratch_repo)
  commit_file "$seed" README.md "hello" "init"
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" push -q origin main 2>/dev/null || die "push main failed"
  git -C "$seed" checkout -q -b "$B"
  commit_file "$seed" feature.txt "feature" "feat: a change (#12)"
  git -C "$seed" push -q origin "$B" 2>/dev/null || die "push $B failed"
  APPROVED=$(git -C "$ORIGIN" rev-parse "$B")
  WT=$(scratch_dir)
  git clone -q "$ORIGIN" "$WT" 2>/dev/null || die "clone failed"
  need_path "$WT" "the worktree"
  git -C "$WT" config commit.gpgsign false
  git -C "$WT" branch -q "$B" "origin/$B"
  git -C "$WT" checkout -q -b chore/release-1.2.3 "origin/$B"
  STUB=$(scratch_dir)
  write_stub "$STUB"
  cd "$WT" || die "cd failed"
}

# push_to_origin FILE MSG — a commit on origin's release/1.2.3 made from another clone.
push_to_origin() {
  local c
  c=$(scratch_dir)
  git clone -q -b "$B" "$ORIGIN" "$c" 2>/dev/null || die "clone failed"
  commit_file "$c" "$1" "$2" "$2"
  git -C "$c" push -q origin "$B" 2>/dev/null || die "push failed"
}

run_delete() { # [ENV=VAL...] — later values win
  run_script delete-release-branch.sh PATH="$STUB/bin:$PATH" GH_STUB_DIR="$STUB" GH_RETRY_DELAYS=0 \
    REPO=o/r RELEASE_BRANCH="$B" APPROVED_HEAD="$APPROVED" DELETES_BRANCH=true DRY_RUN=false "$@"
}

on_origin() { [ -n "$(git -C "$ORIGIN" for-each-ref "refs/heads/$B")" ]; }
on_local() { git rev-parse --verify --quiet "refs/heads/$B" >/dev/null; }
manual_step() { flow_output | jq -r '.release_manual_step'; }
assert_step_contains() { # TEXT
  case "$(manual_step)" in
    *"$1"*) ;;
    *) fail "release_manual_step does not contain [$1]: $(manual_step)" ;;
  esac
}

case_begin "delete-release-branch: deleted on the remote and locally"
new_release
run_delete
assert_exit 0
assert_no_markers
on_origin && fail "$B is still on origin"
on_local && fail "the local $B is still there"
assert_jq '.release_manual_step == "" and .release_branch_deleted == "true"'
assert_context_contains "Deleted $B on origin (it was at ${APPROVED:0:7})"
assert_context_contains "Deleted the local $B"
grep -q -- "--base $B --state open" "$STUB/calls" || fail "no check for PRs on the base: $(cat "$STUB/calls")"
grep -q -- "--head $B --state open" "$STUB/calls" || fail "no check for PRs on the head: $(cat "$STUB/calls")"

case_begin "delete-release-branch: already gone (a resume) is done"
run_delete
assert_exit 0
assert_jq '.release_manual_step == "" and .release_branch_deleted == "true"'
assert_context_contains "$B is already gone from origin"
assert_context_contains "There is no local $B"

case_begin "delete-release-branch: a tip moved after the merge keeps the branch on the remote"
new_release
push_to_origin late.txt "fix: late"
moved=$(git -C "$ORIGIN" rev-parse "$B")
run_delete
assert_exit 0
assert_eq "$moved" "$(git -C "$ORIGIN" rev-parse "$B")" "origin's tip"
assert_jq '.release_branch_deleted == "false"'
assert_step_contains "Delete $B on origin by hand"
assert_step_contains "isn't the approved head ${APPROVED:0:7}"
on_local && fail "the local $B, all in the approved head, is still there"

case_begin "delete-release-branch: an open PR with the branch as its base keeps it"
new_release
echo '[{"number": 7}]' > "$STUB/base.json"
run_delete
assert_exit 0
on_origin || fail "$B was deleted on origin"
assert_step_contains "$B"
assert_step_contains "#7 (base)"
assert_step_contains "deleting a PR's base closes the PR"

case_begin "delete-release-branch: an open PR with the branch as its head keeps it"
new_release
echo '[{"number": 8}]' > "$STUB/head.json"
run_delete
assert_exit 0
on_origin || fail "$B was deleted on origin"
assert_step_contains "$B"
assert_step_contains "#8 (head)"

case_begin "delete-release-branch: gh failing keeps the branch on the remote"
new_release
touch "$STUB/gh_fail"
run_delete
assert_exit 0
on_origin || fail "$B was deleted on origin"
assert_step_contains "$B"
assert_step_contains "could not check for open PRs"

case_begin "delete-release-branch: a push the remote refuses, as a branch rule does, keeps it"
new_release
cat > "$ORIGIN/hooks/pre-receive" <<'HOOK'
#!/usr/bin/env bash
while read -r old new ref; do
  case "$ref" in
    refs/heads/release/*)
      if [ "$new" = 0000000000000000000000000000000000000000 ]; then
        echo "protected branch: deleting $ref is not allowed" >&2
        exit 1
      fi ;;
  esac
done
HOOK
chmod +x "$ORIGIN/hooks/pre-receive"
run_delete
assert_exit 0
on_origin || fail "$B was deleted on origin"
assert_jq '.release_branch_deleted == "false"'
assert_step_contains "Delete $B on origin by hand"
assert_step_contains "protected branch"
assert_step_contains "only admins may bypass it"
assert_step_contains "git push origin --delete $B"

case_begin "delete-release-branch: the local branch checked out in a worktree is kept"
new_release
other=$(scratch_dir)/other
git worktree add -q "$other" "$B" 2>/dev/null || die "worktree add failed"
run_delete
assert_exit 0
on_origin && fail "$B is still on origin"
on_local || fail "the local $B, checked out in a worktree, was deleted"
assert_step_contains "Delete the local $B"
assert_step_contains "checked out in"

case_begin "delete-release-branch: a local commit not in the approved head keeps the local branch"
new_release
git checkout -q "$B"
commit_file "$WT" local.txt "local" "wip: not pushed"
git checkout -q chore/release-1.2.3
local_tip=$(git rev-parse "refs/heads/$B")
run_delete
assert_exit 0
on_origin && fail "$B is still on origin"
assert_eq "$local_tip" "$(git rev-parse "refs/heads/$B")" "the local $B"
assert_step_contains "Delete the local $B"
assert_step_contains "1 commit(s) not in the approved head"

case_begin "delete-release-branch: deletes_branch = false keeps both, with no manual step"
new_release
run_delete DELETES_BRANCH=false
assert_exit 0
on_origin || fail "$B was deleted on origin"
on_local || fail "the local $B was deleted"
assert_jq '.release_manual_step == "" and .release_branch_deleted == "false"'
assert_context_contains "[release] deletes_branch = false"
[ ! -f "$STUB/calls" ] || fail "gh was called: $(cat "$STUB/calls")"

case_begin "delete-release-branch: a dry run deletes nothing and prints what it would delete"
new_release
run_delete DRY_RUN=true
assert_exit 0
on_origin || fail "$B was deleted on origin"
on_local || fail "the local $B was deleted"
assert_stderr_contains "would delete $B on origin, leased on the approved head ${APPROVED:0:7}"
assert_stderr_contains "It would delete the local $B"
assert_context_contains "[dry run] would delete $B"
[ ! -f "$STUB/calls" ] || fail "gh was called: $(cat "$STUB/calls")"

case_begin "delete-release-branch: no approved head keeps both, with a manual step"
new_release
run_delete APPROVED_HEAD=
assert_exit 0
on_origin || fail "$B was deleted on origin"
on_local || fail "the local $B was deleted"
assert_step_contains "Delete $B by hand"
assert_step_contains "no approved head"

finish

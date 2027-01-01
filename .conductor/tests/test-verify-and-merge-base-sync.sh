#!/usr/bin/env bash
# sync-base.sh and push-base-merge.sh end to end against the stub gh of lib-verify-and-merge.sh
# (#3855): lines lost outside the conflicts git reported (#4407) and a renumbered migration (#4539).
#
# Scripts: .conductor/scripts/sync-base.sh, .conductor/scripts/push-base-merge.sh,
# .conductor/scripts/lib-base-merge.sh.
# Split from test-verify-and-merge.sh (#4696); the stub gh and the helpers these files share are in
# lib-verify-and-merge.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

# --- sync-base.sh and push-base-merge.sh (#3855) ---

run_push_merge() { # [ENV=VAL...]
  run_script push-base-merge.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 GIT_PUSH_RETRY_DELAYS= \
    HEAD_SHA="$head" PR_NUMBER=7 BASE_BRANCH="$BASE" "$@"
}

case_begin "sync-base: nobody was asked: does nothing, even when the base moved"
sync_case
base_commit base.txt
run_sync ASKED=false
assert_exit 0
assert_no_markers
assert_jq ".head_sha == \"$head\""
assert_nothing_merged

case_begin "sync-base: asked, the base didn't move: nothing to do"
sync_case
run_sync
assert_exit 0
assert_no_markers
assert_jq 'has("synced_from") | not'
assert_jq ".head_sha == \"$head\""
assert_nothing_merged

case_begin "sync-base: the base moved cleanly: merged, pushed, base_synced"
for e in ASKED=true "ASKED=false BASE_DEFERRED=true"; do
  sync_case
  base_commit base.txt
  # shellcheck disable=SC2086
  run_sync $e
  assert_exit 0
  assert_jq '.markers == ["base_synced"]'
  assert_jq ".synced_from == \"$head\""
  assert_jq ".head_sha == \"$(git rev-parse HEAD)\" and .head_sha != \"$head\""
  assert_pushed
  git merge-base --is-ancestor "origin/$BASE" HEAD || fail "the base isn't merged"
done

case_begin "sync-base: run again after the push, or after a crash before it: base_synced again"
push_head
synced=$(git rev-parse HEAD)
run_sync
assert_jq ".markers == [\"base_synced\"] and .head_sha == \"$synced\""
set_pr ".headRefOid = \"$head\""
git push -q -f origin "$head:refs/heads/feature"
run_sync
assert_exit 0
assert_jq ".markers == [\"base_synced\"] and .head_sha == \"$synced\""
assert_pushed

case_begin "sync-base: the base conflicts: merge aborted, an agent has to resolve it"
sync_case
base_commit shared.txt
run_sync
assert_exit 0
assert_jq ".markers == [\"base_conflicts\", \"base_unresolved\"] and .head_sha == \"$head\""
assert_jq ".synced_from == \"$head\""
assert_context_contains "shared.txt"
assert_nothing_merged
assert_eq "" "$(git status --porcelain)" "clean tree after the aborted merge"

case_begin "sync-base: a person's clean base merge is accepted, also when the checkout is behind it"
sync_case
base_commit base.txt
merge_base
push_head
merged=$(git rev-parse HEAD)
run_sync
assert_jq ".markers == [\"base_synced\"] and .head_sha == \"$merged\""
git reset -q --hard "$head"
run_sync
assert_exit 0
assert_jq ".markers == [\"base_synced\"] and .head_sha == \"$merged\""

case_begin "sync-base: a base merge that was resolved or edited by hand is reviewed again"
for f in shared.txt base.txt; do
  sync_case
  base_commit "$f"
  merge_base "by hand"
  push_head
  run_sync
  assert_exit 0
  assert_jq ".markers == [\"base_conflicts\"] and .head_sha == \"$(git rev-parse HEAD)\""
done

case_begin "sync-base: another new commit is refused and named"
sync_case
commit_file "$repo" more.txt more "a follow-up"
push_head
run_sync
assert_refused
assert_stderr_contains "new commits since the answer ($(git rev-parse --short=7 HEAD))"
# Also below a merge of the base.
base_commit base.txt
merge_base
push_head
run_sync
assert_refused
assert_stderr_contains "new commits since the answer"

case_begin "sync-base: a rebased head is refused, whether or not the checkout has it"
sync_case
git commit -q --amend -m "feature: reworded"
push_head
run_sync
assert_refused
assert_stderr_contains "rebased or force-pushed"
git reset -q --hard "$head"
run_sync
assert_refused
assert_stderr_contains "rebased or force-pushed"

case_begin "sync-base: uncommitted changes and a closed PR are refused; a merged PR passes"
sync_case
echo x > left.txt
run_sync
assert_refused
assert_stderr_contains "uncommitted changes"
assert_stderr_contains '`left.txt` (untracked)'
rm left.txt
set_pr '.state = "CLOSED"'
run_sync
assert_refused
set_pr '.state = "MERGED"'
run_sync
assert_exit 0
assert_no_markers
assert_jq ".head_sha == \"$head\""

case_begin "sync-base: a merged PR passes on its head only when clean base merges are all it added"
sync_case
base_commit base.txt
merge_base
push_head
set_pr '.state = "MERGED"'
merged=$(git rev-parse HEAD)
git reset -q --hard "$head"
run_sync
assert_exit 0
assert_jq ".head_sha == \"$merged\""
for f in shared.txt more.txt; do
  sync_case
  if [ "$f" = shared.txt ]; then
    base_commit "$f"
    merge_base "by hand"
  else
    commit_file "$repo" "$f" more "a follow-up"
  fi
  push_head
  set_pr '.state = "MERGED"'
  run_sync
  assert_exit 0
  assert_no_markers
  assert_jq ".head_sha == \"$head\""
done

case_begin "sync-base: commits force-pushed away are refused, not pushed back"
for moved in "" base.txt; do
  sync_case
  [ -z "$moved" ] || base_commit "$moved"
  git reset -q --hard HEAD~1
  push_head
  rewound=$(git rev-parse HEAD)
  git reset -q --hard "$head"
  run_sync
  assert_refused
  assert_stderr_contains "rebased or force-pushed"
  assert_eq "$rewound" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
done

case_begin "sync-base and push-base-merge: a dry run merges and pushes nothing"
sync_case
base_commit base.txt
run_sync DRY_RUN=true
assert_exit 0
assert_no_markers
assert_eq "$head" "$(git rev-parse HEAD)" "local head"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
merge_base
run_push_merge DRY_RUN=true
assert_exit 0
assert_jq '.outside_conflicts == ""'
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "sync-base: a git failure is an error, not a force-push"
sync_case
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_sync HEAD_SHA=abcdefabcdefabcdefabcdefabcdefabcdefabcd
assert_exit 1
assert_no_stop_marker

case_begin "sync-base: a missing input is an error"
sync_case
for e in ASKED= BASE_DEFERRED= BASE_BRANCH= HEAD_SHA=abc; do
  run_sync "$e"
  assert_exit 1
  assert_no_stop_marker
done

# conflict_case — the base conflicts in shared.txt.
conflict_case() { sync_case; base_commit shared.txt; }

case_begin "push-base-merge: one resolved merge is pushed, and again without harm"
conflict_case
merge_base "both"
for _ in 1 2; do
  run_push_merge
  assert_exit 0
  assert_jq ".head_sha == \"$(git rev-parse HEAD)\""
  assert_pushed
done

case_begin "push-base-merge: no merge, or an unfinished one, is refused"
conflict_case
git fetch -q origin
run_push_merge
assert_refused
assert_stderr_contains "were not resolved"
git merge -q "origin/$BASE" >/dev/null 2>&1
run_push_merge
assert_refused
assert_stderr_contains "left unfinished"
git merge --abort
assert_nothing_merged

case_begin "push-base-merge: an extra commit is refused"
conflict_case
merge_base "both"
commit_file "$repo" extra.txt extra "extra"
run_push_merge
assert_refused
assert_stderr_contains "is not one merge"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: a merge of something else, or an ordinary commit, is refused"
sync_case
git checkout -q -b side main && commit_file "$repo" side.txt side "side work" && git checkout -q feature
git merge -q --no-edit side >/dev/null
run_push_merge
assert_refused
assert_stderr_contains "is not one merge"
git reset -q --hard "$head"
commit_file "$repo" plain.txt plain "plain"
run_push_merge
assert_refused

case_begin "push-base-merge: conflict markers and uncommitted changes are refused"
conflict_case
merge_base "<<<<<<< HEAD
ours
=======
theirs
>>>>>>> base"
run_push_merge
assert_refused
assert_stderr_contains "conflict markers are left in shared.txt"
git reset -q --hard "$head"
merge_base "both"
echo x > left.txt
run_push_merge
assert_refused
assert_stderr_contains "uncommitted changes"
assert_stderr_contains '`left.txt` (untracked)'
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: a PR head that changed while the conflicts were resolved is refused"
conflict_case
git reset -q --hard HEAD~1
push_head
rewound=$(git rev-parse HEAD)
git reset -q --hard "$head"
merge_base "both"
run_push_merge
assert_refused
assert_stderr_contains "changed while the merge"
assert_eq "$rewound" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: a failing diff-tree pushes nothing"
conflict_case
merge_base "both"
real_git=$(command -v git)
printf '#!/bin/sh\n[ "$1" != diff-tree ] || exit 128\nexec "%s" "$@"\n' "$real_git" > "$stub/bin/git"
chmod +x "$stub/bin/git"
run_push_merge
assert_exit 1
assert_stderr_contains "could not list the files"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
rm "$stub/bin/git"

case_begin "push-base-merge at the start: a refusal names the files, pushes nothing and restores the head (#3869)"
conflict_case
git fetch -q origin
run_push_merge CONFLICT_FILES=shared.txt RESTORE_ON_REFUSE=true
assert_refused
assert_stderr_contains "the conflicts with $BASE were not resolved (conflicts in: shared.txt)"
assert_nothing_merged
git merge -q "origin/$BASE" >/dev/null 2>&1
run_push_merge CONFLICT_FILES=shared.txt RESTORE_ON_REFUSE=true
assert_refused
assert_stderr_contains "the merge of $BASE was left unfinished (conflicts in: shared.txt)"
assert_nothing_merged
assert_eq "" "$(git status --porcelain)" "clean tree"
[ ! -f "$(git rev-parse --git-path MERGE_HEAD)" ] || fail "the merge is still in progress"
merge_base "<<<<<<< HEAD
ours
=======
theirs
>>>>>>> base"
run_push_merge CONFLICT_FILES=shared.txt RESTORE_ON_REFUSE=true
assert_refused
assert_stderr_contains "conflict markers are left in shared.txt (conflicts in: shared.txt)"
assert_nothing_merged
assert_eq "" "$(git status --porcelain)" "clean tree"
merge_base "both"
commit_file "$repo" extra.txt extra "extra"
run_push_merge CONFLICT_FILES=shared.txt RESTORE_ON_REFUSE=true
assert_refused
assert_stderr_contains "is not one merge"
assert_nothing_merged

case_begin "push-base-merge: without RESTORE_ON_REFUSE the attempt stays; a bad value is an error (#3869)"
conflict_case
merge_base "<<<<<<< HEAD
ours
=======
theirs
>>>>>>> base"
attempt=$(git rev-parse HEAD)
run_push_merge CONFLICT_FILES=
assert_refused
last=$(printf '%s\n' "$STDERR" | awk 'NF { l = $0 } END { print l }')
case "$last" in *"conflicts in:"*) fail "an empty file list was named: $STDERR" ;; esac
assert_eq "$attempt" "$(git rev-parse HEAD)" "the attempt is kept"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
run_push_merge RESTORE_ON_REFUSE=maybe
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "RESTORE_ON_REFUSE must be true or false"
assert_eq "$attempt" "$(git rev-parse HEAD)" "the attempt is kept"

case_begin "push-base-merge at the start: a failed restore is named in the refusal (#3869)"
conflict_case
merge_base "<<<<<<< HEAD
ours
=======
theirs
>>>>>>> base"
real_git=$(command -v git)
printf '#!/bin/sh\n[ "$1" != reset ] || { echo "reset boom" >&2; exit 128; }\nexec "%s" "$@"\n' "$real_git" > "$stub/bin/git"
chmod +x "$stub/bin/git"
run_push_merge CONFLICT_FILES=shared.txt RESTORE_ON_REFUSE=true
assert_refused
assert_stderr_contains "the checkout could not be restored to ${head:0:7} (reset failed: reset boom)"
rm "$stub/bin/git"

case_begin "push-base-merge at the start: a resolved merge is pushed (#3869)"
conflict_case
merge_base "both"
run_push_merge CONFLICT_FILES=shared.txt RESTORE_ON_REFUSE=true
assert_exit 0
assert_jq ".head_sha == \"$(git rev-parse HEAD)\""
assert_pushed

# --- push-base-merge.sh: lines lost outside the conflicts git reported (#4407) ---

# data_t_sh VERSION_LINE [DROP] — t.sh: three marker lines kept as test data, 40 filler lines
# (without the first DROP of them) and a version line.
data_t_sh() {
  local i
  printf '%s\n' '<<<<<<< HEAD' '=======' '>>>>>>> base"'
  for ((i = 1; i <= 40; i++)); do [ "$i" -le "${2:-0}" ] || echo "case $i"; done
  printf '%s\n' "$1"
}
# data_conflict_case — sync_case with t.sh (data_t_sh), VERSION and gone.txt on both sides.
# Then feature sets the version to v3 and edits gone.txt, and the base sets it to v2 and deletes
# gone.txt: one real conflict at the end of t.sh, below its data markers, and a modify/delete
# conflict on gone.txt. VERSION and README.md have none. Sets $head to feature's reviewed head.
data_conflict_case() {
  sync_case
  git checkout -q main
  printf '%s\n' "$(data_t_sh "version v1")" > t.sh
  echo 1.0 > VERSION
  echo gone > gone.txt
  git add -A && git commit -q -m "base: t.sh" && git push -q origin main:release/0.22.2 \
    && git checkout -q feature && git merge -q --no-edit main >/dev/null || die "data_conflict_case failed"
  printf '%s\n' "$(data_t_sh "version v3")" > t.sh
  echo edited > gone.txt
  git add -A && git commit -q -m "feature: v3"
  review_head
  git checkout -q main
  printf '%s\n' "$(data_t_sh "version v2")" > t.sh
  git rm -q gone.txt
  git commit -q -am "base: v2" && git push -q origin main:release/0.22.2 && git checkout -q feature \
    || die "data_conflict_case failed"
}
# resolve_data T_SH [COMMAND] — merge origin's base into feature, write T_SH as t.sh, keep the
# base's deletion of gone.txt, run COMMAND (more of the resolution) and commit.
resolve_data() {
  git fetch -q origin
  git merge -q --no-commit --no-ff "origin/$BASE" >/dev/null 2>&1
  printf '%s\n' "$1" > t.sh
  git rm -q --ignore-unmatch gone.txt >/dev/null 2>&1
  rm -f gone.txt
  [ -z "${2:-}" ] || eval "$2"
  git add -A && git commit -q --no-edit || die "resolve_data failed"
}

case_begin "push-base-merge: marker data with one real conflict further down, everything between them removed: refused, naming the file and the lines (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3" 40)"
run_push_merge
assert_refused
assert_stderr_contains "the merge of $BASE removes lines outside the conflicts git reported: t.sh (40 lines)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: a resolution that only edits the conflict is pushed, the data markers kept (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3")"
run_push_merge
assert_exit 0
assert_jq ".head_sha == \"$(git rev-parse HEAD)\""
assert_jq '.outside_conflicts == ""'
assert_pushed
[ ! -e gone.txt ] || fail "gone.txt is back"

case_begin "push-base-merge: a version change in a file without conflicts is pushed and listed (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3")" 'echo 1.1 > VERSION'
run_push_merge
assert_exit 0
assert_jq '.outside_conflicts == "VERSION (1 line removed)"'
assert_context_contains "It also changed lines outside the conflicts in: VERSION (1 line removed)."
assert_pushed

case_begin "push-base-merge: a file deleted outside a conflict is refused; one a parent deleted is not (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3")" 'git rm -q README.md'
run_push_merge
assert_refused
assert_stderr_contains "removes lines outside the conflicts git reported: README.md (deleted)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
git reset -q --hard "$head"
resolve_data "$(data_t_sh "version v2+v3")"
git cat-file -e "HEAD^1:gone.txt" || fail "feature lacks gone.txt"
if git cat-file -e HEAD:gone.txt 2>/dev/null; then fail "the resolution kept gone.txt"; fi
run_push_merge
assert_exit 0
assert_jq '.outside_conflicts == ""'
assert_pushed

case_begin "push-base-merge: RESTORE_ON_REFUSE restores the checkout after lines lost outside the conflicts (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3" 40)"
run_push_merge CONFLICT_FILES="gone.txt, t.sh" RESTORE_ON_REFUSE=true
assert_refused
assert_stderr_contains "outside the conflicts git reported: t.sh (40 lines) (conflicts in: gone.txt, t.sh)"
assert_nothing_merged
assert_eq "" "$(git status --porcelain)" "clean tree"
[ ! -f "$(git rev-parse --git-path MERGE_HEAD)" ] || fail "the merge is still in progress"

case_begin "push-base-merge: 20 lines lost outside the conflicts are pushed and listed, 21 are refused (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3" 20)"
run_push_merge
assert_exit 0
assert_jq '.outside_conflicts == "t.sh (20 lines removed)"'
assert_pushed
git reset -q --hard "$head"
git push -q -f origin feature
resolve_data "$(data_t_sh "version v2+v3" 21)"
run_push_merge
assert_refused
assert_stderr_contains "t.sh (21 lines)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: an agent's own markers are refused beside marker data (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "<<<<<<< HEAD
version v3
=======
version v2
>>>>>>> origin/$BASE")"
run_push_merge
assert_refused
assert_stderr_contains "conflict markers are left in t.sh"
git reset -q --hard "$head"
resolve_data "$(data_t_sh '>>>>>>> base"')"
run_push_merge
assert_refused
assert_stderr_contains "conflict markers are left in t.sh"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: a failing merge-tree is an error and pushes nothing (#4407)"
data_conflict_case
resolve_data "$(data_t_sh "version v2+v3")"
real_git=$(command -v git)
printf '#!/bin/sh\nfor a; do [ "$a" != merge-tree ] || exit 128; done\nexec "%s" "$@"\n' "$real_git" > "$stub/bin/git"
chmod +x "$stub/bin/git"
run_push_merge
assert_exit 1
assert_no_stop_marker
assert_stderr_contains "could not compare the merge of $BASE with git's own"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"
rm "$stub/bin/git"

# --- push-base-merge.sh: a renumbered migration (#4539) ---

# migration_sql VERSION TABLE [DROP] — a migration of 64 lines: its version in a comment and a
# pragma, and a table of 60 columns, without the first DROP of them. Big enough that git's
# rename detection pairs it with its renumbered copy.
migration_sql() {
  local i
  printf -- '-- Migration %s\n' "$1"
  printf 'CREATE TABLE %s (\n' "$2"
  for ((i = 1; i <= 60; i++)); do [ "$i" -le "${3:-0}" ] || echo "  column_$i TEXT,"; done
  printf '%s\n' '  id TEXT PRIMARY KEY' ');' "PRAGMA user_version = $1;"
}
# migration_case — sync_case where feature adds db/migrations/119_mine.sql and the base adds
# db/migrations/119_base.sql, the same version, besides a conflict in shared.txt. Sets $head to
# feature's reviewed head.
migration_case() {
  sync_case
  mkdir -p db/migrations
  migration_sql 119 mine > db/migrations/119_mine.sql
  git add -A && git commit -q -m "feature: migration 119"
  review_head
  git checkout -q main
  mkdir -p db/migrations
  migration_sql 119 base > db/migrations/119_base.sql
  echo base > shared.txt
  git add -A && git commit -q -m "base: migration 119" && git push -q origin main:release/0.22.2 \
    && git checkout -q feature || die "migration_case failed"
}
# resolve_migration COMMAND — merge origin's base into feature, resolve shared.txt keeping both
# sides, run COMMAND (what the resolution does to the migrations) and commit.
resolve_migration() {
  git fetch -q origin
  git merge -q --no-commit --no-ff "origin/$BASE" >/dev/null 2>&1
  echo both > shared.txt
  eval "$1"
  git add -A && git commit -q --no-edit || die "resolve_migration failed"
}

case_begin "push-base-merge: this branch's migration renumbered after the base took its version is pushed, and outside_conflicts names the old and new file (#4539)"
migration_case
resolve_migration 'git mv db/migrations/119_mine.sql db/migrations/120_mine.sql
  migration_sql 120 mine > db/migrations/120_mine.sql'
run_push_merge
assert_exit 0
assert_jq ".head_sha == \"$(git rev-parse HEAD)\""
assert_jq '.outside_conflicts == "db/migrations/119_mine.sql (renamed to db/migrations/120_mine.sql)"'
assert_context_contains "db/migrations/119_mine.sql (renamed to db/migrations/120_mine.sql)"
assert_pushed

case_begin "push-base-merge: still refused: this branch's migration deleted with no new file (#4539)"
migration_case
resolve_migration 'git rm -q db/migrations/119_mine.sql'
run_push_merge
assert_refused
assert_stderr_contains "removes lines outside the conflicts git reported: db/migrations/119_mine.sql (deleted)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: still refused: a renamed migration that came from the base branch (#4539)"
migration_case
resolve_migration 'git mv db/migrations/119_base.sql db/migrations/120_base.sql
  migration_sql 120 base > db/migrations/120_base.sql'
run_push_merge
assert_refused
assert_stderr_contains "removes lines outside the conflicts git reported: db/migrations/119_base.sql (deleted)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: still refused: a renamed migration that loses more than MAX_LOST_LINES lines (#4539)"
migration_case
resolve_migration 'git mv db/migrations/119_mine.sql db/migrations/120_mine.sql
  migration_sql 120 mine 21 > db/migrations/120_mine.sql'
run_push_merge
assert_refused
assert_stderr_contains "removes lines outside the conflicts git reported: db/migrations/119_mine.sql (renamed to db/migrations/120_mine.sql, 23 lines)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "push-base-merge: still refused: this branch's migration moved to a new file in another folder (#4539)"
migration_case
resolve_migration 'mkdir -p db/other && git mv db/migrations/119_mine.sql db/other/120_mine.sql
  migration_sql 120 mine > db/other/120_mine.sql'
run_push_merge
assert_refused
assert_stderr_contains "removes lines outside the conflicts git reported: db/migrations/119_mine.sql (deleted)"
assert_eq "$head" "$(git -C "$origin" rev-parse feature)" "origin feature ref"

case_begin "hand_changed_files: a failing diff-tree keeps its exit code in BASE_MERGE_ERROR (#4407)"
hc=$(mktemp -d "${TMPDIR:-/tmp}/hand_changed_case.XXXXXX")
(
  cd "$hc" && git init -q -b main . && git config user.email t@t && git config user.name t
  echo a > f && git add f && git commit -qm base
  git checkout -qb side && echo b > g && git add g && git commit -qm side
  git checkout -q main && echo c > h && git add h && git commit -qm main
  git merge -q --no-ff -m merge side
  real_git=$(command -v git)
  mkdir bin && printf '#!/bin/sh\n[ "$1" != diff-tree ] || exit 128\nexec "%s" "$@"\n' "$real_git" > bin/git
  chmod +x bin/git
  PATH="$hc/bin:$PATH"
  # shellcheck source=/dev/null
  . "$SCRIPTS/lib-base-merge.sh"
  hand_changed_files HEAD && echo "unexpected success" && exit 1
  printf '%s' "$BASE_MERGE_ERROR"
) > "$hc.out" 2>&1
assert_eq "git diff-tree exited 128" "$(cat "$hc.out")" "BASE_MERGE_ERROR"
rm -rf "$hc" "$hc.out"

finish

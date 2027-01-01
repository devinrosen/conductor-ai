#!/usr/bin/env bash
# paired-start-pr.sh (#4389), `paired-start`'s eighth step: it pushes the branch and opens its PR
# into release/<host version>, or updates the one that is open, and emits the PR as
# paired_pr_number and paired_pr_url, and again as pr_number and pr_url (#4794). `gh` is a stub;
# the origin is a real bare repo. Not in the pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

export GH_RETRY_DELAYS=0 GIT_PUSH_RETRY_DELAYS=0

BIN=$(scratch_dir)
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
echo "gh $*" >> "$STUB_DIR/calls"
case "$*" in
  "pr list --repo acme/host --head feat/pair --base release/0.46.0 "*) cat "$STUB_DIR/prs.json" ;;
  "pr create --repo acme/host --base release/0.46.0 --head feat/pair "*)
    echo '[{"number": 55, "url": "https://github.com/acme/host/pull/55"}]' > "$STUB_DIR/prs.json"
    echo "https://github.com/acme/host/pull/55" ;;
  "pr edit 56 --repo acme/host "*) ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh"

# setup PRS — a worktree on feat/pair with one commit that origin's release/0.46.0 lacks; PRS is
# what `gh pr list` answers until a PR is created.
setup() {
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  printf '%s\n' "$1" > "$STUB_DIR/prs.json"
  ORIGIN="$(scratch_dir)/origin.git"
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  WT=$(scratch_repo)
  commit_file "$WT" a.txt a init
  git -C "$WT" remote add origin "$ORIGIN"
  git -C "$WT" push -q origin main:refs/heads/release/0.46.0 2>/dev/null || die "push failed"
  git -C "$WT" checkout -q -b feat/pair
  commit_file "$WT" Cargo.toml '[patch.crates-io]' "build: take runkon from its release/0.30.0 branch"
  HEAD_SHA=$(git -C "$WT" rev-parse HEAD)
  cd "$WT" || die "cd failed"
}
open_pr() { # [ENV=VAL...]
  run_script paired-start-pr.sh PATH="$BIN:$PATH" LIBRARY=runkon LIBRARY_VERSION=0.30.0 \
    LIBRARY_REPO=acme/runkon HOST_VERSION=0.46.0 HOST_REPO=acme/host DRY_RUN=false "$@"
}
calls() {
  touch "$STUB_DIR/calls"
  grep -c -- "$1" "$STUB_DIR/calls" || true
}

case_begin "paired-start-pr: a PR it opens is emitted as pr_number and pr_url too"
setup '[]'
open_pr
assert_exit 0
assert_context_contains "Opened PR #55 into release/0.46.0"
assert_eq 1 "$(calls '^gh pr create ')" "PRs created"
assert_jq ".paired_pr_number == \"55\" and .paired_pr_url == \"https://github.com/acme/host/pull/55\" and .paired_pr_head == \"$HEAD_SHA\""
assert_jq '.pr_number == "55" and .pr_url == "https://github.com/acme/host/pull/55"'
assert_eq "$HEAD_SHA" "$(git -C "$ORIGIN" rev-parse refs/heads/feat/pair)" "the branch on origin"

case_begin "paired-start-pr: a PR already open is emitted as pr_number and pr_url too"
setup '[{"number": 56, "url": "https://github.com/acme/host/pull/56"}]'
open_pr
assert_exit 0
assert_context_contains "Updated PR #56 into release/0.46.0"
assert_eq 0 "$(calls '^gh pr create ')" "PRs created"
assert_eq 1 "$(calls '^gh pr edit 56 ')" "descriptions updated"
assert_jq ".paired_pr_number == \"56\" and .paired_pr_url == \"https://github.com/acme/host/pull/56\" and .paired_pr_head == \"$HEAD_SHA\""
assert_jq '.pr_number == "56" and .pr_url == "https://github.com/acme/host/pull/56"'

finish

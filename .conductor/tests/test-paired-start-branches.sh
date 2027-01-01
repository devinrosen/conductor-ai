#!/usr/bin/env bash
# paired-start-branches.sh (#4389): a missing release branch is created from main through the
# GitHub API, an existing one isn't moved, and the worktree's base becomes the host's release
# branch. `gh` and `conductor` are stubs; the host's origin is a real bare repo, where the stub's
# POST creates the branch. Not in the pipeline base, like the script.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

export GH_RETRY_DELAYS=0

BIN=$(scratch_dir)
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
# Branches are files in $STUB_DIR/refs/<repo>/<branch>, holding the SHA; main's is $MAIN_SHA.
echo "gh $*" >> "$STUB_DIR/calls"
args="$*"
case "$*" in
  "api repos/"*"/git/ref/heads/"*)
    path="${args#api repos/}"; path="${path%% *}"
    repo="${path%%/git/*}"; branch="${path#*/git/ref/heads/}"
    f="$STUB_DIR/refs/$repo/$branch"
    if [ -f "$f" ]; then cat "$f"; else echo "gh: Not Found (HTTP 404)" >&2; exit 1; fi ;;
  "api repos/"*"/commits/main --jq .sha") echo "$MAIN_SHA" ;;
  "api -X POST repos/"*"/git/refs "*)
    repo="${args#api -X POST repos/}"; repo="${repo%%/git/refs*}"
    ref="${args#*ref=refs/heads/}"; ref="${ref%% *}"
    sha="${args##*sha=}"
    mkdir -p "$(dirname "$STUB_DIR/refs/$repo/$ref")"
    echo "$sha" > "$STUB_DIR/refs/$repo/$ref"
    [ "$repo" != acme/host ] || git -C "$ORIGIN" update-ref "refs/heads/$ref" "$sha" ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
cat > "$BIN/conductor" <<'STUB'
#!/usr/bin/env bash
echo "conductor $*" >> "$STUB_DIR/calls"
case "$*" in
  "worktree set-base-branch "*) ;;
  *) echo "conductor stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh" "$BIN/conductor"

setup() {
  local seed
  STUB_DIR=$(scratch_dir)
  export STUB_DIR
  ORIGIN="$(scratch_dir)/origin.git"
  export ORIGIN
  git init -q --bare "$ORIGIN" || die "git init --bare failed"
  git -C "$ORIGIN" symbolic-ref HEAD refs/heads/main
  seed=$(scratch_repo)
  commit_file "$seed" a.txt a init
  git -C "$seed" remote add origin "$ORIGIN"
  git -C "$seed" push -q origin main 2>/dev/null || die "push failed"
  MAIN_SHA=$(git -C "$seed" rev-parse HEAD)
  export MAIN_SHA
  WT="$(scratch_dir)/chore-paired-start-0.46.0"
  git clone -q "$ORIGIN" "$WT" 2>/dev/null || die "clone failed"
  cd "$WT" || die "cd failed"
}
branches() { # [ENV=VAL...]
  run_script paired-start-branches.sh PATH="$BIN:$PATH" LIBRARY_REPO=acme/runkon LIBRARY_VERSION=0.27.0-alpha \
    HOST_REPO=acme/host HOST_VERSION=0.46.0 REPO_NAME=host DRY_RUN=false "$@"
}
calls() {
  touch "$STUB_DIR/calls"
  grep -c -- "$1" "$STUB_DIR/calls" || true
}

case_begin "step 2: a missing branch is created from main, in both repos"
setup
branches
assert_exit 0
assert_eq 2 "$(calls '^gh api -X POST ')" "branches created"
grep -xF "gh api -X POST repos/acme/runkon/git/refs -f ref=refs/heads/release/0.27.0-alpha -f sha=$MAIN_SHA" "$STUB_DIR/calls" >/dev/null \
  || fail "the library's branch wasn't created from main: $(cat "$STUB_DIR/calls")"
grep -xF "gh api -X POST repos/acme/host/git/refs -f ref=refs/heads/release/0.46.0 -f sha=$MAIN_SHA" "$STUB_DIR/calls" >/dev/null \
  || fail "the host's branch wasn't created from main: $(cat "$STUB_DIR/calls")"
assert_eq "$MAIN_SHA" "$(git -C "$ORIGIN" rev-parse refs/heads/release/0.46.0)" "release/0.46.0 on origin"
assert_eq 1 "$(calls '^conductor worktree set-base-branch host chore-paired-start-0.46.0 release/0.46.0$')" "set-base-branch"
assert_context_contains "Created: acme/runkon release/0.27.0-alpha from main"

case_begin "step 2: an existing branch isn't moved"
setup
mkdir -p "$STUB_DIR/refs/acme/runkon/release" "$STUB_DIR/refs/acme/host/release"
echo 1111111111111111111111111111111111111111 > "$STUB_DIR/refs/acme/runkon/release/0.27.0-alpha"
echo "$MAIN_SHA" > "$STUB_DIR/refs/acme/host/release/0.46.0"
git -C "$ORIGIN" update-ref refs/heads/release/0.46.0 "$MAIN_SHA"
branches
assert_exit 0
assert_eq 0 "$(calls '^gh api -X POST ')" "branches created"
assert_eq 0 "$(calls 'commits/main')" "reads of main"
assert_eq 1111111111111111111111111111111111111111 "$(cat "$STUB_DIR/refs/acme/runkon/release/0.27.0-alpha")" "the library's branch"
assert_eq 1 "$(calls '^conductor worktree set-base-branch ')" "set-base-branch"
assert_context_contains "Already there, left as they are: acme/runkon release/0.27.0-alpha, acme/host release/0.46.0"

case_begin "step 2: the worktree's branch is brought up to the release branch"
setup
seed=$(scratch_repo)
git -C "$seed" fetch -q "$ORIGIN" main 2>/dev/null && git -C "$seed" reset -q --hard FETCH_HEAD
commit_file "$seed" b.txt b "on the release branch"
git -C "$seed" push -q "$ORIGIN" HEAD:refs/heads/release/0.46.0 2>/dev/null || die "push failed"
mkdir -p "$STUB_DIR/refs/acme/host/release"
git -C "$ORIGIN" rev-parse refs/heads/release/0.46.0 > "$STUB_DIR/refs/acme/host/release/0.46.0"
branches
assert_exit 0
assert_eq "$(git -C "$ORIGIN" rev-parse refs/heads/release/0.46.0)" "$(git rev-parse HEAD)" "the worktree's HEAD"
assert_context_contains "was fast-forwarded to release/0.46.0"

case_begin "step 2: commits of the worktree's own, or uncommitted changes, refuse"
setup
commit_file "$WT" own.txt own "a commit of its own"
seed=$(scratch_repo)
git -C "$seed" fetch -q "$ORIGIN" main 2>/dev/null && git -C "$seed" reset -q --hard FETCH_HEAD
commit_file "$seed" b.txt b "on the release branch"
git -C "$seed" push -q "$ORIGIN" HEAD:refs/heads/release/0.46.0 2>/dev/null || die "push failed"
mkdir -p "$STUB_DIR/refs/acme/host/release" "$STUB_DIR/refs/acme/runkon/release"
echo x > "$STUB_DIR/refs/acme/host/release/0.46.0"
echo x > "$STUB_DIR/refs/acme/runkon/release/0.27.0-alpha"
branches
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: the worktree's branch has commits of its own"
setup
echo changed > a.txt
branches
assert_exit 1
assert_stderr_contains "has uncommitted changes"

case_begin "step 2: a failed read of a branch fails, and creates nothing"
setup
PATH_FAIL=$(scratch_dir)
printf '#!/usr/bin/env bash\necho "gh $*" >> "$STUB_DIR/calls"\necho "gh: HTTP 500" >&2\nexit 1\n' > "$PATH_FAIL/gh"
chmod +x "$PATH_FAIL/gh"
run_script paired-start-branches.sh PATH="$PATH_FAIL:$BIN:$PATH" LIBRARY_REPO=acme/runkon LIBRARY_VERSION=0.27.0-alpha \
  HOST_REPO=acme/host HOST_VERSION=0.46.0 REPO_NAME=host DRY_RUN=false
assert_exit 1
assert_stderr_contains "could not read the branch release/0.27.0-alpha of acme/runkon"
assert_eq 0 "$(calls ' -X POST ')" "branches created"

case_begin "step 2: a dry run creates nothing"
setup
branches CONDUCTOR_DRY_RUN=true
assert_exit 0
[ ! -f "$STUB_DIR/calls" ] || fail "called something: $(cat "$STUB_DIR/calls")"

finish

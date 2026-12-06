#!/usr/bin/env bash
# lib-path.sh (#3571): lib_path finds a library or sibling script in the calling file's
# folder, then $CONDUCTOR_PIPELINE_REPO/scripts, then $CONDUCTOR_PIPELINE_BASE/scripts; and a
# repo override of a base script runs with no library copies.
set -uo pipefail
source "$(dirname "$0")/lib.sh"

# make_layers — scratch own/repo/base dirs (each with scripts/); sets OWN REPO BASE.
make_layers() {
  OWN=$(cd "$(scratch_dir)" && pwd); REPO=$(cd "$(scratch_dir)" && pwd); BASE=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$REPO/scripts" "$BASE/scripts"
  # The caller: a script that sources lib-path.sh from its own folder, then asks for NAME.
  cp "$SCRIPTS/lib-path.sh" "$OWN/lib-path.sh"
  cat > "$OWN/caller.sh" <<'EOF2'
#!/usr/bin/env bash
set -u
source "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh"
lib_path "$1"
EOF2
}

# resolve NAME [ENV=VAL...] — run the caller; STDOUT/STDERR/EXIT.
resolve() {
  local name="$1" errf
  shift
  errf=$(mktemp "${TMPDIR:-/tmp}/pipeline-test-err.XXXXXX")
  STDOUT=$(env "$@" bash "$OWN/caller.sh" "$name" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

case_begin "the calling file's own folder wins over the repo and the base"
make_layers
echo own > "$OWN/lib-x.sh"; echo repo > "$REPO/scripts/lib-x.sh"; echo base > "$BASE/scripts/lib-x.sh"
resolve lib-x.sh "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$OWN/lib-x.sh" "$STDOUT" "resolved path"

case_begin "the repo wins over the base"
make_layers
echo repo > "$REPO/scripts/lib-x.sh"; echo base > "$BASE/scripts/lib-x.sh"
resolve lib-x.sh "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$REPO/scripts/lib-x.sh" "$STDOUT" "resolved path"

case_begin "falls back to the base"
make_layers
echo base > "$BASE/scripts/lib-x.sh"
resolve lib-x.sh "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/lib-x.sh" "$STDOUT" "resolved path"

case_begin "unset or empty variables are skipped"
make_layers
echo base > "$BASE/scripts/lib-x.sh"
resolve lib-x.sh CONDUCTOR_PIPELINE_REPO= "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/lib-x.sh" "$STDOUT" "resolved path"
echo own > "$OWN/lib-y.sh"
resolve lib-y.sh
assert_exit 0; assert_eq "$OWN/lib-y.sh" "$STDOUT" "own folder with no variables"

case_begin "a missing file exits 1 and lists the folders searched"
make_layers
resolve lib-nope.sh "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 1; assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "lib-nope.sh not found"
assert_stderr_contains "$BASE/scripts"

case_begin "a name with a slash is refused"
make_layers
echo own > "$OWN/lib-x.sh"
resolve ../caller.sh "CONDUCTOR_PIPELINE_REPO=$REPO"
assert_exit 1; assert_stderr_contains "bare file name"
resolve sub/lib-x.sh
assert_exit 1

case_begin "finds the caller's folder when called from a function, via a relative script path"
make_layers
echo own > "$OWN/lib-x.sh"
cat > "$OWN/fn.sh" <<'EOF2'
source "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh"
f() { lib_path lib-x.sh; }
f
EOF2
STDOUT=$(cd "$OWN" && bash fn.sh 2>&1); EXIT=$?
assert_exit 0; assert_eq "$OWN/lib-x.sh" "$STDOUT" "resolved path"

# A repo override with no library copies: a copy of a real library-loading script.
case_begin "a repo override with no library copies runs against the base layer"
repo=$(scratch_repo)
cd "$repo" || die "cd failed"
commit_file "$repo" README.md base base
git update-ref refs/remotes/origin/main HEAD
git checkout -q -b feature
commit_file "$repo" src/lib.rs "fn x() {}" "A"
mkdir -p "$repo/.conductor/scripts"
cp "$SCRIPTS/detect-file-types.sh" "$repo/.conductor/scripts/detect-file-types.sh"
override="$repo/.conductor/scripts/detect-file-types.sh"
STDOUT=$(env "CONDUCTOR_PIPELINE_REPO=$repo/.conductor" "CONDUCTOR_PIPELINE_BASE=$REPO_ROOT/.conductor" \
  BASE_BRANCH=main bash "$override" 2>/dev/null); EXIT=$?
assert_exit 0; assert_marker has_code_changes

case_begin "the same override fails clearly with no base to fall back to"
errf=$(mktemp "${TMPDIR:-/tmp}/pipeline-test-err.XXXXXX")
STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO BASE_BRANCH=main bash "$override" 2>"$errf"); EXIT=$?
STDERR=$(cat "$errf"); rm -f "$errf"
assert_exit_nonzero
assert_stderr_contains "lib-path.sh"

finish

#!/usr/bin/env bash
# lib-path.sh (#3571): lib_path finds a library or sibling script in the calling file's
# folder, then $CONDUCTOR_PIPELINE_REPO/scripts, then $CONDUCTOR_PIPELINE_BASE/scripts; and a
# repo override of a base script runs with no library copies.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# make_layers — scratch own/repo/base dirs (each with scripts/); sets OWN REPO BASE.
make_layers() {
  OWN=$(cd "$(scratch_dir)" && pwd); REPO=$(cd "$(scratch_dir)" && pwd); BASE=$(cd "$(scratch_dir)" && pwd)
  mkdir -p "$REPO/scripts" "$BASE/scripts"
  # The caller: a script that sources lib-path.sh from its own folder, then asks for NAME.
  cp "$SCRIPTS/lib-path.sh" "$OWN/lib-path.sh"
  cat > "$OWN/caller.sh" <<'EOF2'
#!/usr/bin/env bash
set -u
source "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh" || exit 1
lib_path "$1"
EOF2
}

# resolve NAME [ENV=VAL...] — run the caller; STDOUT/STDERR/EXIT.
resolve() {
  local name="$1" errf
  shift
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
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
source "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh" || exit 1
f() { lib_path lib-x.sh; }
f
EOF2
STDOUT=$(cd "$OWN" && bash fn.sh 2>&1); EXIT=$?
assert_exit 0; assert_eq "$OWN/lib-x.sh" "$STDOUT" "resolved path"

case_begin "a name without an ending finds x.sh (#4127)"
make_layers
echo base > "$BASE/scripts/x.sh"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "resolved path"

case_begin "a name without an ending finds x.py"
make_layers
echo repo > "$REPO/scripts/x.py"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$REPO/scripts/x.py" "$STDOUT" "resolved path"

case_begin "the exact name wins over x.py in one folder"
make_layers
echo repo > "$REPO/scripts/x"; echo repo > "$REPO/scripts/x.py"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO"
assert_exit 0; assert_eq "$REPO/scripts/x" "$STDOUT" "resolved path"

case_begin "x.sh and x.py in one folder are an error naming both"
make_layers
echo repo > "$REPO/scripts/x.sh"; echo repo > "$REPO/scripts/x.py"; echo base > "$BASE/scripts/x.sh"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 1; assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "more than one file"
assert_stderr_contains "$REPO/scripts/x.py"
assert_stderr_contains "$REPO/scripts/x.sh"

case_begin "backup, hidden and data files never match a name without an ending"
make_layers
echo repo > "$REPO/scripts/x.sh.bak"; echo repo > "$REPO/scripts/.x.sh"; echo repo > "$REPO/scripts/x.md"
echo base > "$BASE/scripts/x.sh"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "resolved path"

case_begin "the repo's x.py beats the base's x.sh"
make_layers
echo repo > "$REPO/scripts/x.py"; echo base > "$BASE/scripts/x.sh"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$REPO/scripts/x.py" "$STDOUT" "resolved path"

# base_caller NAME — like resolve, from a caller that sits in the base's scripts folder.
base_caller() {
  cp "$OWN/lib-path.sh" "$OWN/caller.sh" "$BASE/scripts/"
  OWN="$BASE/scripts" resolve "$1" "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
}

case_begin "a base caller takes the repo's x.py over its own x.sh"
make_layers
echo repo > "$REPO/scripts/x.py"; echo base > "$BASE/scripts/x.sh"
base_caller x
assert_exit 0; assert_eq "$REPO/scripts/x.py" "$STDOUT" "resolved path"

# The engine's list of script endings (#4162), as a repo with `[scripts] extensions = ["kts"]`
# gets it.
KTS_LIST="sh bash py kts"

case_begin "with kts in RUNKON_SCRIPT_EXTENSIONS the repo's pr-body.kts beats the base's pr-body.sh"
make_layers
echo repo > "$REPO/scripts/pr-body.kts"; echo base > "$BASE/scripts/pr-body.sh"
resolve pr-body "RUNKON_SCRIPT_EXTENSIONS=$KTS_LIST" "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$REPO/scripts/pr-body.kts" "$STDOUT" "resolved path"
export RUNKON_SCRIPT_EXTENSIONS="$KTS_LIST"
base_caller pr-body
unset RUNKON_SCRIPT_EXTENSIONS
assert_exit 0; assert_eq "$REPO/scripts/pr-body.kts" "$STDOUT" "resolved path from a base caller"

case_begin "with RUNKON_SCRIPT_EXTENSIONS unset or empty the built-in list applies"
make_layers
echo repo > "$REPO/scripts/x.kts"; echo base > "$BASE/scripts/x.sh"
echo repo > "$REPO/scripts/y.py"; echo base > "$BASE/scripts/y.sh"
resolve x "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "unset: .kts is ignored"
resolve y "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$REPO/scripts/y.py" "$STDOUT" "unset: .py is found"
resolve x RUNKON_SCRIPT_EXTENSIONS= "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "empty: .kts is ignored"
resolve y RUNKON_SCRIPT_EXTENSIONS= "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$REPO/scripts/y.py" "$STDOUT" "empty: .py is found"

case_begin "a set RUNKON_SCRIPT_EXTENSIONS replaces the built-in list"
make_layers
echo repo > "$REPO/scripts/x.rb"; echo base > "$BASE/scripts/x.sh"
resolve x "RUNKON_SCRIPT_EXTENSIONS=$KTS_LIST" "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "resolved path"

case_begin "an ending with whitespace never matches two neighbours in the list"
make_layers
echo repo > "$REPO/scripts/x.bash py"; echo base > "$BASE/scripts/x.sh"
resolve x "RUNKON_SCRIPT_EXTENSIONS=$KTS_LIST" "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "resolved path"

case_begin "a base caller falls back to its own x.sh with no repo override"
make_layers
echo base > "$BASE/scripts/x.sh"
base_caller x
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "resolved path"

case_begin "a base caller keeps its own copy of a library named with its ending"
make_layers
echo repo > "$REPO/scripts/lib-x.sh"; echo base > "$BASE/scripts/lib-x.sh"
base_caller lib-x.sh
assert_exit 0; assert_eq "$BASE/scripts/lib-x.sh" "$STDOUT" "resolved path"

case_begin "a name with .sh is still exact"
make_layers
echo repo > "$REPO/scripts/x.py"; echo base > "$BASE/scripts/x.sh"
resolve x.sh "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 0; assert_eq "$BASE/scripts/x.sh" "$STDOUT" "resolved path"
resolve x.rb "CONDUCTOR_PIPELINE_REPO=$REPO" "CONDUCTOR_PIPELINE_BASE=$BASE"
assert_exit 1; assert_stderr_contains "x.rb not found"

case_begin "lib_run runs a .sh without +x through bash and an executable .py by its shebang"
make_layers
cat > "$OWN/run.sh" <<'EOF2'
#!/usr/bin/env bash
set -u
source "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh" || exit 1
lib_run "$(lib_path "$1")" arg1
EOF2
printf 'echo "sh:$1"\n' > "$REPO/scripts/s.sh"
chmod -x "$REPO/scripts/s.sh"
STDOUT=$(env "CONDUCTOR_PIPELINE_REPO=$REPO" bash "$OWN/run.sh" s 2>/dev/null); EXIT=$?
assert_exit 0; assert_eq "sh:arg1" "$STDOUT" "a .sh without +x"
if command -v python3 >/dev/null 2>&1; then
  printf '#!/usr/bin/env python3\nimport sys\nprint("py:" + sys.argv[1])\n' > "$REPO/scripts/p.py"
  chmod +x "$REPO/scripts/p.py"
  STDOUT=$(env "CONDUCTOR_PIPELINE_REPO=$REPO" bash "$OWN/run.sh" p 2>/dev/null); EXIT=$?
  assert_exit 0; assert_eq "py:arg1" "$STDOUT" "an executable .py"
fi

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
errf=$(mktemp "$TEST_TMP/err.XXXXXX")
STDOUT=$(env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO BASE_BRANCH=main bash "$override" 2>"$errf"); EXIT=$?
STDERR=$(cat "$errf"); rm -f "$errf"
assert_exit_nonzero
assert_stderr_contains "lib-path.sh"

finish

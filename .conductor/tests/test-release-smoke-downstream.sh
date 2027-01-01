#!/usr/bin/env bash
# scripts/release/smoke-downstream.sh against a scratch repo, with a stub conductor that
# records its arguments and checks the unpacked base it is handed (#3594).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

SMOKE="$REPO_ROOT/scripts/release/smoke-downstream.sh"

# new_repo — scratch repo with a pipeline base at 0.1.0 and one workflow; cd into it.
new_repo() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  mkdir -p pipeline .conductor/workflows .conductor/scripts
  printf '# the base\nversion = "0.1.0"\nexclude = [\n  "scripts/private.sh",\n]\n' > pipeline/base.toml
  printf 'workflow x {}\n' > .conductor/workflows/x.wf
  printf '#!/bin/sh\n' > .conductor/scripts/private.sh
  git add -A
  git commit -q -m init
}

# The stub: writes its arguments, one per line, to $STUB_LOG, checks that --base-dir holds the
# stamped manifest and the workflow but not the excluded script, and exits with $STUB_EXIT.
STUB=$(scratch_dir)/conductor
cat > "$STUB" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$@" > "$STUB_LOG"
dir=
while [ $# -gt 0 ]; do
  [ "$1" = "--base-dir" ] && dir=$2
  shift
done
[ -n "$dir" ] || { echo "stub: no --base-dir" >&2; exit 90; }
printf '%s\n' "$dir" > "$STUB_LOG.dir"
grep -q '^version = "0.1.0"' "$dir/.conductor/pipeline-base.toml" || { echo "stub: no manifest" >&2; exit 91; }
grep -q '^commit = "' "$dir/.conductor/pipeline-base.toml" || { echo "stub: no commit" >&2; exit 92; }
[ -f "$dir/.conductor/workflows/x.wf" ] || { echo "stub: no workflow" >&2; exit 93; }
[ ! -e "$dir/.conductor/scripts/private.sh" ] || { echo "stub: excluded file packaged" >&2; exit 94; }
echo "stub smoked"
exit "${STUB_EXIT:-0}"
EOF
chmod +x "$STUB"

run_smoke() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STUB_LOG=$(mktemp "$TEST_TMP/log.XXXXXX")
  STDOUT=$(CONDUCTOR_BIN="$STUB" STUB_LOG="$STUB_LOG" bash "$SMOKE" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

case_begin "packages the branch's base, passes it and each --repo to pipeline smoke"
new_repo
run_smoke --repo alpha --repo beta
assert_exit 0
assert_stdout_contains "stub smoked"
assert_eq "pipeline smoke --base-dir $(cat "$STUB_LOG.dir") --repo alpha --repo beta" \
  "$(tr '\n' ' ' < "$STUB_LOG" | sed 's/ $//')" "arguments"

case_begin "removes the package on exit"
new_repo
run_smoke
assert_exit 0
dir=$(cat "$STUB_LOG.dir")
[ -n "$dir" ] || fail "no base dir recorded"
[ ! -e "$dir" ] || fail "the unpacked base $dir is still there"

case_begin "propagates a failing smoke's exit status"
new_repo
STUB_EXIT=1 run_smoke
assert_exit 1
STUB_EXIT=3 run_smoke
assert_exit 3

case_begin "--keep leaves the package in the given directory"
new_repo
keep=$(scratch_dir)/kept
run_smoke --keep "$keep"
assert_exit 0
assert_eq "$(cd "$keep" && pwd)/base" "$(cat "$STUB_LOG.dir")" "base dir"
[ -f "$keep/base/.conductor/pipeline-base.toml" ] || fail "kept base has no manifest"
[ -f "$keep/dist/conductor-pipeline-base-0.1.0.tar.gz" ] || fail "kept tarball missing"
assert_stderr_contains "kept the package in"

case_begin "--keep refuses a directory that isn't empty"
new_repo
keep=$(scratch_dir)
: > "$keep/something"
run_smoke --keep "$keep"
assert_exit 1
assert_stderr_contains "is not empty"

case_begin "--ref packages that commit, not HEAD"
new_repo
first=$(git rev-parse HEAD)
git rm -q .conductor/workflows/x.wf
mkdir -p .conductor/workflows
printf 'workflow y {}\n' > .conductor/workflows/y.wf
git add -A
git commit -q -m second
run_smoke --ref "$first"
assert_exit 0
# HEAD lacks x.wf, so packaging HEAD would make the stub fail.
run_smoke
assert_exit 93

case_begin "an unknown ref: exit 1"
new_repo
run_smoke --ref no-such-ref
assert_exit 1
assert_stderr_contains "unknown ref"

case_begin "a missing conductor binary: exit 1, names CONDUCTOR_BIN"
new_repo
errf=$(mktemp "$TEST_TMP/err.XXXXXX")
STDOUT=$(CONDUCTOR_BIN="$TEST_TMP/no-such-conductor" bash "$SMOKE" 2>"$errf")
EXIT=$?
STDERR=$(cat "$errf")
assert_exit 1
assert_stderr_contains "CONDUCTOR_BIN"

case_begin "unknown flag: exit 2"
new_repo
run_smoke --bogus
assert_exit 2

finish

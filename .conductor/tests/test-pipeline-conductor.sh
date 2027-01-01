#!/usr/bin/env bash
# lib-pipeline-conductor.sh: which binary answers a `conductor pipeline …` subcommand. The queue's
# build of the base branch, CONDUCTOR_BRANCH_BUILD, is asked first, the installed conductor when
# it is unset or can't be started, and a stderr line names the one that answered (#4752).
# VERIFY_CONFIG_CONDUCTOR still wins over both. Every binary here is a stub: run.sh's real
# conductor is unset in each case.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

STUBS=$(scratch_dir)

# stub_conductor PATH NAME KNOWN — a conductor at PATH that answers `pipeline <sub>` with
# "NAME <sub> <stdin>" when <sub> is one of KNOWN (space-separated), and otherwise fails as clap
# does for a subcommand it doesn't know.
stub_conductor() {
  mkdir -p "$(dirname "$1")"
  cat > "$1" <<STUB
#!/usr/bin/env bash
case " $3 " in
  *" \$2 "*) in=\$(cat); echo "$2 \$2 \${in}"; exit 0 ;;
esac
echo "error: unrecognized subcommand '\$2'" >&2
exit 2
STUB
  chmod +x "$1"
}

# The installed conductor knows review-state; it lacks review-body, which the base branch has.
stub_conductor "$STUBS/installed/conductor" installed "review-state"
stub_conductor "$STUBS/build/conductor" build "review-state review-body"
printf '#!/usr/bin/env bash\nexit 0\n' > "$STUBS/not-executable"
printf '#!/usr/bin/env bash\nexit 127\n' > "$STUBS/exit127"
chmod +x "$STUBS/exit127"
INSTALLED_PATH="$STUBS/installed:$PATH"

# pc BUILD ARGS... — pipeline_conductor ARGS with CONDUCTOR_BRANCH_BUILD=BUILD ("-" unsets it),
# VERIFY_CONFIG_CONDUCTOR unset and the stub installed conductor on PATH. Sets OUT
# ("rc=<PC_RC> cmd=<PC_CMD_TEXT> out=<PC_OUT>") and ERR (the stderr lines).
pc() {
  local build="$1" errf
  shift
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  OUT=$(
    exec 2>"$errf"
    unset VERIFY_CONFIG_CONDUCTOR VERIFY_CONFIG_CONDUCTOR_FALLBACK CONDUCTOR_BRANCH_BUILD
    [ "$build" = - ] || export CONDUCTOR_BRANCH_BUILD="$build"
    export PATH="$INSTALLED_PATH"
    source "$SCRIPTS/lib-pipeline-conductor.sh"
    pipeline_conductor "$@" </dev/null
    echo "rc=$PC_RC cmd=$PC_CMD_TEXT out=$PC_OUT"
  )
  ERR=$(cat "$errf")
  rm -f "$errf"
}

case_begin "CONDUCTOR_BRANCH_BUILD answers a subcommand the installed conductor lacks, and the log names it"
pc "$STUBS/build/conductor" pipeline review-body
assert_eq "rc=0 cmd=$STUBS/build/conductor out=build review-body " "$OUT" "the answer"
assert_eq "pipeline-conductor: pipeline review-body answered by $STUBS/build/conductor" "$ERR" "the log"

case_begin "CONDUCTOR_BRANCH_BUILD's answer wins over an installed conductor that answers differently"
pc "$STUBS/build/conductor" pipeline review-state
assert_eq "rc=0 cmd=$STUBS/build/conductor out=build review-state " "$OUT" "the answer"
assert_eq "pipeline-conductor: pipeline review-state answered by $STUBS/build/conductor" "$ERR" "the log"

case_begin "the build gets the stdin file too"
f="$TEST_TMP/stdin"
printf 'the input' > "$f"
OUT=$(
  unset VERIFY_CONFIG_CONDUCTOR VERIFY_CONFIG_CONDUCTOR_FALLBACK
  export CONDUCTOR_BRANCH_BUILD="$STUBS/build/conductor" PATH="$INSTALLED_PATH"
  source "$SCRIPTS/lib-pipeline-conductor.sh"
  PC_STDIN_FILE="$f" pipeline_conductor pipeline review-body 2>/dev/null
  echo "$PC_OUT"
)
assert_eq "build review-body the input" "$OUT" "the answer"

case_begin "the installed conductor answers when CONDUCTOR_BRANCH_BUILD is unset, and nothing is logged"
pc - pipeline review-state
assert_eq "rc=0 cmd=conductor out=installed review-state " "$OUT" "the answer"
assert_eq "" "$ERR" "the log"
pc - pipeline review-body
assert_eq "rc=2 cmd=conductor out=" "$OUT" "a subcommand the installed conductor lacks"

case_begin "the installed conductor answers when CONDUCTOR_BRANCH_BUILD can't be started, and the log names it"
for b in "$STUBS/missing/conductor" "$STUBS/not-executable" "$STUBS/exit127" "$STUBS"; do
  pc "$b" pipeline review-state
  assert_eq "rc=0 cmd=conductor out=installed review-state " "$OUT" "$b: the answer"
  assert_eq "pipeline-conductor: pipeline review-state answered by conductor" "$ERR" "$b: the log"
done

case_begin "the installed conductor answers when CONDUCTOR_BRANCH_BUILD predates the subcommand"
stub_conductor "$STUBS/old-build/conductor" old-build "review-body"
pc "$STUBS/old-build/conductor" pipeline review-state
assert_eq "rc=0 cmd=conductor out=installed review-state " "$OUT" "the answer"
assert_eq "pipeline-conductor: pipeline review-state answered by conductor" "$ERR" "the log"

case_begin "a failed answer of the build is its answer: the installed conductor isn't asked"
cat > "$STUBS/failing" <<'STUB'
#!/usr/bin/env bash
echo "error: could not read the PR" >&2
exit 1
STUB
chmod +x "$STUBS/failing"
pc "$STUBS/failing" pipeline review-state
assert_eq "rc=1 cmd=$STUBS/failing out=" "$OUT" "the answer"
assert_eq "pipeline-conductor: pipeline review-state answered by $STUBS/failing" "$ERR" "the log"

case_begin "VERIFY_CONFIG_CONDUCTOR still wins over CONDUCTOR_BRANCH_BUILD"
OUT=$(
  export VERIFY_CONFIG_CONDUCTOR="$STUBS/installed/conductor" CONDUCTOR_BRANCH_BUILD="$STUBS/build/conductor"
  unset VERIFY_CONFIG_CONDUCTOR_FALLBACK
  source "$SCRIPTS/lib-pipeline-conductor.sh"
  pipeline_conductor pipeline review-state </dev/null 2>"$TEST_TMP/err"
  echo "rc=$PC_RC out=$PC_OUT"
)
assert_eq "rc=0 out=installed review-state " "$OUT" "the answer"
assert_eq "" "$(cat "$TEST_TMP/err")" "the log"

case_begin "a command outside pipeline never asks CONDUCTOR_BRANCH_BUILD"
stub_conductor "$STUBS/installed/conductor" installed "diagram"
pc "$STUBS/build/conductor" workflow diagram
assert_eq "rc=0 cmd=conductor out=installed diagram " "$OUT" "the answer"
assert_eq "" "$ERR" "the log"

finish

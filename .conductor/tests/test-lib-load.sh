#!/usr/bin/env bash
# A test file can't reach the caller's checkout or GitHub (#4784). An excerpt of a test file, run
# from /tmp without lib.sh, went on in the real checkout and pushed to GitHub: `source … || exit 1`
# stops a file whose library doesn't load, lib.sh (and run.sh) let git reach only local folders,
# commit_file and the new_case helpers refuse an empty repo path (need_path), and run.sh --case
# moves the file to an empty folder outside any git repo before its first case.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

RUN_SH="$TESTS_DIR/run.sh"
export LIB_SH="$TESTS_DIR/lib.sh"

# caller_repo — a scratch repo on main with one commit, whose origin is a local bare repo that has
# main; set WORK and ORIGIN.
caller_repo() {
  WORK=$(cd "$(scratch_repo)" && pwd)
  ORIGIN=$(cd "$(scratch_dir)" && pwd)
  need_path "$WORK" "caller_repo: work"
  need_path "$ORIGIN" "caller_repo: origin"
  git init -q --bare "$ORIGIN" >/dev/null 2>&1 \
    && git -C "$ORIGIN" symbolic-ref HEAD refs/heads/main \
    && git -C "$WORK" remote add origin "$ORIGIN" \
    && commit_file "$WORK" README.md base init \
    && git -C "$WORK" push -q origin main \
    || die "making the caller's repo failed"
}

# snapshot — the refs, HEAD, status and files of WORK, and the refs and objects of ORIGIN.
snapshot() {
  git -C "$WORK" for-each-ref
  git -C "$WORK" rev-parse HEAD
  git -C "$WORK" status --porcelain --untracked-files=all
  ls -A "$WORK"
  git -C "$ORIGIN" for-each-ref
  git -C "$ORIGIN" count-objects -v | grep -E '^(count|in-pack):'
}

# child BODY — write a test file that sources lib.sh and runs BODY; print its path.
child() {
  local d
  d=$(cd "$(scratch_dir)" && pwd)
  printf '#!/usr/bin/env bash\nset -uo pipefail\n# shellcheck source=/dev/null\nsource "$LIB_SH" || exit 1\n%s\n' "$1" > "$d/test-child.sh"
  echo "$d/test-child.sh"
}

# run_in DIR CMD... — run CMD in DIR; set STDOUT, STDERR and EXIT.
run_in() {
  local dir=$1 errf
  shift
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  STDOUT=$(cd "$dir" && "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

case_begin "a copied test file that uses new_case, in a folder without lib.sh, stops and changes nothing in the repo it is started in"
caller_repo
copy=$(cd "$(scratch_dir)" && pwd)
cp "$TESTS_DIR/test-verify-and-merge-ready.sh" "$copy/"
grep -q '^new_case$' "$copy/test-verify-and-merge-ready.sh" || fail "the copied file doesn't use new_case"
before=$(snapshot)
# Without lib.sh's GIT_ALLOW_PROTOCOL and --case folder: only the `|| exit 1` stops it.
run_in "$WORK" env -u GIT_ALLOW_PROTOCOL -u GIT_CEILING_DIRECTORIES bash "$copy/test-verify-and-merge-ready.sh"
assert_exit_nonzero
assert_stderr_contains "lib.sh"
assert_eq "$before" "$(snapshot)" "the caller's repo and its origin"
assert_eq "test-verify-and-merge-ready.sh" "$(ls -A "$copy")" "the copy's folder"

case_begin "with lib.sh loaded, git refuses a push to https and ssh URLs without a connection, and pushes to a local bare repo"
assert_eq file "${GIT_ALLOW_PROTOCOL:-}" "GIT_ALLOW_PROTOCOL"
caller_repo
stub=$(scratch_dir)
printf '#!/bin/sh\necho called >> %q\nexit 1\n' "$stub/ssh-called" > "$stub/ssh"
chmod +x "$stub/ssh"
for url in "https://github.invalid/o/r.git|https" "ssh://git@github.invalid/o/r.git|ssh" "git@github.invalid:o/r.git|ssh"; do
  run_in "$WORK" env GIT_SSH_COMMAND="$stub/ssh" GIT_SSH="$stub/ssh" git push "${url%|*}" main
  assert_exit_nonzero
  assert_stderr_contains "transport '${url#*|}' not allowed"
done
[ ! -e "$stub/ssh-called" ] || fail "git started ssh: $(cat "$stub/ssh-called")"
bare=$(cd "$(scratch_dir)" && pwd)
git init -q --bare "$bare" >/dev/null 2>&1 || die "git init --bare failed"
run_in "$WORK" git push -q "$bare" main:pushed
assert_exit 0
assert_eq "$(git -C "$WORK" rev-parse HEAD)" "$(git -C "$bare" rev-parse pushed 2>/dev/null)" "the pushed ref"
run_in "$WORK" git push -q "file://$bare" main:pushed-url
assert_exit 0
# A URL that is only read still works.
run_in "$WORK" git remote add gh https://github.com/o/r.git
assert_exit 0
run_in "$WORK" git remote get-url gh
assert_eq "https://github.com/o/r.git" "$STDOUT" "get-url"

case_begin "run.sh gives its test files GIT_ALLOW_PROTOCOL=file"
d=$(cd "$(scratch_dir)" && pwd)
printf '#!/usr/bin/env bash\necho "PASS  protocol [${GIT_ALLOW_PROTOCOL:-}]"\n' > "$d/test-protocol.sh"
run_in "$d" env -u GIT_ALLOW_PROTOCOL -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO bash "$RUN_SH" "$d/test-protocol.sh"
assert_exit 0
assert_stdout_contains "PASS  protocol [file]"

case_begin "commit_file with an empty repo path stops the test file and changes nothing"
caller_repo
before=$(snapshot)
run_in "$WORK" bash "$(child 'case_begin c
commit_file "" a.txt x msg
echo after
finish')"
assert_exit 1
assert_stderr_contains "FAIL  c: commit_file: repo is empty"
assert_stdout_not_contains "after"
assert_eq "$before" "$(snapshot)" "the caller's repo and its origin"
[ ! -e "$WORK/a.txt" ] || fail "commit_file wrote a.txt in the working directory"
[ ! -e /a.txt ] || fail "commit_file wrote /a.txt"

case_begin "new_case of lib-verify-and-merge.sh with an empty repo path stops the test file before any git"
caller_repo
before=$(snapshot)
run_in "$WORK" bash "$(child 'source "$TESTS_DIR/lib-verify-and-merge.sh" || exit 1
case_begin c
scratch_dir() { :; }
new_case
echo after
git commit -q --allow-empty -m after
finish')"
assert_exit 1
assert_stderr_contains "FAIL  c: new_case: repo is empty"
assert_stdout_not_contains "after"
assert_eq "$before" "$(snapshot)" "the caller's repo and its origin"

case_begin "need_path stops on an empty path and on a path that isn't a folder"
caller_repo
before=$(snapshot)
run_in "$WORK" bash "$(child 'case_begin c
need_path "" "repo"
git commit -q --allow-empty -m after
finish')"
assert_exit 1
assert_stderr_contains "FAIL  c: repo is empty"
run_in "$WORK" bash "$(child 'case_begin c
need_path "$TEST_TMP/missing" "repo"
git commit -q --allow-empty -m after
finish')"
assert_exit 1
assert_stderr_contains "FAIL  c: repo is not a folder: "
assert_eq "$before" "$(snapshot)" "the caller's repo and its origin"

case_begin "--case: a case that relies on the skipped cd of the case before it changes nothing in the repo run.sh is started in"
caller_repo
fake=$(cd "$(scratch_dir)" && pwd)
mkdir -p "$fake/.conductor/tests"
printf '#!/usr/bin/env bash\nset -uo pipefail\n# shellcheck source=/dev/null\nsource %q || exit 1\n%s\nfinish\n' "$LIB_SH" \
  'case_begin "A makes its repo"
repo=$(scratch_repo)
cd "$repo" || die "cd failed"
case_begin "B commits, branches and pushes"
pwd > "$CASE_PWD_FILE"
commit_file . new.txt x "b"
git checkout -q -b feature
git push -q origin main 2>/dev/null
git push -q origin feature 2>/dev/null' > "$fake/.conductor/tests/test-cd.sh"
pwd_file=$(scratch_dir)/pwd
before=$(snapshot)
run_in "$WORK" env -u CONDUCTOR_PIPELINE_BASE -u CONDUCTOR_PIPELINE_REPO CASE_PWD_FILE="$pwd_file" \
  bash "$RUN_SH" --repo "$fake" --case "B commits"
assert_stdout_contains "ran 1 case matching \"B commits\""
assert_eq "$before" "$(snapshot)" "the caller's repo and its origin"
case "$(cat "$pwd_file" 2>/dev/null)" in
  */cwd) ;;
  *) fail "case B didn't run in the empty --case folder: [$(cat "$pwd_file" 2>/dev/null)]" ;;
esac

finish

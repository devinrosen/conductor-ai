#!/usr/bin/env bash
# fetch-pipeline-base.sh (#3595): checksum, version pin, unsafe entries, replacement.
# Uses a file:// release directory, so no network is needed.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

FETCH="$REPO_ROOT/.github/actions/fetch-pipeline-base/fetch-pipeline-base.sh"
[ -f "$FETCH" ] || die "missing $FETCH"

# make_release VERSION — build a release dir REL with a valid base asset; sets REL.
make_release() {
  local v="$1" stage
  REL=$(cd "$(scratch_dir)" && pwd)
  stage=$(scratch_dir)
  mkdir -p "$stage/.conductor/scripts" "$REL/v$v"
  printf 'version = "%s"\n' "$v" > "$stage/.conductor/pipeline-base.toml"
  echo '# lib' > "$stage/.conductor/scripts/lib-path.sh"
  pack "$v" "$stage" .conductor
}

# pack VERSION STAGEDIR ENTRY... — tar the entries into REL and write a matching .sha256.
pack() {
  local v="$1" stage="$2" a="conductor-pipeline-base-$1.tar.gz" sum
  shift 2
  COPYFILE_DISABLE=1 tar -cf - -C "$stage" "$@" | gzip -n > "$REL/v$v/$a"
  if command -v sha256sum >/dev/null 2>&1; then sum=$(sha256sum "$REL/v$v/$a" | awk '{print $1}')
  else sum=$(shasum -a 256 "$REL/v$v/$a" | awk '{print $1}'); fi
  printf '%s  %s\n' "$sum" "$a" > "$REL/v$v/$a.sha256"
}

# fetch [ENV=VAL...] — run the script with REL, a fresh DEST, and scratch GITHUB_ENV/OUTPUT.
fetch() {
  local errf
  GENV="$WORK/github_env"; GOUT="$WORK/github_output"; : > "$GENV"; : > "$GOUT"
  errf="$WORK/err"
  STDOUT=$(env -i PATH="$PATH" HOME="$HOME" TMPDIR="${TMPDIR:-/tmp}" \
    CONDUCTOR_PIPELINE_RELEASE_URL="file://$REL" PIPELINE_BASE_DEST="$DEST" \
    GITHUB_ENV="$GENV" GITHUB_OUTPUT="$GOUT" "$@" bash "$FETCH" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
}

new_case() { # NAME
  case_begin "$1"
  WORK=$(cd "$(scratch_dir)" && pwd)
  DEST="$WORK/dest/base"
}

write_toml() { printf 'base = "%s"\n' "$1" > "$WORK/pipeline.toml"; }

new_case "fetches the pinned base and exports CONDUCTOR_PIPELINE_BASE"
make_release 1.2.3; write_toml 1.2.3
fetch "PIPELINE_TOML=$WORK/pipeline.toml"
assert_exit 0
assert_eq "$DEST/.conductor" "$STDOUT" "printed path"
assert_eq "CONDUCTOR_PIPELINE_BASE=$DEST/.conductor" "$(cat "$GENV")" "GITHUB_ENV"
case "$(cat "$GOUT")" in *"version=1.2.3"*) ;; *) fail "GITHUB_OUTPUT lacks version: $(cat "$GOUT")" ;; esac
[ -f "$DEST/.conductor/scripts/lib-path.sh" ] || fail "base not unpacked"

new_case "a version override wins over the pin"
make_release 2.0.0; write_toml 1.2.3
fetch "PIPELINE_TOML=$WORK/pipeline.toml" PIPELINE_BASE_VERSION=2.0.0
assert_exit 0
case "$(cat "$GOUT")" in *"version=2.0.0"*) ;; *) fail "wrong version: $(cat "$GOUT")" ;; esac

new_case "a checksum mismatch fails and unpacks nothing"
make_release 1.2.3; write_toml 1.2.3
printf '%064d  x\n' 0 > "$REL/v1.2.3/conductor-pipeline-base-1.2.3.tar.gz.sha256"
fetch "PIPELINE_TOML=$WORK/pipeline.toml"
assert_exit_nonzero
assert_stderr_contains "checksum mismatch"
assert_stderr_contains "expected 0000"
[ ! -e "$DEST" ] || fail "dest was created"
assert_eq "" "$(cat "$GENV")" "GITHUB_ENV"

new_case "a missing pipeline.toml fails"
make_release 1.2.3
fetch "PIPELINE_TOML=$WORK/none.toml"
assert_exit_nonzero
assert_stderr_contains "none.toml"

new_case "a pipeline.toml without a base line fails"
make_release 1.2.3; echo 'other = 1' > "$WORK/pipeline.toml"
fetch "PIPELINE_TOML=$WORK/pipeline.toml"
assert_exit_nonzero
assert_stderr_contains "no base"

new_case "an invalid version fails"
make_release 1.2.3
fetch PIPELINE_BASE_VERSION=1.2
assert_exit_nonzero
assert_stderr_contains "invalid pipeline base version"

new_case "a missing release asset names the URL"
make_release 1.2.3
fetch PIPELINE_BASE_VERSION=9.9.9
assert_exit_nonzero
assert_stderr_contains "v9.9.9/conductor-pipeline-base-9.9.9.tar.gz"

new_case "an entry outside .conductor/ is refused"
make_release 1.2.3
stage=$(scratch_dir); mkdir -p "$stage/.conductor/scripts"; echo x > "$stage/.conductor/scripts/lib-path.sh"
echo x > "$stage/evil.txt"
pack 1.2.3 "$stage" .conductor evil.txt
fetch PIPELINE_BASE_VERSION=1.2.3
assert_exit_nonzero
assert_stderr_contains "outside .conductor/"
[ ! -e "$DEST" ] || fail "dest was created"

new_case "a symlink entry is refused"
make_release 1.2.3
stage=$(scratch_dir); mkdir -p "$stage/.conductor/scripts"; echo x > "$stage/.conductor/scripts/lib-path.sh"
ln -s /etc/passwd "$stage/.conductor/link"
pack 1.2.3 "$stage" .conductor
fetch PIPELINE_BASE_VERSION=1.2.3
assert_exit_nonzero
assert_stderr_contains "link"
[ ! -e "$DEST" ] || fail "dest was created"

new_case "a '..' entry is refused"
make_release 1.2.3
stage=$(scratch_dir); mkdir -p "$stage/sub/.conductor"; echo x > "$stage/evil.txt"
( cd "$stage/sub" && COPYFILE_DISABLE=1 tar -cf - ../evil.txt 2>/dev/null | gzip -n > "$REL/v1.2.3/conductor-pipeline-base-1.2.3.tar.gz" )
if command -v sha256sum >/dev/null 2>&1; then sum=$(sha256sum "$REL/v1.2.3/conductor-pipeline-base-1.2.3.tar.gz" | awk '{print $1}')
else sum=$(shasum -a 256 "$REL/v1.2.3/conductor-pipeline-base-1.2.3.tar.gz" | awk '{print $1}'); fi
printf '%s  a\n' "$sum" > "$REL/v1.2.3/conductor-pipeline-base-1.2.3.tar.gz.sha256"
fetch PIPELINE_BASE_VERSION=1.2.3
assert_exit_nonzero
[ ! -e "$DEST" ] || fail "dest was created"

new_case "an existing dest is replaced, not merged"
make_release 1.2.3
mkdir -p "$DEST/.conductor"; echo old > "$DEST/.conductor/stale.txt"
fetch PIPELINE_BASE_VERSION=1.2.3
assert_exit 0
[ ! -e "$DEST/.conductor/stale.txt" ] || fail "stale file survived"
[ -f "$DEST/.conductor/pipeline-base.toml" ] || fail "new base missing"

finish

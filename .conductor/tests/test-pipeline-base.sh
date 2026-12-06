#!/usr/bin/env bash
# scripts/release/package-base.sh against a fixture repo, then the real repo's base:
# package HEAD, extract it, and run the extracted base's own fixture tests (the base must
# pass its tests standalone). Excluded from the base itself (pipeline/base.toml).
set -uo pipefail
source "$(dirname "$0")/lib.sh"

PACKAGE="$REPO_ROOT/scripts/release/package-base.sh"

run_package() {
  local errf
  errf=$(mktemp "${TMPDIR:-/tmp}/pipeline-test-err.XXXXXX")
  STDOUT=$(bash "$PACKAGE" "$@" 2>"$errf")
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# new_fixture [EXCLUDES] — scratch repo at 1.2.3 with a tiny .conductor/; cd into it.
new_fixture() {
  repo=$(scratch_repo)
  cd "$repo" || die "cd failed"
  mkdir -p pipeline .conductor/scripts .conductor/tests .conductor/workflows
  printf 'version = "1.2.3"\nexclude = [\n  # why\n  "scripts/only-here.sh",\n%s]\n' "${1:-}" > pipeline/base.toml
  printf '#!/bin/bash\necho a\n' > .conductor/scripts/a.sh
  chmod +x .conductor/scripts/a.sh
  printf 'echo here\n' > .conductor/scripts/only-here.sh
  printf 'echo t\n' > .conductor/tests/test-a.sh
  printf 'workflow w {}\n' > .conductor/workflows/w.wf
  printf 'top level\n' > .conductor/verify-recipe.md
  git add -A
  git commit -q -m init
}

case_begin "packages the tracked pipeline files minus the excludes, with a stamped manifest"
new_fixture
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 0
listing=$(tar -tzf "$out/conductor-pipeline-base-1.2.3.tar.gz" | grep -v '/$' | LC_ALL=C sort)
assert_eq ".conductor/pipeline-base.toml
.conductor/scripts/a.sh
.conductor/tests/test-a.sh
.conductor/workflows/w.wf" "$listing" "archive files"
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-1.2.3.tar.gz" -C "$ex"
assert_eq "version = \"1.2.3\"
commit = \"$(git rev-parse HEAD)\"" "$(cat "$ex/.conductor/pipeline-base.toml")" "manifest"
if [ ! -x "$ex/.conductor/scripts/a.sh" ]; then fail "script lost its executable bit"; fi

case_begin "writes a sha256sum-format checksum that matches the tarball"
sumfile="$out/conductor-pipeline-base-1.2.3.tar.gz.sha256"
line=$(cat "$sumfile")
hex=${line%% *}
assert_eq "conductor-pipeline-base-1.2.3.tar.gz" "${line##* }" "file name in checksum"
case $hex in
  *[!0-9a-f]*) fail "not lowercase hex: $hex" ;;
esac
assert_eq 64 "${#hex}" "digest length"
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum "$out/conductor-pipeline-base-1.2.3.tar.gz" | awk '{print $1}')
else
  actual=$(shasum -a 256 "$out/conductor-pipeline-base-1.2.3.tar.gz" | awk '{print $1}')
fi
assert_eq "$actual" "$hex" "digest"

case_begin "packages committed content, not the working tree"
new_fixture
echo 'echo dirty' >> .conductor/scripts/a.sh
printf 'untracked\n' > .conductor/scripts/new.sh
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-1.2.3.tar.gz" -C "$ex"
assert_eq "#!/bin/bash
echo a" "$(cat "$ex/.conductor/scripts/a.sh")" "committed content"
if [ -e "$ex/.conductor/scripts/new.sh" ]; then fail "untracked file packaged"; fi

case_begin "refuses a version that differs from pipeline/base.toml"
new_fixture
out=$(scratch_dir)
run_package 1.2.4 "$out"
assert_exit 1
assert_stderr_contains "not 1.2.4"
if [ -n "$(ls "$out")" ]; then fail "wrote output despite the mismatch"; fi

case_begin "refuses an exclude entry that matches no file"
new_fixture '  "scripts/stale.sh",
'
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 1
assert_stderr_contains "scripts/stale.sh"

case_begin "refuses a malformed version and a missing out-dir"
new_fixture
run_package v1.2.3 "$(scratch_dir)"
assert_exit 2
run_package 1.2.3
assert_exit 2

case_begin "the real base passes its own fixture tests standalone"
cd "$REPO_ROOT" || die "cd failed"
real_version=$(git show HEAD:pipeline/base.toml | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)
out=$(scratch_dir)
run_package "$real_version" "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-$real_version.tar.gz" -C "$ex"
if [ ! -x "$ex/.conductor/tests/run.sh" ]; then
  fail "the base has no runnable tests/run.sh"
else
  base_out=$(bash "$ex/.conductor/tests/run.sh" 2>&1)
  base_rc=$?
  if [ "$base_rc" -ne 0 ]; then
    fail "the extracted base's tests failed (exit $base_rc): $(printf '%s\n' "$base_out" | grep -E '^(FAIL|  )' | head -20)"
  fi
fi
if tar -tzf "$out/conductor-pipeline-base-$real_version.tar.gz" | grep -q 'schema-diagram\|test-release-'; then
  fail "an excluded file is in the base"
fi

# A repo that pins the base and has nothing else runs ticket-to-pr, iterate-pr, quick-fix-pr
# and review-pr (#3544). So none of them may use a file the base leaves out, except through
# an optional hook call (`call workflow hook-x { optional = true }`, skipped when unfilled).
case_begin "the base's main pipeline workflows use no excluded file outside an optional hook call"
excluded=$(sed -n '/^exclude = \[/,/^\]/p' "$REPO_ROOT/pipeline/base.toml" | sed -n 's/^ *"\(.*\)",.*$/\1/p')
if [ -z "$excluded" ]; then fail "found no exclude entries in pipeline/base.toml"; fi
for wf in ticket-to-pr iterate-pr quick-fix-pr review-pr; do
  file="$ex/.conductor/workflows/$wf.wf"
  if [ ! -f "$file" ]; then fail "$wf.wf is not in the base"; continue; fi
  for path in $excluded; do
    case "$path" in
      workflows/*) key=$(basename "$path" .wf); pat="call workflow $key" ;;
      agents/*) key=$(basename "$path" .md); pat="call $key" ;;
      *) key=$(basename "$path"); pat="$key" ;;
    esac
    case "$path" in tests/*) continue ;; esac
    while IFS= read -r hit; do
      [ -n "$hit" ] || continue
      lineno=${hit%%:*}
      # Only a workflow call can be optional; look at the call's own lines.
      window=$(sed -n "${lineno},$((lineno + 2))p" "$file")
      case "$path" in
        workflows/*)
          case "$window" in *"optional = true"*) continue ;; esac ;;
      esac
      fail "$wf.wf references excluded $path outside an optional hook call (line $lineno)"
    done <<EOF2
$(grep -n -- "$pat" "$file" | grep -v '^[0-9]*: *//')
EOF2
  done
done

finish

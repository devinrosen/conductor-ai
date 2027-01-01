#!/usr/bin/env bash
# scripts/release/package-base.sh against a fixture repo, then the real repo's base:
# package HEAD, extract it, and check it statically (every workflow reference resolves, no kept
# test exercises an excluded path). These cases always run and take seconds.
# The nested case, which runs the extracted base's own fixture tests (the base must pass its
# tests standalone), runs only when PIPELINE_BASE_FULL is exactly 1: the Pipeline Base CI job
# and the release suite step set it. Otherwise it prints a SKIP line. With PIPELINE_BASE_PART=I/N
# as well, the nested run is `run.sh --part I/N`, part I of N of the base's tests (#4772: CI runs
# the nested suite in parts); without it the nested run is whole. Excluded from the base itself
# (pipeline/base.toml).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

PACKAGE="$REPO_ROOT/scripts/release/package-base.sh"

# nested_base_run DIR — run the fixture tests of the base extracted at DIR, part
# $PIPELINE_BASE_PART of them when that is set, else all. Both variables are unset for the nested
# run: the base leaves this file out today, and must never recurse.
nested_base_run() {
  local part=()
  [ -n "${PIPELINE_BASE_PART:-}" ] && part=(--part "$PIPELINE_BASE_PART")
  env -u PIPELINE_BASE_FULL -u PIPELINE_BASE_PART bash "$1/.conductor/tests/run.sh" ${part[@]+"${part[@]}"}
}

# stub_base — a dir whose .conductor/tests/run.sh prints its arguments and whether
# PIPELINE_BASE_FULL and PIPELINE_BASE_PART are set; print its path.
stub_base() {
  local d
  d=$(scratch_dir)
  mkdir -p "$d/.conductor/tests"
  cat > "$d/.conductor/tests/run.sh" <<'EOF2'
#!/usr/bin/env bash
echo "args:[$*] full:[${PIPELINE_BASE_FULL+set}] part:[${PIPELINE_BASE_PART+set}]"
EOF2
  echo "$d"
}

case_begin "PIPELINE_BASE_PART reaches the nested run as --part, and neither variable does"
stub=$(stub_base)
STDOUT=$(PIPELINE_BASE_FULL=1 PIPELINE_BASE_PART=2/2 nested_base_run "$stub" 2>&1)
assert_eq "args:[--part 2/2] full:[] part:[]" "$STDOUT" "the nested run"

case_begin "without PIPELINE_BASE_PART the nested run is whole"
stub=$(stub_base)
for v in unset empty; do
  if [ "$v" = unset ]; then
    # In its own subshell: the Pipeline Base (I/N) jobs set it for this whole file.
    STDOUT=$(unset PIPELINE_BASE_PART; PIPELINE_BASE_FULL=1 nested_base_run "$stub" 2>&1)
  else
    STDOUT=$(PIPELINE_BASE_FULL=1 PIPELINE_BASE_PART= nested_base_run "$stub" 2>&1)
  fi
  assert_eq "args:[] full:[] part:[]" "$STDOUT" "the nested run with PIPELINE_BASE_PART $v"
done

run_package() {
  local errf
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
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

case_begin "a base override replaces a tree file and adds a new one"
new_fixture
mkdir -p .conductor/prompts pipeline/base-overrides/prompts
printf 'conductor own\n' > .conductor/prompts/ctx.md
printf 'neutral\n' > pipeline/base-overrides/prompts/ctx.md
printf 'added\n' > pipeline/base-overrides/prompts/extra.md
git add -A && git commit -q -m overrides
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-1.2.3.tar.gz" -C "$ex"
assert_eq "neutral" "$(cat "$ex/.conductor/prompts/ctx.md")" "replaced file"
assert_eq "added" "$(cat "$ex/.conductor/prompts/extra.md")" "added file"
if [ -e "$ex/pipeline" ] || [ -e "$ex/.conductor/pipeline" ]; then fail "override directory packaged as is"; fi

case_begin "a base override wins over an exclude of the same path"
new_fixture
mkdir -p pipeline/base-overrides/scripts
printf 'echo neutral\n' > pipeline/base-overrides/scripts/only-here.sh
git add -A && git commit -q -m overrides
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-1.2.3.tar.gz" -C "$ex"
assert_eq "echo neutral" "$(cat "$ex/.conductor/scripts/only-here.sh")" "excluded path overridden"

case_begin "refuses a base override outside the pipeline directories"
new_fixture
mkdir -p pipeline/base-overrides/docs
printf 'x\n' > pipeline/base-overrides/docs/x.md
git add -A && git commit -q -m overrides
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 1
assert_stderr_contains "base-overrides/docs/x.md"

case_begin "ignores an uncommitted base override"
new_fixture
mkdir -p pipeline/base-overrides/scripts
printf 'echo dirty\n' > pipeline/base-overrides/scripts/a.sh
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-1.2.3.tar.gz" -C "$ex"
assert_eq "#!/bin/bash
echo a" "$(cat "$ex/.conductor/scripts/a.sh")" "uncommitted override ignored"

case_begin "refuses a version that differs from pipeline/base.toml"
new_fixture
out=$(scratch_dir)
run_package 1.2.4 "$out"
assert_exit 1
assert_stderr_contains "not 1.2.4"
if [ -n "$(ls "$out")" ]; then fail "wrote output despite the mismatch"; fi

case_begin "copies min_conductor from pipeline/base.toml into the packaged manifest"
new_fixture
printf 'min_conductor = "1.2.0"\n' >> pipeline/base.toml
git commit -q -am min
out=$(scratch_dir)
run_package 1.2.3 "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-1.2.3.tar.gz" -C "$ex"
assert_eq "version = \"1.2.3\"
commit = \"$(git rev-parse HEAD)\"
min_conductor = \"1.2.0\"" "$(cat "$ex/.conductor/pipeline-base.toml")" "manifest with min_conductor"

case_begin "accepts a min_conductor equal to the version"
new_fixture
printf 'min_conductor = "1.2.3"\n' >> pipeline/base.toml
git commit -q -am min
run_package 1.2.3 "$(scratch_dir)"
assert_exit 0

case_begin "refuses a min_conductor above the base's version, writing nothing"
for above in 1.3.0 1.2.10 2.0.0; do
  new_fixture
  printf 'min_conductor = "%s"\n' "$above" >> pipeline/base.toml
  git commit -q -am min
  out=$(scratch_dir)
  run_package 1.2.3 "$out"
  assert_exit 1
  assert_stderr_contains "min_conductor $above is above the base's version 1.2.3"
  if [ -n "$(ls "$out")" ]; then fail "wrote output despite min_conductor $above"; fi
done

case_begin "refuses a min_conductor that isn't X.Y.Z"
for bad in '"1.2"' '"latest"' '1.2.0'; do
  new_fixture
  printf 'min_conductor = %s\n' "$bad" >> pipeline/base.toml
  git commit -q -am min
  out=$(scratch_dir)
  run_package 1.2.3 "$out"
  assert_exit 1
  assert_stderr_contains "min_conductor"
  if [ -n "$(ls "$out")" ]; then fail "wrote output despite min_conductor $bad"; fi
done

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

# The later cases read $ex, the extracted real base, so packaging always runs.
case_begin "packages the real base"
cd "$REPO_ROOT" || die "cd failed"
real_version=$(git show HEAD:pipeline/base.toml | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)
out=$(scratch_dir)
run_package "$real_version" "$out"
assert_exit 0
ex=$(scratch_dir)
tar -xzf "$out/conductor-pipeline-base-$real_version.tar.gz" -C "$ex"
if [ ! -x "$ex/.conductor/tests/run.sh" ]; then
  fail "the base has no runnable tests/run.sh"
fi
if tar -tzf "$out/conductor-pipeline-base-$real_version.tar.gz" | grep 'schema-diagram\|test-release-\|script-size' >/dev/null; then
  fail "an excluded file is in the base"
fi
case_end

# The rule is conductor-ai's own (#4736): its prompts name it, the base's neutral ones don't.
case_begin "the base doesn't carry conductor-ai's rule of one function for each action"
if [ ! -f "$ex/.conductor/prompts/repo-context.md" ]; then
  fail "the base lacks prompts/repo-context.md"
fi
carriers=$(grep -rlF "One function for each action" "$ex/.conductor")
assert_eq "" "$carriers" "base files with the rule's name"
case_end

# The whole fixture suite again, nested: about 10 minutes on one runner. It runs only with
# PIPELINE_BASE_FULL=1 (the Pipeline Base (I/N) CI jobs, each with its PIPELINE_BASE_PART, and the
# release suite step, whole); the static check of kept tests' references below covers the common
# failure on every run.
if [ "${PIPELINE_BASE_FULL:-}" = "1" ]; then
  case_begin "the real base passes its own fixture tests standalone"
  if [ ! -x "$ex/.conductor/tests/run.sh" ]; then
    fail "the base has no runnable tests/run.sh"
  else
    base_out=$(nested_base_run "$ex" 2>&1)
    base_rc=$?
    if [ "$base_rc" -ne 0 ]; then
      fail "the extracted base's tests failed (exit $base_rc): $(printf '%s\n' "$base_out" | grep -E '^(FAIL|  )' | head -20)"
    fi
  fi
  case_end
else
  echo "SKIP  the real base passes its own fixture tests standalone (set PIPELINE_BASE_FULL=1 to run it; the Pipeline Base CI job does)"
fi

# The developer briefs carry no repo specifics: a repo's toolchain, commit-subject convention and
# review description live in prompts/developer-context.md (#3601).
case_begin "the base's developer briefs name no cargo, conductor-ai paths or (#n) commit subjects"
if [ ! -f "$ex/.conductor/prompts/developer-context.md" ]; then
  fail "the base lacks prompts/developer-context.md"
elif grep -qi 'cargo' "$ex/.conductor/prompts/developer-context.md"; then
  fail "the packaged developer-context.md is not the neutral one: it names cargo"
fi
for brief in plan implement implement-ticket address-reviews fix-verify fix-precheck complete-plan lint-fix-impl; do
  b="$ex/.conductor/agents/$brief.md"
  if [ ! -f "$b" ]; then fail "$brief.md is not in the base"; continue; fi
  if grep -qiE 'cargo|conductor-(core|cli|tui|server)/' "$b"; then
    fail "$brief.md names cargo or a conductor-ai path: $(grep -niE 'cargo|conductor-(core|cli|tui|server)/' "$b" | head -2)"
  fi
  # a commit-subject example is a code span ending in "(#...)", not a prose issue reference
  if grep -qE '\(#[^)]*\)`' "$b"; then
    fail "$brief.md has a (#n) commit-subject example: $(grep -nE '\(#[^)]*\)`' "$b" | head -2)"
  fi
  if ! grep -q 'Developer context' "$b"; then fail "$brief.md does not point at the Developer context"; fi
done
if ! grep -q 'cargo' "$REPO_ROOT/.conductor/prompts/developer-context.md" 2>/dev/null; then
  fail "conductor-ai's own developer-context.md lost its cargo rules"
fi

# The base's migration reviewer is generic: conductor-ai's stack and paths reach it through its
# repo-context.md's Database migrations section, which its hook-reviewers call passes (#4065).
case_begin "the base ships review-db-migrations with no conductor-ai path, product or stack in it"
b="$ex/.conductor/agents/review-db-migrations.md"
if [ ! -f "$b" ]; then
  fail "review-db-migrations.md is not in the base"
else
  if grep -qiE 'conductor-ai|conductor-(core|cli|tui|server)|sqlite|\brust\b' "$b" || grep -qw 'WAL' "$b"; then
    fail "review-db-migrations.md names conductor-ai or its stack: $(grep -niE 'conductor-ai|conductor-(core|cli|tui|server)|sqlite|\brust\b|\bWAL\b' "$b" | head -2)"
  fi
  if ! grep -q '### Database migrations' "$b"; then
    fail "review-db-migrations.md does not point at the Repository context's Database migrations section"
  fi
fi
ctx="$REPO_ROOT/.conductor/prompts/repo-context.md"
if ! grep -q '^### Database migrations' "$ctx" || ! grep -q 'conductor-base/src/db_base/migrations/' "$ctx" \
    || ! grep -q 'Rust struct' "$ctx" || ! grep -q 'agent_runs.conversation_id' "$ctx"; then
  fail "conductor-ai's repo-context.md lost its Database migrations rules"
fi
if ! grep -qE 'call review-db-migrations \{[^}]*with = \["repo-context"\]' "$REPO_ROOT/.conductor/workflows/hook-reviewers.wf"; then
  fail "conductor-ai's hook-reviewers doesn't pass repo-context to review-db-migrations"
fi

# script_exists PATH — PATH exists, or (#4127) PATH has no ending and exactly one PATH.<ending>
# file exists, the way a workflow's `run` and lib_path find a script named without its ending.
script_exists() {
  local path="$1" f n=0
  [ -e "$path" ] && return 0
  case "$(basename "$path")" in *.*) return 1 ;; esac
  for f in "$path".*; do
    [ -f "$f" ] || continue
    case "${f#"$path".}" in *.*) continue ;; esac
    n=$((n + 1))
  done
  [ "$n" -eq 1 ]
}

# check_base_refs DIR — static check that every workflow in DIR/.conductor refers only to
# files DIR/.conductor contains. Prints one line per dangling reference. Optional calls
# (`call workflow hook-x { optional = true }`) are skipped: they are hook points a repo fills.
check_base_refs() {
  local root="$1/.conductor" f wf line rest name p window item
  for f in "$root"/workflows/*.wf; do
    [ -f "$f" ] || continue
    wf=$(basename "$f" .wf)
    local n=0
    while IFS= read -r line; do
      n=$((n + 1))
      case "$line" in *[![:space:]]*) ;; *) continue ;; esac
      line=${line#"${line%%[![:space:]]*}"}
      case "$line" in //*) continue ;; esac
      case "$line" in
        "call workflow "*)
          name=${line#call workflow }; name=${name%%[[:space:]{]*}
          # Only this call's own statement counts: its line, plus the lines up to the closing
          # `}` when it opens a block on that line.
          window=$line
          case "$line" in
            *"{"*"}"*) ;;
            *"{"*) window=$(sed -n "$((n + 1)),\$p" "$f" | sed -n '1,/^[[:space:]]*}/p') ; window="$line"$'\n'"$window" ;;
          esac
          case "$window" in *"optional = true"*) continue ;; esac
          [ -f "$root/workflows/$name.wf" ] || echo "$wf: call workflow $name -> workflows/$name.wf" ;;
        "call "*)
          name=${line#call }; name=${name%%[[:space:]{]*}
          if [ ! -f "$root/agents/$name.md" ] && [ ! -f "$root/workflows/$wf/agents/$name.md" ]; then
            echo "$wf: call $name -> agents/$name.md"
          fi ;;
      esac
      for p in $(printf '%s\n' "$line" | grep -oE 'run[[:space:]]*=[[:space:]]*"\.conductor/[^"]*"' | sed -E 's/^[^"]*"\.conductor\///; s/"$//'); do
        script_exists "$root/$p" || echo "$wf: run $p -> $p"
      done
      for name in $(printf '%s\n' "$line" | grep -oE '(^|[[:space:]{])workflow[[:space:]]*=[[:space:]]*"[^"]*"' | sed -E 's/^[^"]*"//; s/"$//'); do
        [ -f "$root/workflows/$name.wf" ] || echo "$wf: workflow $name -> workflows/$name.wf"
      done
      for name in $(printf '%s\n' "$line" | grep -oE '(^|[[:space:]{])output[[:space:]]*=[[:space:]]*"[^"]*"' | sed -E 's/^[^"]*"//; s/"$//'); do
        [ -f "$root/schemas/$name.yaml" ] || echo "$wf: output $name -> schemas/$name.yaml"
      done
      rest=$(printf '%s\n' "$line" | grep -oE '(^|[[:space:]{])with[[:space:]]*=[[:space:]]*\[[^]]*\]' | sed -E 's/^[^[]*\[//; s/\]$//')
      for item in $(printf '%s' "$rest" | tr ',"' '  '); do
        [ -f "$root/prompts/$item.md" ] || echo "$wf: with $item -> prompts/$item.md"
      done
    done < "$f"
  done
  # Every library or sibling script a base script loads through lib_path ships in the base
  # (#3571), except a call marked `lib_path-optional` (a hook a repo fills, #3665). lib-path.sh's own header documents the call with sample names.
  for f in "$root"/scripts/*.sh; do
    [ -f "$f" ] || continue
    [ "$(basename "$f")" = lib-path.sh ] && continue
    for name in $(grep -v 'lib_path-optional' "$f" | grep -vE '^[[:space:]]*#' \
        | grep -oE 'lib_path [a-z][a-z0-9.-]*' | sed 's/^lib_path //' | sort -u); do
      script_exists "$root/scripts/$name" || echo "$(basename "$f"): lib_path $name -> scripts/$name"
    done
  done
}

# A repo that pins the base and has nothing else runs every base workflow, so none may use a
# file the base leaves out, except through an optional hook call (#3567).
case_begin "every workflow in the real base refers only to files the base contains"
for wf in ticket-to-pr iterate-pr quick-fix-pr review-pr; do
  if [ ! -f "$ex/.conductor/workflows/$wf.wf" ]; then fail "$wf.wf is not in the base"; fi
done
dangling=$(check_base_refs "$ex")
if [ -n "$dangling" ]; then fail "dangling references in the base: $dangling"; fi

# base_excludes — the quoted strings inside HEAD:pipeline/base.toml's exclude = [ ... ] array,
# one per line (package-base.sh's parse). Run from the repo root.
base_excludes() {
  git show HEAD:pipeline/base.toml | awk '
    /^exclude[[:space:]]*=[[:space:]]*\[/ { in_arr = 1; next }
    in_arr && /^\]/ { in_arr = 0 }
    in_arr { sub(/^[[:space:]]*#.*/, ""); if (match($0, /"[^"]*"/)) print substr($0, RSTART + 1, RLENGTH - 2) }
  '
}

# check_base_test_refs DIR EXCLUDES — static check that no test kept in the base at DIR exercises
# a path the base leaves out. EXCLUDES holds the exclude entries, one per line. It scans every
# file under DIR/.conductor/tests but the *.md prose for the path-shaped references a test runs or
# reads a real file with: $SCRIPTS/<p> (scripts/<p>), $TESTS_DIR/<p> (tests/<p>),
# $REPO_ROOT/.conductor/<p> (<p>), each also in ${VAR} form, and lib_path <name> (scripts/<name>).
# A reference matches an entry equal to it or a directory above it, and a script entry named
# without its ending (#4127). A name used as data matches nothing. Comment lines and lines
# marked base-exclude-ok (a reference guarded by an existence check) are skipped. Prints
# `<file under tests/>:<line>: <ref> -> <entry>` per match.
check_base_test_refs() {
  local root="$1/.conductor" excludes="$2" f rel hit n text ref p entry stem
  while IFS= read -r f; do
    rel=${f#"$root/tests/"}
    while IFS= read -r hit; do
      n=${hit%%:*}
      text=${hit#*:}
      case "$text" in *base-exclude-ok*) continue ;; esac
      case "${text#"${text%%[![:space:]]*}"}" in "#"*) continue ;; esac
      while IFS= read -r ref; do
        [ -n "$ref" ] || continue
        case "$ref" in
          lib_path*) p="scripts/${ref#lib_path }" ;;
          *REPO_ROOT*) p=${ref#*/.conductor/} ;;
          *SCRIPTS*) p="scripts/${ref#*/}" ;;
          *TESTS_DIR*) p="tests/${ref#*/}" ;;
          *) continue ;;
        esac
        while case "$p" in */ | *.) true ;; *) false ;; esac; do p=${p%?}; done
        while IFS= read -r entry; do
          [ -n "$entry" ] || continue
          stem=$entry
          case "$(basename "$entry")" in *.*) stem=${entry%.*} ;; esac
          case "$p" in
            "$entry" | "$entry"/* | "$stem") echo "$rel:$n: $ref -> $entry" ;;
          esac
        done <<< "$excludes"
      done <<< "$(printf '%s\n' "$text" | grep -oE '\$\{?(SCRIPTS|TESTS_DIR)\}?/[A-Za-z0-9._/-]+|\$\{?REPO_ROOT\}?/\.conductor/[A-Za-z0-9._/-]+|lib_path [A-Za-z0-9._-]+')"
    done <<< "$(grep -nIE '\$\{?(SCRIPTS|TESTS_DIR)\}?/|\$\{?REPO_ROOT\}?/\.conductor/|lib_path [A-Za-z0-9._-]' "$f")"
  done <<< "$(find "$root/tests" -type f ! -name '*.md' | LC_ALL=C sort)"
}

# A test kept in the base that runs or reads an excluded script, workflow or fixture breaks every
# downstream repo's fixture tests. The nested standalone run above catches that too, but only
# with PIPELINE_BASE_FULL=1; this check runs every time.
case_begin "no test kept in the real base exercises a file the base excludes"
real_excludes=$(cd "$REPO_ROOT" && base_excludes)
if [ -z "$real_excludes" ]; then fail "read no exclude entries from pipeline/base.toml"; fi
bad=$(check_base_test_refs "$ex" "$real_excludes")
if [ -n "$bad" ]; then fail "kept tests exercise excluded paths (mark a guarded one base-exclude-ok): $bad"; fi

new_test_refs_fixture() {
  trefs=$(scratch_dir)
  mkdir -p "$trefs/.conductor/tests"
}

case_begin "check_base_test_refs reports a kept test that runs an excluded script"
new_test_refs_fixture
printf '#!/usr/bin/env bash
bash "$SCRIPTS/gone.sh" arg
' > "$trefs/.conductor/tests/test-x.sh"
got=$(check_base_test_refs "$trefs" "scripts/gone.sh")
case "$got" in *"test-x.sh:2: \$SCRIPTS/gone.sh -> scripts/gone.sh"*) ;; *) fail "excluded script not reported: $got" ;; esac

case_begin "check_base_test_refs reports each reference form"
new_test_refs_fixture
cat > "$trefs/.conductor/tests/test-y.sh" <<'EOF2'
cat "${SCRIPTS}/gone.sh"
cp -R "$TESTS_DIR/fixtures/gone/x" .
conductor workflow validate --path "$REPO_ROOT/.conductor/workflows/gone.wf"
source "${REPO_ROOT}/.conductor/scripts/gone.sh"
lib_run "$(lib_path gone)"
EOF2
got=$(check_base_test_refs "$trefs" "scripts/gone.sh
tests/fixtures/gone
workflows/gone.wf")
for want in 'test-y.sh:1: ${SCRIPTS}/gone.sh -> scripts/gone.sh'   'test-y.sh:2: $TESTS_DIR/fixtures/gone/x -> tests/fixtures/gone'   'test-y.sh:3: $REPO_ROOT/.conductor/workflows/gone.wf -> workflows/gone.wf'   'test-y.sh:4: ${REPO_ROOT}/.conductor/scripts/gone.sh -> scripts/gone.sh'   'test-y.sh:5: lib_path gone -> scripts/gone.sh'; do
  case "$got" in *"$want"*) ;; *) fail "missing report $want in: $got" ;; esac
done

case_begin "check_base_test_refs ignores names as data, comments, marked lines, kept paths and prose"
new_test_refs_fixture
cat > "$trefs/.conductor/tests/test-z.sh" <<'EOF2'
assert_eq "gone" "$step" "step name"
mkdir -p "$repo/.conductor/scripts" && : > "$repo/.conductor/scripts/gone.sh"
  # bash "$SCRIPTS/gone.sh" is excluded from the base
if [ -f "$SCRIPTS/gone.sh" ]; then # base-exclude-ok: guarded, the base lacks it
  bash "$SCRIPTS/kept.sh" "$SCRIPTS/gone-not.sh"
fi
EOF2
printf 'Run `bash "$SCRIPTS/gone.sh"` by hand.
' > "$trefs/.conductor/tests/README.md"
assert_eq "" "$(check_base_test_refs "$trefs" "scripts/gone.sh")" "reported references"

new_refs_fixture() {
  refs=$(scratch_dir)
  mkdir -p "$refs/.conductor/workflows" "$refs/.conductor/scripts" "$refs/.conductor/agents" \
    "$refs/.conductor/prompts" "$refs/.conductor/schemas"
  : > "$refs/.conductor/scripts/ok.sh"
  : > "$refs/.conductor/agents/ok.md"
  : > "$refs/.conductor/prompts/ok.md"
  : > "$refs/.conductor/schemas/ok.yaml"
  printf 'workflow child {}\n' > "$refs/.conductor/workflows/child.wf"
}

case_begin "check_base_refs accepts a base whose references all resolve"
new_refs_fixture
cat > "$refs/.conductor/workflows/w.wf" <<'EOF2'
workflow w {
  // call workflow commented-out
  script s {
    run = ".conductor/scripts/ok.sh"
  }
  call ok { with = ["ok"] output = "ok" }
  call workflow child
  call workflow hook-x { optional = true }
}
EOF2
assert_eq "" "$(check_base_refs "$refs")" "reported references"

case_begin "check_base_refs reports each kind of dangling reference"
new_refs_fixture
cat > "$refs/.conductor/workflows/w.wf" <<'EOF2'
workflow w {
  script s {
    run = ".conductor/scripts/missing.sh"
  }
  call workflow missing-child
  call missing-agent
  call ok {
    with = ["ok", "missing-snippet"]
    output = "missing-schema"
  }
}
EOF2
got=$(check_base_refs "$refs")
for want in "scripts/missing.sh" "workflows/missing-child.wf" "agents/missing-agent.md" \
  "prompts/missing-snippet.md" "schemas/missing-schema.yaml"; do
  case "$got" in *"$want"*) ;; *) fail "missing report for $want in: $got" ;; esac
done

case_begin "check_base_refs reports a dangling foreach workflow and a non-optional hook"
new_refs_fixture
cat > "$refs/.conductor/workflows/w.wf" <<'EOF2'
workflow w {
  foreach items {
    workflow = "nope"
  }
  call workflow hook-x
}
EOF2
got=$(check_base_refs "$refs")
case "$got" in *"workflows/nope.wf"*) ;; *) fail "foreach workflow not reported: $got" ;; esac
case "$got" in *"workflows/hook-x.wf"*) ;; *) fail "non-optional hook not reported: $got" ;; esac

case_begin "check_base_refs reports a dangling call directly followed by an optional one"
new_refs_fixture
cat > "$refs/.conductor/workflows/w.wf" <<'EOF2'
workflow w {
  call workflow missing
  call workflow hook-y { optional = true }
  call workflow missing-block {
    inputs { a = "b" }
  }
  call workflow hook-z {
    optional = true
  }
}
EOF2
got=$(check_base_refs "$refs")
case "$got" in *"workflows/missing.wf"*) ;; *) fail "dangling call before an optional one not reported: $got" ;; esac
case "$got" in *"workflows/missing-block.wf"*) ;; *) fail "dangling block call not reported: $got" ;; esac
case "$got" in *"hook-y"*|*"hook-z"*) fail "optional calls reported: $got" ;; esac

case_begin "check_base_refs resolves a run and a lib_path named without the ending (#4127)"
new_refs_fixture
cat > "$refs/.conductor/workflows/w.wf" <<'EOF2'
workflow w {
  script s {
    run = ".conductor/scripts/ok"
  }
  script t {
    run = ".conductor/scripts/missing"
  }
}
EOF2
printf 'lib_run "$(lib_path ok)"\nlib_run "$(lib_path nope)"\n# lib_path commented\n' > "$refs/.conductor/scripts/user.sh"
got=$(check_base_refs "$refs")
case "$got" in *"run scripts/missing -> scripts/missing"*) ;; *) fail "dangling ending-less run not reported: $got" ;; esac
case "$got" in *"lib_path nope -> scripts/nope"*) ;; *) fail "dangling ending-less lib_path not reported: $got" ;; esac
case "$got" in *"scripts/ok"*|*"commented"*) fail "resolving or commented names reported: $got" ;; esac

case_begin "check_base_refs reports a lib_path of a file the base lacks"
new_refs_fixture
printf 'source "$(lib_path ok.sh)"\nsource "$(lib_path lib-missing.sh)"\n' > "$refs/.conductor/scripts/user.sh"
got=$(check_base_refs "$refs")
case "$got" in *"lib_path lib-missing.sh -> scripts/lib-missing.sh"*) ;; *) fail "dangling lib_path not reported: $got" ;; esac
case "$got" in *"ok.sh"*) fail "resolving lib_path reported: $got" ;; esac

finish

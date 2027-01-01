#!/usr/bin/env bash
# paired-start as a whole (#4389): no agent step runs when the compile passes and CI is green, the
# fix rounds are capped, and none of the workflow's files is in the pipeline base. The structure
# is read from paired-start.wf; paired-start-compile.sh runs with a `cargo` stub and
# paired-start-ci.sh beside a stub of the base's wait-for-pr-checks. Not in the pipeline base,
# like the workflow.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

export GH_RETRY_DELAYS=0
WF="$REPO_ROOT/.conductor/workflows/paired-start.wf"
[ -f "$WF" ] || die "no $WF"

# guards — for each `call` of the workflow, the innermost block it is in, one line each:
# "<agent>: <the block's opening line>". Strings and // comments are left out before the braces
# are counted.
guards() {
  awk '
    {
      line = $0
      gsub(/"[^"]*"/, "\"\"", line)
      sub(/\/\/.*$/, "", line)
      text = line
      gsub(/^[ \t]+|[ \t]+$/, "", text)
      if (text ~ /^call /) { split(text, w, /[ \t{]+/); print w[2] ": " (depth ? open[depth] : "top") }
      n = length(line)
      for (i = 1; i <= n; i++) {
        c = substr(line, i, 1)
        if (c == "{") { depth++; open[depth] = text }
        else if (c == "}") depth--
      }
    }' "$WF"
}

case_begin "no agent step runs when step 4 passes and CI is green: every call sits under a failure marker"
got=$(guards)
assert_eq "paired-start-fix-build: if paired-start-compile.compile_failed {
paired-start-fix-ci: if paired-start-ci.ci_failed {" "$got" "the calls and their guards"
# Each guard's marker comes only from its script's failure path.
for pair in "paired-start-compile.sh:compile_failed" "paired-start-ci.sh:ci_failed"; do
  script="${pair%%:*}" marker="${pair#*:}"
  assert_eq 1 "$(grep -cF "'[\"${marker}\"]'" "$SCRIPTS/$script" || true)" "places $script emits $marker"
done

# ---------------------------------------------------------------- the compile
BIN=$(scratch_dir)
cat > "$BIN/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $* home=$CONDUCTOR_HOME db=${CONDUCTOR_DB_PATH:-}" >> "$STUB_DIR/calls"
[ "$*" = "clippy --workspace --all-targets --locked -- -D warnings" ] || { echo "cargo stub: unexpected call: $*" >&2; exit 1; }
if [ -f "$STUB_DIR/broken" ]; then
  printf 'warning: unused\n\nerror[E0063]: missing field `phase` in initializer of `After`\n  --> conductor-core/src/queue/ops.rs:12:5\n\nerror: could not compile `conductor-core`\n' >&2
  exit 101
fi
STUB
chmod +x "$BIN/cargo"

setup() {
  STUB_DIR=$(scratch_dir)
  REAL_HOME=$(scratch_dir)
  export STUB_DIR
  WT=$(scratch_repo)
  commit_file "$WT" a.txt a init
  cd "$WT" || die "cd failed"
  GIT_DIR_WT=$(git rev-parse --absolute-git-dir)
}
compile() { # [ENV=VAL...]
  run_script paired-start-compile.sh PATH="$BIN:$PATH" CONDUCTOR_HOME="$REAL_HOME" CONDUCTOR_DB_PATH="$REAL_HOME/x.db" \
    LIBRARY=runkon LIBRARY_VERSION=0.27.0-alpha LIBRARY_PATH="" LINKS="runkon#11 by #900" DRY_RUN=false "$@"
}

case_begin "step 4: a passing compile emits no compile_failed, so the fix agent doesn't run"
setup
compile
assert_exit 0
assert_no_markers
grep -F "home=$REAL_HOME" "$STUB_DIR/calls" >/dev/null && fail "clippy ran with the real CONDUCTOR_HOME"
grep -E 'db=.+$' "$STUB_DIR/calls" >/dev/null && fail "clippy ran with CONDUCTOR_DB_PATH set: $(cat "$STUB_DIR/calls")"
: > "$STUB_DIR/calls"
compile
assert_exit 0
assert_no_markers
assert_context_contains "passed on this commit already"
assert_eq "" "$(cat "$STUB_DIR/calls")" "builds on a resume"

case_begin "step 4: a failed compile emits compile_failed with the brief, and the fourth failure refuses"
setup
touch "$STUB_DIR/broken"
for round in 1 2 3; do
  compile
  assert_exit 0
  assert_marker compile_failed
done
assert_jq ".paired_build_brief == \"$GIT_DIR_WT/paired-start-fix-brief.md\""
grep -F 'missing field `phase`' "$GIT_DIR_WT/paired-start-fix-brief.md" >/dev/null || fail "the brief lacks the error"
grep -F 'runkon#11 by #900' "$GIT_DIR_WT/paired-start-fix-brief.md" >/dev/null || fail "the brief lacks the links"
compile
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: the workspace still doesn't compile on runkon's release/0.27.0-alpha after 3 fix rounds"
rm "$STUB_DIR/broken"
compile
assert_exit 0
assert_no_markers
[ ! -f "$GIT_DIR_WT/paired-start-compile-failures" ] || fail "a pass left the failure count"

case_begin "step 4: a failed compile in a dry run refuses, without the marker"
setup
touch "$STUB_DIR/broken"
compile CONDUCTOR_DRY_RUN=true
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: [dry run] the workspace doesn't compile"

# ---------------------------------------------------------------- CI
CI_DIR=$(scratch_dir)
cp "$SCRIPTS/lib-path.sh" "$SCRIPTS/lib-gh-retry.sh" "$SCRIPTS/lib-paired-release.sh" \
  "$SCRIPTS/paired-start-ci.sh" "$CI_DIR/"
cat > "$CI_DIR/wait-for-pr-checks.sh" <<'STUB'
echo "wait $PR_NUMBER $ON_FAIL $DRY_RUN" >> "$STUB_DIR/calls"
out='{"markers": ["checks_green"], "context": "required checks green on 1234567"}'
[ ! -f "$STUB_DIR/red" ] || out='{"markers": ["checks_failed"], "context": "required check failing on 1234567: Test", "failed_checks": "Test"}'
printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$out"
STUB
cat > "$BIN/gh" <<'STUB'
#!/usr/bin/env bash
echo "gh $*" >> "$STUB_DIR/calls"
case "$*" in
  "pr checks 77 --repo acme/host --json name,bucket,link")
    echo '[{"name": "Test", "bucket": "fail", "link": "https://github.com/acme/host/actions/runs/555/job/1"}]'; exit 1 ;;
  "run view 555 --repo acme/host --log-failed") echo "test queue::tests::after ... FAILED" ;;
  *) echo "gh stub: unexpected call: $*" >&2; exit 1 ;;
esac
STUB
chmod +x "$BIN/gh"
ci() { # [ENV=VAL...]
  SCRIPTS="$CI_DIR" run_script paired-start-ci.sh PATH="$BIN:$PATH" PR_NUMBER=77 HOST_REPO=acme/host \
    LINKS="runkon#11 by #900" DRY_RUN=false "$@"
}

case_begin "step 9: green CI emits no ci_failed, so the fix agent doesn't run"
setup
ci
assert_exit 0
assert_no_markers
assert_eq "wait 77 report false" "$(cat "$STUB_DIR/calls")" "calls"

case_begin "step 9: red CI emits ci_failed with the failed log, and the third failure refuses"
setup
touch "$STUB_DIR/red"
for round in 1 2; do
  ci
  assert_exit 0
  assert_marker ci_failed
done
assert_jq ".paired_ci_brief == \"$GIT_DIR_WT/paired-start-ci-brief.md\""
grep -F 'test queue::tests::after ... FAILED' "$GIT_DIR_WT/paired-start-ci-brief.md" >/dev/null || fail "the brief lacks the failed log"
ci
assert_exit 1
assert_stderr_contains "FLOW_STOP: paired release: PR #77's CI still fails after 2 fix rounds"
rm "$STUB_DIR/red"
ci
assert_exit 0
assert_no_markers

# ---------------------------------------------------------------- the pipeline base
case_begin "every file of paired-start is in pipeline/base.toml's exclude, and package-base.sh leaves them out"
cd "$REPO_ROOT" || die "cd failed"
FILES=$(cd .conductor && ls -1 workflows/paired-start* agents/paired-start* scripts/paired-start* tests/test-paired-start* 2>/dev/null)
[ "$(printf '%s\n' "$FILES" | awk 'NF' | wc -l | tr -d ' ')" -ge 20 ] || fail "found too few paired-start files: $FILES"
EXCLUDES=$(awk '/^exclude = \[/ { p = 1; next } p && /^\]/ { p = 0 } p' pipeline/base.toml | sed -n -E 's/^[[:space:]]*"([^"]+)".*/\1/p')
while IFS= read -r f; do
  [ -n "$f" ] || continue
  grep -qxF -- "$f" <<< "$EXCLUDES" || fail "$f is not in pipeline/base.toml's exclude"
done <<< "$FILES"
if git ls-files --error-unmatch .conductor/workflows/paired-start.wf >/dev/null 2>&1; then
  OUT=$(scratch_dir)
  VERSION=$(sed -n -E 's/^version = "([^"]+)".*/\1/p' pipeline/base.toml | head -n 1)
  if bash scripts/release/package-base.sh "$VERSION" "$OUT" >/dev/null 2>"$OUT/err"; then
    LISTED=$(tar -tzf "$OUT/conductor-pipeline-base-$VERSION.tar.gz")
    while IFS= read -r f; do
      [ -n "$f" ] || continue
      case $'\n'"$LISTED"$'\n' in *"/$f"$'\n'* | *$'\n'"$f"$'\n'*) fail "$f is in the packaged base" ;; esac
    done <<< "$FILES"
    grep -F 'paired-start' <<< "$LISTED" >/dev/null && fail "the base has a paired-start file: $(grep -F paired-start <<< "$LISTED")"
  else
    fail "package-base.sh failed: $(tail -n 3 "$OUT/err")"
  fi
else
  echo "SKIP  package-base.sh: paired-start.wf isn't committed yet"
fi

finish

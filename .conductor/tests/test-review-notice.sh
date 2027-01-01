#!/usr/bin/env bash
# review-notice.sh, review-pr's pipeline-notice step, with lib-review-notice.sh (#3641): the
# self-review notice and pin-change section, and that a repo's own submit-review.sh gets them.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh and conductor: `gh pr view` prints $GH_STUB_DIR/base (or fails without it), the
# releases list is $GH_STUB_DIR/releases, and `conductor pipeline fetch V --json` serves the
# fixture tree $CONDUCTOR_STUB_DIR/V. Anything else fails loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "pr view") [ -f "$d/base" ] || exit 1; cat "$d/base"; exit 0 ;;
  "api repos/devinrosen/conductor-ai/releases") cat "$d/releases"; exit 0 ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
  cat > "$1/bin/conductor" <<'STUB'
#!/usr/bin/env bash
if [ "$1 $2" = "pipeline fetch" ] && [ "${4:-}" = "--json" ]; then
  [ -d "${CONDUCTOR_STUB_DIR:?}/$3" ] || { echo "no such base $3" >&2; exit 1; }
  printf '{"version":"%s","path":"%s/%s"}\n' "$3" "$CONDUCTOR_STUB_DIR" "$3"
  exit 0
fi
echo "conductor stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/conductor"
}

# new_case PATH... — scratch repo on branch feature (base origin/main) whose branch changes
# src/a.txt and each PATH; a stub dir in $stub; cd into the repo. With $base_verify set, the
# base also has .conductor/verify.toml with that content.
new_case() {
  repo=$(scratch_repo)
  need_path "$repo" "new_case: repo"
  cd "$repo" || die "cd failed"
  commit_file "$repo" README.md base init
  commit_file "$repo" .conductor/pipeline.toml 'base = "0.25.0"' "pin"
  [ -z "${base_verify:-}" ] || commit_file "$repo" .conductor/verify.toml "$base_verify" "verify config"
  git update-ref refs/remotes/origin/main HEAD
  git checkout -q -b feature
  commit_file "$repo" src/a.txt change "change"
  local p
  for p in "$@"; do commit_file "$repo" "$p" "changed $p" "change $p"; done
  stub=$(scratch_dir)
  write_stub "$stub"
  trees=$(scratch_dir)
  printf 'v0.25.0\nv0.25.1\n' > "$stub/releases"
  local v
  for v in 0.25.0 0.25.1; do
    mkdir -p "$trees/$v/.conductor/agents"
    echo "agent $v" > "$trees/$v/.conductor/agents/review-correctness.md"
  done
}

run_notice() { # [ENV=VAL...]
  run_script review-notice.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" CONDUCTOR_STUB_DIR="$trees" \
    GH_RETRY_DELAYS=0 PR_NUMBER=7 BASE_BRANCH=main "$@"
}
notice() { flow_output | jq -r '.pipeline_notice'; }

# both_fields — every branch exports both fields, since exports persist across iterate-pr's loop.
both_fields() {
  require_flow_output || return
  assert_jq 'has("pipeline_notice") and (.pipeline_notice | type == "string")'
  assert_jq '.pipeline_notice_withhold == "true" or .pipeline_notice_withhold == "false"'
}

case_begin "review pipeline untouched: empty notice, approval not withheld"
new_case
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice == ""'
assert_jq '.pipeline_notice_withhold == "false"'
assert_context_contains "Review pipeline unchanged"

case_begin "a review agent changed: the notice names it and withholds the approval"
new_case .conductor/agents/review-correctness.md
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *"changes the review pipeline that reviewed it"*) ;; *) fail "no self-review notice: $(notice)" ;; esac
case "$(notice)" in *'- `.conductor/agents/review-correctness.md`'*) ;; *) fail "file not listed: $(notice)" ;; esac
case "$(notice)" in "> [!WARNING]"*) ;; *) fail "notice doesn't start with the warning block: $(notice)" ;; esac
assert_context_contains "Review pipeline changed: 1 file(s)"

case_begin "pipeline.toml pin bump: the notice has the pin-change section"
new_case
printf '# bumped\nbase = "0.25.1"\n' > .conductor/pipeline.toml
git add -A && git commit -q -m bump
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *"Pipeline base pin changed: 0.25.0 → 0.25.1"*) ;; *) fail "no pin section: $(notice)" ;; esac
assert_context_contains "Review pipeline changed: 1 file(s)"

case_begin "unresolvable base: couldn't-check notice, approval withheld"
new_case .conductor/agents/review-correctness.md
run_notice BASE_BRANCH=
assert_exit 0
both_fields
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *"Couldn't check whether this PR changes the review pipeline"*) ;; *) fail "no unchecked notice: $(notice)" ;; esac
assert_context_contains "Couldn't check the review pipeline"

case_begin "an empty base falls back to gh pr view"
new_case .conductor/agents/review-correctness.md
echo main > "$stub/base"
run_notice BASE_BRANCH=
assert_exit 0
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *"changes the review pipeline that reviewed it"*) ;; *) fail "fallback base not used: $(notice)" ;; esac

case_begin "git diff fails (unknown base): couldn't-check notice with the error"
new_case
run_notice BASE_BRANCH=nope
assert_exit 0
both_fields
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *"git diff against origin/nope failed"*) ;; *) fail "no diff error: $(notice)" ;; esac

case_begin "changing review-notice.sh or lib-review-notice.sh is a review-pipeline change"
for f in review-notice lib-review-notice; do
  new_case ".conductor/scripts/$f.sh"
  run_notice
  assert_jq '.pipeline_notice_withhold == "true"'
  case "$(notice)" in *".conductor/scripts/$f.sh"*) ;; *) fail "$f.sh not listed: $(notice)" ;; esac
done

case_begin "changing a library or hook that decides the review's result is a review-pipeline change (#4075)"
for f in .conductor/scripts/lib-pipeline-conductor.sh .conductor/scripts/lib-reviewers.sh \
  .conductor/scripts/lib-path.sh .conductor/workflows/hook-reviewers.wf; do
  new_case "$f"
  run_notice
  assert_exit 0
  assert_jq '.pipeline_notice_withhold == "true"'
  case "$(notice)" in *"- \`$f\`"*) ;; *) fail "$f not listed: $(notice)" ;; esac
done

case_begin "changing lib-verify-config.sh or hook-before-review.wf is a review-pipeline change (#4082)"
for f in .conductor/scripts/lib-verify-config.sh .conductor/workflows/hook-before-review.wf; do
  new_case "$f"
  run_notice
  assert_exit 0
  both_fields
  assert_jq '.pipeline_notice_withhold == "true"'
  case "$(notice)" in *"- \`$f\`"*) ;; *) fail "$f not listed: $(notice)" ;; esac
done

case_begin "the scripts that pick reviewers, scope and inputs, and the shared review prompts, are review-pipeline files (#4082)"
for f in .conductor/scripts/select-reviewers.sh .conductor/scripts/select-reviewers.py \
  .conductor/scripts/review-scope.sh .conductor/scripts/fetch-previous-round.sh \
  .conductor/scripts/fetch-plan-decisions.sh .conductor/scripts/validate-workflows.sh \
  .conductor/scripts/lib-check-text.sh .conductor/prompts/review-diff-scope.md \
  .conductor/prompts/off-diff-findings.md .conductor/prompts/repo-context.md; do
  new_case "$f"
  run_notice
  assert_exit 0
  assert_jq '.pipeline_notice_withhold == "true"'
  case "$(notice)" in *"- \`$f\`"*) ;; *) fail "$f not listed: $(notice)" ;; esac
done

case_begin "a prompt no review step uses is not a review-pipeline change (#4082)"
new_case .conductor/prompts/developer-context.md
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice == ""'
assert_jq '.pipeline_notice_withhold == "false"'

VERIFY_BASE='[review]
code_extensions = ["rs"]

[path_tests]
"pipeline/" = { cli = "binary(cli_tests)" }'

case_begin "verify.toml's [review] table changed: the notice lists it and withholds the approval (#4082)"
base_verify="$VERIFY_BASE" new_case
printf '[review]\ncode_extensions = ["rs", "py"]\n\n[path_tests]\n"pipeline/" = { cli = "binary(cli_tests)" }\n' \
  > .conductor/verify.toml
git add -A && git commit -q -m "review table"
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *'- `.conductor/verify.toml` (its `[review]` table)'*) ;; *) fail "verify.toml not listed: $(notice)" ;; esac
assert_context_contains "Review pipeline changed: 1 file(s)"

case_begin "only verify.toml's [path_tests] changed: no notice, approval not withheld (#4082)"
base_verify="$VERIFY_BASE" new_case
printf '[review]\ncode_extensions = ["rs"]\n\n[path_tests]\n"docs/" = { cli = "binary(cli_tests)" }\n' \
  > .conductor/verify.toml
git add -A && git commit -q -m "path tests"
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice == ""'
assert_jq '.pipeline_notice_withhold == "false"'
assert_context_contains "Review pipeline unchanged"

case_begin "verify.toml that doesn't parse: counted as changed, and the notice gives the reason (#4082)"
base_verify="$VERIFY_BASE" new_case
printf '[review\ncode_extensions = ["rs"]\n' > .conductor/verify.toml
git add -A && git commit -q -m "broken"
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice_withhold == "true"'
case "$(notice)" in *'- `.conductor/verify.toml` (couldn'"'"'t compare its `[review]` table: verify.toml at HEAD does not parse'*) ;;
  *) fail "no reason for the unparseable verify.toml: $(notice)" ;; esac
assert_stderr_contains "couldn't compare verify.toml's [review] table"

case_begin "a hook that adds no reviewers is not a review-pipeline change"
new_case .conductor/workflows/hook-before-push.wf
run_notice
assert_exit 0
both_fields
assert_jq '.pipeline_notice == ""'
assert_jq '.pipeline_notice_withhold == "false"'

# --- acceptance: a repo's own submit-review.sh gets the notice (#3641) ---
case_begin "a stub submit-review.sh override gets the notice through review-pr.wf's wiring"
new_case .conductor/agents/review-correctness.md
run_notice
assert_exit 0
OUT=$(flow_output)
# The submit-review env mapping, taken from the real review-pr.wf, so dropping it fails here.
WF="$REPO_ROOT/.conductor/workflows/review-pr.wf"
submit_env=$(awk '/script submit-review \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$WF")
notice_var=$(printf '%s\n' "$submit_env" | sed -n 's/^ *REVIEW_NOTICE *= *"{{\([a-z_]*\)}}".*/\1/p')
withhold_var=$(printf '%s\n' "$submit_env" | sed -n 's/^ *REVIEW_NOTICE_WITHHOLD *= *"{{\([a-z_]*\)}}".*/\1/p')
[ -n "$notice_var" ] || fail "review-pr.wf's submit-review doesn't pass REVIEW_NOTICE"
[ -n "$withhold_var" ] || fail "review-pr.wf's submit-review doesn't pass REVIEW_NOTICE_WITHHOLD"
# Both names must be exported by the pipeline-notice step that runs earlier in review-pr.
grep -q 'run = ".conductor/scripts/review-notice"' "$WF" || fail "review-pr.wf has no pipeline-notice step"
printf '%s' "$OUT" | jq -e --arg n "$notice_var" --arg w "$withhold_var" 'has($n) and has($w)' >/dev/null \
  || fail "review-notice.sh doesn't export $notice_var and $withhold_var: $OUT"
given_notice=$(printf '%s' "$OUT" | jq -r --arg n "$notice_var" '.[$n]')
given_withhold=$(printf '%s' "$OUT" | jq -r --arg w "$withhold_var" '.[$w]')

# The repo layer overrides submit-review.sh with a stub: a heading plus $REVIEW_NOTICE as the
# body, and "comment" or "approve" by $REVIEW_NOTICE_WITHHOLD.
layer=$(cd "$(scratch_dir)" && pwd)
mkdir -p "$layer/.conductor/scripts"
cat > "$layer/.conductor/scripts/submit-review.sh" <<'EOF2'
#!/usr/bin/env bash
set -u
printf '## Repo Review — All Clear\n\n%s\n' "${REVIEW_NOTICE}" > "${STUB_OUT:?}/body"
if [ "${REVIEW_NOTICE_WITHHOLD}" = "true" ]; then echo comment; else echo approve; fi > "$STUB_OUT/event"
EOF2
# Resolve submit-review.sh the way a run does: the repo's override shadows the base copy.
own=$(cd "$(scratch_dir)" && pwd)
cp "$SCRIPTS/lib-path.sh" "$own/lib-path.sh"
printf '#!/usr/bin/env bash\nsource "$(dirname "${BASH_SOURCE[0]}")/lib-path.sh"\nlib_path "$1"\n' > "$own/resolve.sh"
resolved=$(CONDUCTOR_PIPELINE_REPO="$layer/.conductor" CONDUCTOR_PIPELINE_BASE="$REPO_ROOT/.conductor" \
  bash "$own/resolve.sh" submit-review.sh)
assert_eq "$layer/.conductor/scripts/submit-review.sh" "$resolved" "resolved submit-review.sh"
stub_out=$(scratch_dir)
env STUB_OUT="$stub_out" REVIEW_NOTICE="$given_notice" REVIEW_NOTICE_WITHHOLD="$given_withhold" bash "$resolved" \
  || fail "stub override failed"
body=$(cat "$stub_out/body" 2>/dev/null)
case "$body" in *"changes the review pipeline that reviewed it"*) ;; *) fail "notice not in the override's review: $body" ;; esac
case "$body" in *'.conductor/agents/review-correctness.md'*) ;; *) fail "file list not in the override's review: $body" ;; esac
assert_eq "comment" "$(cat "$stub_out/event" 2>/dev/null)" "override's event"

case_begin "pipeline-notice isn't named review-* and isn't the step right before submit-review"
WF="$REPO_ROOT/.conductor/workflows/review-pr.wf"
step=$(awk '/^  *script [a-z-]+ \{/ { name = $2 } /run = ".conductor\/scripts\/review-notice"/ { print name; exit }' "$WF")
assert_eq "pipeline-notice" "$step" "step name"
prev=$(grep -oE '^  *(script|call|parallel|if|while|gate)[^{]*' "$WF" \
  | awk '/script submit-review/ { print last; exit } { last = $0 }')
case "$prev" in *pipeline-notice*) fail "pipeline-notice runs right before submit-review" ;; esac

finish

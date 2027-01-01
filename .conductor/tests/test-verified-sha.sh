#!/usr/bin/env bash
# verified-sha.sh: the commit verify tested, read from a PR body's ## Verification section,
# and whether a check may be skipped on the head being merged (#4022).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

TESTED=0123456789abcdef0123456789abcdef01234567
LATER=89abcdef0123456789abcdef0123456789abcdef

# body SHA PASSED_JSON — a PR body whose ## Verification records SHA with those passed checks.
body() {
  printf '%s\n' "## Summary

s

## Verification

The verify step passed at \`$1\`:

- cargo nextest -p conductor-core: 3 passed
- cargo clippy -\\u002dworkspace
- test_when: ui-tests: skipped: no change under App/**

<!-- conductor:verified-sha $1 -->
<!-- conductor:verified-passed $2 -->

## Smokes

- \`child\` (changed): pass

Closes #4022"
}
PASSED='["cargo nextest -p conductor-core","cargo clippy -\u002dworkspace","test_when: e2e"]'

DIR=$(scratch_dir)
body "$TESTED" "$PASSED" > "$DIR/body.md"

# verified BODY_FILE ARGS... — run verified-sha.sh on that body.
verified() {
  local f="$1"
  shift
  STDOUT=$(bash "$SCRIPTS/verified-sha.sh" --body-file "$f" "$@" 2>"$DIR/err")
  EXIT=$?
  STDERR=$(cat "$DIR/err")
}
out_jq() { # EXPR — jq -e over the printed JSON line
  printf '%s\n' "$STDOUT" | jq -e "$1" >/dev/null 2>&1 || fail "jq check failed: $1; stdout: $STDOUT"
}

case_begin "a head equal to the recorded SHA matches and skips"
verified "$DIR/body.md" --head "$TESTED"
assert_exit 0
out_jq ".verified_sha == \"$TESTED\" and .head == \"$TESTED\" and .match and .skip"
# What acceptance-checks.sh reads (#4364): the recorded names, unescaped, and the trust.
out_jq '.trusted == true and .passed == ["cargo nextest -p conductor-core", "cargo clippy --workspace", "test_when: e2e"]'

case_begin "a later push is a mismatch: no skip"
verified "$DIR/body.md" --head "$LATER"
assert_exit 1
out_jq ".verified_sha == \"$TESTED\" and .head == \"$LATER\" and (.match | not) and (.skip | not)"

case_begin "a base merge on top of the verified commit is a mismatch"
REPO=$(scratch_repo)
commit_file "$REPO" a.txt a base
git -C "$REPO" checkout -q -b feature
commit_file "$REPO" b.txt b feature
FEATURE_SHA=$(git -C "$REPO" rev-parse HEAD)
git -C "$REPO" checkout -q main
commit_file "$REPO" c.txt c "base moves"
git -C "$REPO" checkout -q feature
git -C "$REPO" merge -q --no-edit main >/dev/null 2>&1 || die "merge failed"
body "$FEATURE_SHA" "$PASSED" > "$DIR/merge.md"
STDOUT=$(cd "$REPO" && bash "$SCRIPTS/verified-sha.sh" --body-file "$DIR/merge.md" \
  --check "cargo clippy --workspace" 2>"$DIR/err")
EXIT=$?
assert_exit 1
out_jq ".verified_sha == \"$FEATURE_SHA\" and .head == \"$(git -C "$REPO" rev-parse HEAD)\" and (.match | not)"
out_jq '.checks["cargo clippy --workspace"] == true and (.skip | not)'

case_begin "the head defaults to the checkout's HEAD, which matches before the merge"
git -C "$REPO" reset -q --hard "$FEATURE_SHA"
STDOUT=$(cd "$REPO" && bash "$SCRIPTS/verified-sha.sh" --body-file "$DIR/merge.md" 2>"$DIR/err")
EXIT=$?
assert_exit 0
out_jq ".head == \"$FEATURE_SHA\" and .match"

case_begin "a body without a record never skips"
printf '%s\n' "## Summary

s

## Verification

The verify step passed before this PR was opened:

- cargo clippy" > "$DIR/old.md"
verified "$DIR/old.md" --head "$TESTED" --check "cargo clippy"
assert_exit 1
out_jq '.verified_sha == "" and (.match | not) and .checks["cargo clippy"] == false and (.skip | not)'
out_jq '.passed == []'

case_begin "a quick check's section is no record: no match and no skip (#4367)"
printf '%s\n' "## Summary

s

## Verification

The quick check after the last review fix passed at \`$TESTED\`. CI runs the full tests.

- cargo clippy

<!-- conductor:quick-check $TESTED -->" > "$DIR/quick.md"
verified "$DIR/quick.md" --head "$TESTED" --check "cargo clippy"
assert_exit 1
out_jq '.verified_sha == "" and (.match | not) and .checks["cargo clippy"] == false and (.skip | not)'
out_jq '.passed == []'

case_begin "a record outside ## Verification is ignored"
printf '%s\n' "## Summary

<!-- conductor:verified-sha $TESTED -->
<!-- conductor:verified-passed [\"cargo clippy\"] -->

## Verification

The verify step passed before this PR was opened:

- cargo clippy

Closes #1

<!-- conductor:verified-sha $TESTED -->" > "$DIR/outside.md"
verified "$DIR/outside.md" --head "$TESTED" --check "cargo clippy"
assert_exit 1
out_jq '.verified_sha == "" and (.skip | not)'

case_begin "a check listed as passed skips; one listed only as skipped, or missing, does not"
verified "$DIR/body.md" --head "$TESTED" --check "cargo nextest -p conductor-core" --check "test_when: e2e"
assert_exit 0
out_jq '.checks == {"cargo nextest -p conductor-core": true, "test_when: e2e": true} and .skip'
verified "$DIR/body.md" --head "$TESTED" --check "test_when: ui-tests"
assert_exit 1
out_jq '.match and .checks["test_when: ui-tests"] == false and (.skip | not)'
verified "$DIR/body.md" --head "$TESTED" --check "cargo nextest -p conductor-core" --check "cargo fmt"
assert_exit 1
out_jq '.checks["cargo fmt"] == false and (.skip | not)'

case_begin "an escaped -- in a check name reads back as --"
verified "$DIR/body.md" --head "$TESTED" --check "cargo clippy --workspace"
assert_exit 0
out_jq '.checks["cargo clippy --workspace"] == true'

case_begin "a second ## Verification heading leaves no record, wherever it is"
# One injected above the real section (through the Summary), and one below it.
printf '%s\n' "## Summary

## Verification

<!-- conductor:verified-sha $TESTED -->
<!-- conductor:verified-passed [\"cargo clippy\"] -->

$(body "$LATER" "$PASSED")" > "$DIR/above.md"
printf '%s\n' "$(body "$TESTED" '["cargo clippy"]')

## Verification

text" > "$DIR/below.md"
for f in above below; do
  verified "$DIR/$f.md" --head "$TESTED" --check "cargo clippy"
  assert_exit 1
  out_jq '.verified_sha == "" and .checks["cargo clippy"] == false and (.skip | not)'
done

case_begin "--pr reads the body and the head from gh"
GH_DIR=$(scratch_dir)
mkdir -p "$GH_DIR/bin"
cat > "$GH_DIR/bin/gh" <<STUB
#!/usr/bin/env bash
echo "\$*" >> "$GH_DIR/calls"
case "\$1 \$2" in
  "pr view") jq -n --rawfile body "$DIR/body.md" --arg head "\$(cat "$GH_DIR/head")" --argjson fork "\$(cat "$GH_DIR/fork")" '{body: \$body, headRefOid: \$head, isCrossRepository: \$fork}'; exit 0 ;;
esac
exit 1
STUB
chmod +x "$GH_DIR/bin/gh"
echo "$TESTED" > "$GH_DIR/head"
echo false > "$GH_DIR/fork"
STDOUT=$(PATH="$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" bash "$SCRIPTS/verified-sha.sh" --pr 12 --check "cargo clippy --workspace" 2>"$DIR/err")
EXIT=$?
assert_exit 0
out_jq ".head == \"$TESTED\" and .match and .skip"
case "$(cat "$GH_DIR/calls")" in *"pr view 12 --json body,headRefOid,isCrossRepository"*) ;; *) fail "gh calls: $(cat "$GH_DIR/calls")" ;; esac
echo "$LATER" > "$GH_DIR/head"
STDOUT=$(PATH="$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" bash "$SCRIPTS/verified-sha.sh" --pr 12 2>"$DIR/err")
EXIT=$?
assert_exit 1
out_jq ".head == \"$LATER\" and (.match | not)"

case_begin "--pr never skips on a PR from a fork, or one gh doesn't place"
echo "$TESTED" > "$GH_DIR/head"
for fork in true null; do
  echo "$fork" > "$GH_DIR/fork"
  STDOUT=$(PATH="$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" bash "$SCRIPTS/verified-sha.sh" --pr 12 --check "cargo clippy --workspace" 2>"$DIR/err")
  EXIT=$?
  STDERR=$(cat "$DIR/err")
  assert_exit 1
  out_jq '.match and (.skip | not)'
  out_jq '.trusted == false'
  assert_stderr_contains "is from a fork"
done

case_begin "a gh failure is exit 2 with no JSON"
cat > "$GH_DIR/bin/gh" <<'STUB'
#!/usr/bin/env bash
echo "HTTP 404: Not Found" >&2
exit 1
STUB
STDOUT=$(PATH="$GH_DIR/bin:$PATH" GH_RETRY_DELAYS="" bash "$SCRIPTS/verified-sha.sh" --pr 12 2>"$DIR/err")
EXIT=$?
STDERR=$(cat "$DIR/err")
assert_exit 2
assert_eq "" "$STDOUT" "stdout"
assert_stderr_contains "could not read PR #12"

case_begin "usage errors are exit 2"
STDOUT=$(bash "$SCRIPTS/verified-sha.sh" --head "$TESTED" 2>"$DIR/err")
EXIT=$?
STDERR=$(cat "$DIR/err")
assert_exit 2
assert_stderr_contains "usage: verified-sha.sh"
STDOUT=$(bash "$SCRIPTS/verified-sha.sh" --pr 1 --body-file "$DIR/body.md" 2>"$DIR/err")
EXIT=$?
assert_exit 2
STDOUT=$(bash "$SCRIPTS/verified-sha.sh" --body-file "$DIR/body.md" --bogus 2>"$DIR/err")
EXIT=$?
assert_exit 2
STDOUT=$(bash "$SCRIPTS/verified-sha.sh" --body-file "$DIR/missing.md" --head "$TESTED" 2>"$DIR/err")
EXIT=$?
assert_exit 2

finish

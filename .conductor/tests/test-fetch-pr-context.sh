#!/usr/bin/env bash
# fetch-pr-context.sh against a stub gh: the diff is cut to its first 50,000 bytes by a reader
# that reads it to the end, so a long diff never ends gh with SIGPIPE and the step with exit 141
# (#4543).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The stub gh: `pr view` prints a small JSON, `pr diff` prints $GH_STUB_DIR/diff, or fails when
# $GH_STUB_DIR/diff_fails exists. Unknown calls fail loudly.
write_stub() { # DIR
  mkdir -p "$1/bin"
  cat > "$1/bin/gh" <<'STUB'
#!/usr/bin/env bash
d="${GH_STUB_DIR:?}"
case "$1 $2" in
  "pr view") echo '{"number":7,"title":"fix: a thing","body":"b"}'; exit 0 ;;
  "pr diff")
    if [ -f "$d/diff_fails" ]; then echo "gh stub: diff failed" >&2; exit 1; fi
    cat "$d/diff"
    exit $? ;;
esac
echo "gh stub: unexpected call: $*" >&2
exit 1
STUB
  chmod +x "$1/bin/gh"
}

stub=$(scratch_dir)
write_stub "$stub"

run_fetch() {
  run_script fetch-pr-context.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" PR_NUMBER=7 "$@"
}

# diff_in_context — the text between the ```diff fence and the closing fence of the context.
diff_in_context() {
  flow_output | jq -r '.context' | awk '
    /^```diff$/ { p = 1; next }
    p { lines[++n] = $0 }
    END { for (i = 1; i < n; i++) print lines[i] }'
}

case_begin "a diff of 240 KB: 20 runs exit 0, and the context holds exactly its first 50,000 bytes (#4543)"
awk 'BEGIN { for (i = 0; i < 4000; i++) printf "+a line %05d of a long diff, padded to sixty characters wide.\n", i }' > "$stub/diff"
size=$(wc -c < "$stub/diff" | tr -d ' ')
assert_eq "yes" "$([ "$size" -ge 204800 ] && echo yes || echo no)" "a diff of at least 200 KB (got $size bytes)"
good_runs=0
for ((i = 0; i < 20; i++)); do
  run_fetch
  [ "$EXIT" -eq 0 ] && good_runs=$((good_runs + 1))
done
assert_eq "20" "$good_runs" "runs of 20 that exit 0"
assert_no_markers
# $(…) drops the trailing newline on both sides alike.
assert_eq "$(head -c 50000 "$stub/diff")" "$(diff_in_context)" "the diff in the context"
assert_context_contains '"title":"fix: a thing"'

case_begin "a small diff is kept whole"
printf 'diff --git a/x b/x\n+one line\n' > "$stub/diff"
run_fetch
assert_exit 0
assert_eq "$(cat "$stub/diff")" "$(diff_in_context)" "the diff in the context"

case_begin "a gh pr diff that fails still fails the step"
touch "$stub/diff_fails"
run_fetch
assert_exit_nonzero
assert_stderr_contains "gh stub: diff failed"
assert_eq "" "$STDOUT" "no FLOW_OUTPUT"
rm -f "$stub/diff_fails"

finish

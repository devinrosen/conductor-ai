#!/usr/bin/env bash
# lib-env-value.sh (#4413): env_value NAME prints the contents of the file named by NAME_FILE
# when that is set and not empty, otherwise the value of NAME; a NAME_FILE that can't be read is
# an error naming the file, never an empty value.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

D=$(scratch_dir)
# The caller sources the library and writes env_value's stdout to a file, so the bytes are
# compared exactly ($(...) would drop trailing newlines).
cat > "$D/caller.sh" <<EOF2
#!/usr/bin/env bash
set -u
source "$SCRIPTS/lib-env-value.sh" || exit 1
env_value "\$1" > "$D/out"
EOF2

# value NAME [ENV=VAL...] — run env_value NAME; STDOUT is the file it wrote, STDERR and EXIT.
value() {
  local name="$1" errf
  shift
  errf=$(mktemp "$TEST_TMP/err.XXXXXX")
  rm -f "$D/out"
  env "$@" bash "$D/caller.sh" "$name" 2>"$errf"
  EXIT=$?
  STDERR=$(cat "$errf")
  rm -f "$errf"
}

# same_bytes A B — the two files are byte-identical.
same_bytes() {
  cmp -s "$1" "$2" || fail "output differs from $1 ($(wc -c < "$1") bytes expected, $(wc -c < "$2" 2>/dev/null) bytes got)"
}

case_begin "env_value prints the file named by NAME_FILE, and the file wins over NAME"
printf '[{"step":"from-file"}]\n' > "$D/v.json"
value BIG -u BIG_FILE BIG='[{"step":"from-env"}]' BIG_FILE="$D/v.json"
assert_exit 0
same_bytes "$D/v.json" "$D/out"

case_begin "env_value prints a 300,000-byte file byte for byte"
head -c 300000 /dev/zero | tr '\0' 'x' > "$D/big"
value BIG -u BIG BIG_FILE="$D/big"
assert_exit 0
same_bytes "$D/big" "$D/out"
assert_eq 300000 "$(wc -c < "$D/out" | tr -d ' ')" "bytes printed"

case_begin "env_value prints a file with no trailing newline as it is"
printf 'no newline' > "$D/nonl"
value BIG -u BIG BIG_FILE="$D/nonl"
assert_exit 0
same_bytes "$D/nonl" "$D/out"

case_begin "env_value prints NAME when NAME_FILE is unset"
value BIG -u BIG_FILE BIG='[{"step":"from-env"}]'
assert_exit 0
assert_eq '[{"step":"from-env"}]' "$(cat "$D/out")" "value"
assert_eq 21 "$(wc -c < "$D/out" | tr -d ' ')" "bytes printed (no newline added)"

case_begin "env_value prints NAME when NAME_FILE is empty"
value BIG BIG_FILE= BIG='[1]'
assert_exit 0
assert_eq '[1]' "$(cat "$D/out")" "value"

case_begin "env_value prints nothing and succeeds when NAME and NAME_FILE are both unset"
value BIG -u BIG -u BIG_FILE
assert_exit 0
assert_eq 0 "$(wc -c < "$D/out" | tr -d ' ')" "bytes printed"

case_begin "env_value fails with the file's name when NAME_FILE names a missing file"
value BIG BIG='[1]' BIG_FILE="$D/missing.json"
assert_exit_nonzero
assert_stderr_contains "BIG_FILE names $D/missing.json, which can't be read"
assert_eq 0 "$(wc -c < "$D/out" | tr -d ' ')" "bytes printed"

case_begin "env_value fails with the file's name when NAME_FILE names an unreadable file"
if [ "$(id -u)" = 0 ]; then
  echo "      (skipped: root reads any file)"
else
  printf '[1]' > "$D/locked"
  chmod 000 "$D/locked"
  value BIG -u BIG BIG_FILE="$D/locked"
  chmod 600 "$D/locked"
  assert_exit_nonzero
  assert_stderr_contains "$D/locked"
  assert_eq 0 "$(wc -c < "$D/out" | tr -d ' ')" "bytes printed"
fi

case_begin "env_value fails with the file's name when NAME_FILE names a directory"
value BIG -u BIG BIG_FILE="$D"
assert_exit_nonzero
assert_stderr_contains "BIG_FILE names $D,"

case_begin "env_value refuses a NAME that isn't a variable name"
for bad in "" "1X" "A-B" 'A;B' 'X[0]'; do
  value "$bad"
  [ "$EXIT" -ne 0 ] || fail "env_value '$bad' succeeded"
  case "$STDERR" in *"is not a variable name"*) ;; *) fail "env_value '$bad': stderr [$STDERR]" ;; esac
done

finish

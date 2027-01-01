#!/usr/bin/env bash
# lib-setting-names.sh: the one reader of a renamed setting in the base's scripts (#4605).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1
# shellcheck source=../scripts/lib-setting-names.sh
source "$(dirname "$0")/../scripts/lib-setting-names.sh" || exit 1

# read_ci TEXT — setting_value TEXT ci runs_on_prs, with what it set as `rc|key|value|error`.
read_ci() {
  local rc=0
  setting_value "$1" ci runs_on_prs || rc=$?
  READ="${rc}|${SETTING_KEY_USED}|${SETTING_VALUE}|${SETTING_ERROR}"
}

case_begin "setting_value: the new name is read"
read_ci '[ci]
runs_on_prs = false'
assert_eq "0|runs_on_prs|false|" "$READ"

case_begin "setting_value: the old name gives the same value, and says it was used"
read_ci '[ci]
pr_checks = false'
assert_eq "0|pr_checks|false|" "$READ"
read_ci '[ci]
pr_checks = true'
assert_eq "0|pr_checks|true|" "$READ"

case_begin "setting_value: neither name, or the key in another table or commented out: nothing"
for text in '' 'base = "0.49.0"' '[ci]
# runs_on_prs = false' '[review]
runs_on_prs = false' '[ci]
[review]
pr_checks = false' '[[ci]]
runs_on_prs = false' 'runs_on_prs = false'; do
  read_ci "$text"
  assert_eq "1|||" "$READ" "for: $text"
done

case_begin "setting_value: both names in the table: returns 2 naming both"
read_ci '[ci]
pr_checks = false
runs_on_prs = false'
case "$READ" in
  "2|||"*'`[ci] pr_checks` and `[ci] runs_on_prs` are the same setting'*'keep only `[ci] runs_on_prs`') ;;
  *) fail "got: $READ" ;;
esac

case_begin "setting_value: spaces, comments, CRLF and a later table, for either name"
for key in runs_on_prs pr_checks; do
  read_ci "# ${key} = true
base = \"0.30.0\"
  [ ci ]  # no CI here
  ${key}=false # none
[review]
${key} = true"
  assert_eq "0|${key}|false|" "$READ" "spaced ${key}"
  read_ci "$(printf '[ci]\r\n%s = false\r\n' "${key}")"
  assert_eq "0|${key}|false|" "$READ" "CRLF ${key}"
done

case_begin "setting_value: the value is the rest of the line, quoted or not"
read_ci '[ci]
runs_on_prs = "false"'
assert_eq '0|runs_on_prs|"false"|' "$READ"
read_ci '[ci]
runs_on_prs ='
assert_eq "0|runs_on_prs||" "$READ"

case_begin "setting_value: a key with no old name, and the root table"
rc=0
setting_value 'runs_on_prs = false
[ci]
other = 1' "" runs_on_prs || rc=$?
assert_eq "0|runs_on_prs|false" "${rc}|${SETTING_KEY_USED}|${SETTING_VALUE}"
rc=0
setting_value '[ci]
other = 1' ci other || rc=$?
assert_eq "0|other|1" "${rc}|${SETTING_KEY_USED}|${SETTING_VALUE}"

finish

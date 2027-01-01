#!/usr/bin/env bash
# No pipeline script guesses from `{{` whether a value is set (#4630). The engine never hands a
# script the text `{{name}}` for a variable without a value: a script's env gets it empty, and a
# child workflow's input that is one unset `{{name}}` is left out, so the child's default applies.
# A check for `{{` can only throw away real text that quotes a placeholder (an acceptance report,
# an earlier step's context). Empty means "not set".
#
# A comparison with `{{` stays only where such text really arrives from somewhere else, with a
# comment `# {{ arrives: <from where>` on the line itself or in the comment lines just above it.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# The forms of a comparison with `{{`, as one extended regex: a glob (`*"{{"*`, `'{{'*`), an
# equality or a bash regex (`= "{{`, `=~ "{{`), an escaped `\{\{` (a regex or a prefix strip such
# as `${x#\{\{}`), a jq or Python call (`contains("{{")`, `startswith("{{")`) and Python's
# `"{{" in x`.
q="[\"']"
PLACEHOLDER_CHECK="\\{\\{${q}?\\*|=~?[[:space:]]*${q}\\{\\{|\\\\\\\\?\\{\\\\\\\\?\\{|(contains|startswith|endswith|index|test)\\([[:space:]]*${q}\\\$?\\{\\{|${q}\\{\\{${q}[[:space:]]+(not[[:space:]]+)?in[[:space:]]"
export PLACEHOLDER_CHECK

# placeholder_check_hits FILE... — print FILE:LINE: TEXT for each line that compares a value
# with `{{` and has no `# {{ arrives:` comment on it or in the comment lines just above it.
# Comment lines themselves are not scanned.
placeholder_check_hits() {
  awk '
    FNR == 1 { marked = 0 }
    /^[[:space:]]*#/ { if (index($0, "# {{ arrives:")) marked = 1; next }
    {
      if ($0 ~ ENVIRON["PLACEHOLDER_CHECK"] && !marked && !index($0, "# {{ arrives:"))
        print FILENAME ":" FNR ": " $0
      marked = 0
    }
  ' "$@"
}

# check_targets DIR — the bash and Python scripts in DIR.
check_targets() {
  local f
  for f in "$1"/*.sh "$1"/*.py; do
    [ -f "$f" ] && echo "$f"
  done
  return 0
}

case_begin "no pipeline script checks a value for {{ without saying where it arrives from"
targets=()
while IFS= read -r f; do targets+=("$f"); done < <(check_targets "$SCRIPTS")
[ "${#targets[@]}" -gt 0 ] || fail "no scripts to check under $SCRIPTS"
if [ "${#targets[@]}" -gt 0 ]; then
  hits=$(placeholder_check_hits "${targets[@]}")
  [ -z "$hits" ] || fail "a script checks a value for {{ (empty means not set; a value never holds an unset {{name}}). Where {{ really arrives from elsewhere, say from where in a '# {{ arrives:' comment above it:
$hits"
fi

case_begin "the guard catches a planted check, and lets a marked one and plain text pass"
d=$(scratch_dir)
# Built from $b so this file's own lines aren't checks and the real-tree case would still pass on
# a copy of it.
b='{{'
cat > "$d/planted.sh" <<EOF2
#!/usr/bin/env bash
[[ "\${PR_NUMBER}" == *"$b"* ]] && PR_NUMBER=""
case "\${BASE}" in "" | *"$b"*) BASE=main ;; esac
case "\${NOTE}" in '$b'*'}}') NOTE="" ;; esac
[ "\${NOTE}" = '${b}human_review.feedback}}' ] && NOTE=""
[ "\${pr#\\{\\{}" != "\${pr}" ] && pr=""
tmpl_re='^\\{\\{[[:alnum:]_.]+\\}\\}\$'
jq -r 'select(contains("$b") | not)' <<< "\$x"
[[ "\$x" =~ "$b" ]] && x=""
# [[ "\${x}" == *"$b"* ]] a comment is not a check
echo "${b}failure}}"
# {{ arrives: GitHub Actions expressions in a job name.
[[ "\$job" == *"\\\${$b"* ]] && echo matrix
# {{ arrives: a check name read from GitHub,
# which a gate prompt would keep literally.
name=\$(jq -r 'gsub("\\\\{\\\\{"; "")' <<< "\$x")
[[ "\$y" == *"$b"* ]] && y="" # {{ arrives: the same line says where from.
# {{ arrives: only the next line is covered.

[[ "\$z" == *"$b"* ]] && z=""
EOF2
cat > "$d/planted.py" <<EOF2
if value.startswith("$b"):
    value = ""
if "$b" in value:
    value = ""
EOF2
hits=$(placeholder_check_hits "$d/planted.sh" "$d/planted.py" | cut -d: -f1,2 | sed "s|^$d/||")
expected="planted.sh:2
planted.sh:3
planted.sh:4
planted.sh:5
planted.sh:6
planted.sh:7
planted.sh:8
planted.sh:9
planted.sh:20
planted.py:1
planted.py:3"
assert_eq "$expected" "$hits" "hits"

case_begin "a new check in a copy of the scripts fails the guard"
copy="$d/scripts"
mkdir -p "$copy"
cp "$SCRIPTS"/*.sh "$copy/"
targets=()
while IFS= read -r f; do targets+=("$f"); done < <(check_targets "$copy")
assert_eq "" "$(placeholder_check_hits "${targets[@]}")" "hits in the unchanged copy"
printf '[[ "${SINCE:-}" == *"%s"* ]] && SINCE=""\n' "$b" >> "$copy/review-scope.sh"
hits=$(placeholder_check_hits "${targets[@]}" | sed "s|^$copy/||" | cut -d: -f1)
assert_eq "review-scope.sh" "$hits" "the new check is found"

finish

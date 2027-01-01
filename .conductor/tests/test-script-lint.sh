#!/usr/bin/env bash
# Pipeline script lint (#3692): no script, library or test that runs under `set -o pipefail`
# pipes into a grep that stops reading early (-q, -l, -m, --quiet, --silent,
# --files-with-matches, --max-count). grep exits at its first match, the writer on the left
# of the pipe gets SIGPIPE and exits 141, and pipefail makes the whole pipeline fail, so an
# `if` reads a match as no match. On a busy machine verify.sh skipped the workflow smokes
# this way. Read one variable with a here-string (`grep -q pat <<< "$v"`), or let grep read
# all its input (`... | grep pat >/dev/null`).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# lint_targets DIR... — print the *.sh files in each DIR that the rule covers: those with a
# `set ... pipefail` line, and every lib*.sh, since a sourced library runs under its caller's
# options.
lint_targets() {
  local d f
  for d in "$@"; do
    for f in "$d"/*.sh; do
      [ -f "$f" ] || continue
      case "$(basename "$f")" in
        lib*.sh) echo "$f" ;;
        *) grep -E '^[[:space:]]*set[[:space:]].*pipefail' "$f" >/dev/null && echo "$f" ;;
      esac
    done
  done
  return 0
}

# early_grep_hits FILE... — print FILE:LINE: TEXT for each line that pipes (a single `|`,
# not `||`) into grep with an option that stops reading early: a short-option cluster holding
# q, l or m (-q, -qE, -Eq, -lq, -m1), or --quiet, --silent, --files-with-matches or
# --max-count. Comment lines are skipped. A line ending in `|` (or `| \`) joins the next line,
# so a grep on a continuation line is checked too.
early_grep_hits() {
  awk '
    function early(s,   rest, n, toks, j, t) {
      while (match(s, /\|[[:space:]]*grep([[:space:]]|$)/)) {
        rest = substr(s, RSTART + RLENGTH)
        if (RSTART > 1 && substr(s, RSTART - 1, 1) == "|") { s = substr(s, RSTART + 1); continue }
        n = split(rest, toks, /[[:space:]]+/)
        for (j = 1; j <= n; j++) {
          t = toks[j]
          if (t == "") continue
          if (t == "--" || substr(t, 1, 1) != "-") break
          if (substr(t, 1, 2) == "--") {
            if (t ~ /^--(quiet|silent|files-with-matches|max-count)/) return 1
            continue
          }
          if (t ~ /^-[A-Za-z0-9]*[qlm]/) return 1
        }
        s = substr(s, RSTART + 1)
      }
      return 0
    }
    FNR == 1 { carry = 0 }
    /^[[:space:]]*#/ { next }
    {
      line = (carry ? "| " : "") $0
      if (early(line)) print FILENAME ":" FNR ": " $0
      carry = ($0 ~ /(^|[^|])\|[[:space:]]*\\?[[:space:]]*$/)
    }
  ' "$@"
}

case_begin "no pipefail script, library or test pipes into an early-exit grep"
targets=()
while IFS= read -r f; do targets+=("$f"); done < <(lint_targets "$SCRIPTS" "$TESTS_DIR")
[ "${#targets[@]}" -gt 0 ] || fail "no files to lint under $SCRIPTS and $TESTS_DIR"
if [ "${#targets[@]}" -gt 0 ]; then
  hits=$(early_grep_hits "${targets[@]}")
  [ -z "$hits" ] || fail "pipe into an early-exit grep under pipefail (use <<< or >/dev/null):
$hits"
fi

case_begin "the guard catches a planted example"
d=$(scratch_dir)
# Built from $g so this file's own lines don't pipe into grep and the real-tree case still
# scans it.
g=grep
cat > "$d/planted.sh" <<EOF2
#!/usr/bin/env bash
set -uo pipefail
printf '%s\n' "\$x" | $g -q foo && echo 1
echo "\$x" | $g -Eq 'a|b' && echo 2
echo "\$x" | $g -F -q -- foo && echo 3
cat a b | $g -lq foo && echo 4
cat a | $g --quiet foo && echo 5
cat a | $g -m1 foo && echo 6
cat a |
  $g -qx foo && echo 7
false || $g -q foo a.txt
$g -q foo a.txt
cat a | $g -E 'q|l' >/dev/null && echo 8
cat a | $g -c -- -q
# cat a | $g -q foo
$g -q foo <<< "\$x"
EOF2
cat > "$d/lib-planted.sh" <<EOF2
# no pipefail of its own: sourced by callers that set it
cat a | $g -qE foo
EOF2
cat > "$d/plain.sh" <<EOF2
#!/usr/bin/env bash
set -u
cat a | $g -q foo
EOF2
targets=()
while IFS= read -r f; do targets+=("$f"); done < <(lint_targets "$d")
assert_eq "$d/lib-planted.sh $d/planted.sh" "${targets[*]}" "files linted"
hits=$(early_grep_hits "${targets[@]}" | cut -d: -f1,2 | sed "s|^$d/||")
expected="lib-planted.sh:2
planted.sh:3
planted.sh:4
planted.sh:5
planted.sh:6
planted.sh:7
planted.sh:8
planted.sh:10"
assert_eq "$expected" "$hits" "hits"

finish

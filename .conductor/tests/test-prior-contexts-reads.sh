#!/usr/bin/env bash
# Every pipeline script reads PRIOR_CONTEXTS through env_value (#4413). On Linux a PRIOR_CONTEXTS
# over 131,072 bytes arrives as PRIOR_CONTEXTS_FILE with PRIOR_CONTEXTS unset, so a script that
# reads $PRIOR_CONTEXTS directly sees an empty history.
#
# For each .conductor/scripts/*.sh, with full-line comments left out, the check fails when:
#   - code reads $PRIOR_CONTEXTS or ${PRIOR_CONTEXTS…} (not PRIOR_CONTEXTS_FILE) before, or
#     without, the line PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS);
#   - a line exports PRIOR_CONTEXTS without the guard [ -n "${PRIOR_CONTEXTS_FILE-}" ] ||, which
#     would put a value read from the file back into the environment;
#   - a jq --arg/--argjson is given $PRIOR_CONTEXTS, or jq reads env.PRIOR_CONTEXTS: both need the
#     value on a command line or in the environment.
# A read through indirect expansion (record-prepared.sh's ${!v} loop over names) can't be seen
# here; record-prepared.sh reads PRIOR_CONTEXTS through env_value before that loop.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

# check_scripts DIR — print one line per offence ("FILE:LINE: why"); exit 1 when there is any.
check_scripts() {
  local dir="$1" f found=0 out
  for f in "$dir"/*.sh; do
    [ -f "$f" ] || continue
    out=$(awk -v file="$(basename "$f")" '
      /^[[:space:]]*#/ { next }
      {
        line = $0
        # Take PRIOR_CONTEXTS_FILE out first, so only PRIOR_CONTEXTS itself is matched.
        gsub(/PRIOR_CONTEXTS_FILE/, "PRIOR_CONTEXTS__F", line)
        if (line ~ /^[[:space:]]*PRIOR_CONTEXTS=\$\(env_value PRIOR_CONTEXTS\)/) { helper = NR; next }
        if (line ~ /(^|[^A-Za-z0-9_])export([[:space:]][^#]*)?[[:space:]]PRIOR_CONTEXTS([^A-Za-z0-9_]|$)/ \
            && $0 !~ /\[ -n "\$\{PRIOR_CONTEXTS_FILE-\}" \] \|\| export PRIOR_CONTEXTS/)
          printf "%s:%d: exports PRIOR_CONTEXTS without the PRIOR_CONTEXTS_FILE guard\n", file, NR
        if (line ~ /--arg(json)?[[:space:]]+[A-Za-z_][A-Za-z0-9_]*[[:space:]]+"?\$\{?PRIOR_CONTEXTS([^A-Za-z0-9_]|$)/)
          printf "%s:%d: gives PRIOR_CONTEXTS to jq as an argument\n", file, NR
        if (line ~ /env\.PRIOR_CONTEXTS([^A-Za-z0-9_]|$)/)
          printf "%s:%d: reads env.PRIOR_CONTEXTS, which needs it in the environment\n", file, NR
        if (!helper && line ~ /\$(\{)?PRIOR_CONTEXTS([^A-Za-z0-9_]|$)/)
          printf "%s:%d: reads PRIOR_CONTEXTS without PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) before it\n", file, NR
      }' "$f")
    if [ -n "$out" ]; then
      printf '%s\n' "$out"
      found=1
    fi
  done
  [ "$found" -eq 0 ]
}

case_begin "every pipeline script reads PRIOR_CONTEXTS through env_value and never puts it back"
if ! out=$(check_scripts "$SCRIPTS"); then
  fail "scripts that don't read PRIOR_CONTEXTS through env_value:"
  printf '%s\n' "$out" | sed 's/^/        /'
fi

case_begin "every script that calls env_value loads lib-env-value.sh"
for f in "$SCRIPTS"/*.sh; do
  [ "$(basename "$f")" = lib-env-value.sh ] && continue
  grep -q 'env_value PRIOR_CONTEXTS' "$f" || continue
  grep -q 'source "$(lib_path lib-env-value.sh)"' "$f" \
    || fail "$(basename "$f") calls env_value but doesn't source lib-env-value.sh through lib_path"
done

# The check itself: each bad form is caught, and the good forms pass.
D=$(scratch_dir)
bad() { # NAME BODY — a scratch dir with one script; the check must fail on it
  rm -f "$D"/*.sh
  printf '#!/usr/bin/env bash\n%s\n' "$2" > "$D/$1.sh"
  if out=$(check_scripts "$D"); then
    fail "the check passed a script that $1: $2"
  fi
}

case_begin "the check fails on a script that reads PRIOR_CONTEXTS without the helper"
bad reads-directly 'jq length <<< "${PRIOR_CONTEXTS:-[]}"'
bad reads-bare 'echo "$PRIOR_CONTEXTS" | jq length'
bad reads-before-helper 'x="${PRIOR_CONTEXTS:-}"
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1'

case_begin "the check fails on a script that puts PRIOR_CONTEXTS back into the environment or on a command line"
bad exports 'PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
export PRIOR_CONTEXTS'
bad exports-assigned 'export PRIOR_CONTEXTS="${PRIOR_CONTEXTS:-}"'
bad passes-argjson 'PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
jq -n --argjson prior "${PRIOR_CONTEXTS}" "\$prior"'
bad passes-arg 'PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
jq -n --arg context "$PRIOR_CONTEXTS" "\$context"'
bad reads-env 'PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
jq -n "env.PRIOR_CONTEXTS | fromjson"'

case_begin "the check passes the forms the scripts use"
rm -f "$D"/*.sh
cat > "$D/good.sh" <<'EOF2'
#!/usr/bin/env bash
# A comment may name $PRIOR_CONTEXTS and export PRIOR_CONTEXTS.
[ -n "${PRIOR_CONTEXTS_FILE:-}" ] && echo "from a file"
echo "PRIOR_CONTEXTS can't be read" >&2
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
[ -n "${PRIOR_CONTEXTS_FILE-}" ] || export PRIOR_CONTEXTS
jq length <<< "${PRIOR_CONTEXTS:-[]}"
printf '%s' "$PRIOR_CONTEXTS" | jq -c --argjson replies '[]' '. as $prior | $replies'
EOF2
if ! out=$(check_scripts "$D"); then
  fail "the check failed a good script: $out"
fi

finish

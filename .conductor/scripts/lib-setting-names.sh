#!/usr/bin/env bash
# The settings of .conductor/pipeline.toml and .conductor/verify.toml that have a new name
# (#4605), and the one place the base's scripts read a renamed key from a file's text. Source it:
#   source "$(lib_path lib-setting-names.sh)"
#
# An old name means what its new name means and keeps working. A file with both is an error that
# names both. The scripts read verify.toml through `conductor pipeline verify-config`, whose parser
# knows every rename (conductor-verify's pipeline::setting_names, the Rust table). This table holds
# only the keys a script reads from the text itself. Part 2 of #4499's rename, [flaky] budget_secs
# to budget (#4606), is read only through conductor, so it has no row here.
#
# setting_value TEXT TABLE NEW_KEY
#   Reads the bare `KEY = VALUE` line of NEW_KEY, or of its old name, in the [TABLE] table of the
#   TOML TEXT (the root table when TABLE is empty). The value is the rest of the line, with a
#   trailing comment and blanks taken off; the first line of a key counts. Sets SETTING_VALUE and
#   SETTING_KEY_USED (the name the file used) and returns 0. Returns 1, with both empty, when
#   neither name is there. Returns 2 when both are, with SETTING_ERROR naming both.

# file<TAB>table<TAB>old name<TAB>new name, one renamed setting a script reads per line.
_SETTING_RENAMES="pipeline.toml	ci	pr_checks	runs_on_prs"

setting_value() {
  local text="$1" table="$2" new="$3" old="" t o n found label=""
  SETTING_VALUE=""
  SETTING_KEY_USED=""
  SETTING_ERROR=""
  while IFS=$'\t' read -r _ t o n; do
    if [ "${t}" = "${table}" ] && [ "${n}" = "${new}" ]; then old="${o}"; fi
  done <<< "${_SETTING_RENAMES}"
  # Prints `both`, or `KEY=VALUE` for the one name the table has, or nothing.
  found=$(awk -v table="${table}" -v new="${new}" -v old="${old}" '
    BEGIN { in_t = (table == "") }
    { line = $0; sub(/\r$/, "", line); sub(/^[ \t]+/, "", line) }
    line ~ /^\[/ {
      h = line; sub(/[ \t]*(#.*)?$/, "", h)
      name = h; sub(/^\[[ \t]*/, "", name); sub(/[ \t]*\]$/, "", name)
      in_t = (h !~ /^\[\[/ && h ~ /\]$/ && name == table)
      next
    }
    !in_t { next }
    {
      for (i = 1; i <= 2; i++) {
        k = (i == 1) ? new : old
        if (k == "" || line !~ ("^" k "[ \t]*=")) continue
        v = line; sub(/^[^=]*=[ \t]*/, "", v); sub(/[ \t]*(#.*)?$/, "", v)
        if (!(k in seen)) seen[k] = "=" v
      }
    }
    END {
      if ((new in seen) && old != "" && (old in seen)) print "both"
      else if (new in seen) print new seen[new]
      else if (old != "" && (old in seen)) print old seen[old]
    }' <<< "${text}") || return 1
  [ -n "${table}" ] && label="[${table}] "
  case "${found}" in
    "") return 1 ;;
    both)
      SETTING_ERROR="\`${label}${old}\` and \`${label}${new}\` are the same setting, under its old and its new name; keep only \`${label}${new}\`"
      return 2 ;;
    *)
      SETTING_KEY_USED="${found%%=*}"
      SETTING_VALUE="${found#*=}"
      return 0 ;;
  esac
}

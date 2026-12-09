#!/usr/bin/env bash
# lib-verify-config.sh — per-repo configuration for verify.sh, validate-workflows.sh,
# smoke-workflows.sh, analyze-lint.sh, fmt-fix.sh, precheck-tests.sh,
# detect-workflow-changes.sh (#3569) and detect-file-types.sh (#3628).
# Source it; it defines functions and VC_* variables and runs nothing.
#
# The config file is `.conductor/verify.toml` (relative to the current directory, the
# repo or worktree root; VERIFY_CONFIG overrides the path, for tests). Without a file
# every default applies. Top-level `.conductor/*` files are per-repo configuration, so
# the file is never part of the pipeline base.
#
#   conductor = "cargo run -q --bin conductor --"   # command that runs conductor,
#                                                   # word-split, no shell. Default: conductor
#   crates = ["core", "cli"]       # crates verify and analyze-lint check. Default: every
#                                  # workspace member from `cargo metadata --no-deps`
#   clippy_args = ["--all-features"] # extra cargo args for every clippy run in verify and
#                                  # analyze-lint, inserted before the `--` that starts the
#                                  # lint flags (an element `--` is an error). Clippy only:
#                                  # [features] is what reaches nextest. Default: none
#   templates = "path/to/templates" # setting it adds --templates to validation, which checks
#                                  # the templates embedded in the conductor binary (the flag
#                                  # takes no path), and a change under this directory counts
#                                  # as a pipeline change (validate and smokes). Default: none
#
#   [prebuild]                     # analyze-lint runs `command` (bash -c, from the repo
#   command = "..."                # root) when `creates` is missing; `crates` are skipped by
#   creates = "path"               # its clippy while it is still missing afterwards.
#   requires_tool = "bun"          # optional: skip the pre-build when the tool isn't on PATH
#   crates = ["web"]
#
#   [features]                     # extra cargo features per crate for nextest
#   core = ["test-helpers"]
#
#   [smoke_inputs]                 # extra --input k=v per workflow for the dry-run smokes
#   analyze-ux = ["repo=my-repo"]
#
#   [path_crates]                  # a change under a path outside any crate runs these crates'
#   ".conductor/" = ["core", "cli"] # checks, as a change inside them would (#3607). The key is a
#                                  # quoted repo-relative path (a directory, or one file); it
#                                  # matches that path or anything under it. Each crate must be
#                                  # a checked crate (see `crates`)
#
#   [commands]                     # present (even empty) = command mode (#3625): verify,
#   build = "make"                 # analyze-lint and fmt-fix run these instead of cargo and
#   test = ["make test"]           # the repo needs no Cargo.toml. Each runs with bash -c from
#   lint = ["swiftlint || true"]   # the repo root. build (string) runs first in verify, a
#   fix = ["swiftformat ."]        # failure skips test; test and lint (arrays) are verify's
#                                  # checks, lint also analyze-lint's; fix (array) is what
#                                  # fmt-fix runs. Every key is optional. crates, clippy_args,
#                                  # [prebuild], [features] and [path_crates] are cargo-only:
#                                  # combining one with [commands] is an error
#   [review]                       # detect-file-types.sh only (#3628)
#   code_extensions = ["swift"]    # extensions without the dot that count as code; replaces
#                                  # the default rs ts tsx js css. An empty array: none
#   code_names = ["Package.resolved"] # exact base names that count as code; replaces the
#                                  # default Cargo.toml Cargo.lock. An empty array: none
#   detect_diff = "full"           # "full": decide from the PR's full diff even on an
#                                  # incremental review. Default "scope"
#   code = "all-except"            # deny-list mode (#3664): every changed file is code
#                                  # unless not_code_* excludes it. Default "listed" (the
#                                  # allow-list above); code_extensions and code_names
#                                  # can't be combined with "all-except"
#   not_code_extensions = ["md"]   # all-except only: extensions without the dot that are
#                                  # not code
#   not_code_globs = ["docs/**"]   # all-except only: bash [[ == ]] patterns on the
#                                  # repo-relative path (`*` also matches `/`) that are not
#                                  # code; not empty, not absolute
#   include_conductor = true       # classify .conductor/ files like any others, in either
#                                  # mode (a bare TOML bool). Default false: only *.sh there
#
# The file is a strict TOML subset, parsed with awk (bash 3.2 and macOS awk safe, no
# python): `#` comments, blank lines, `key = "string"` (basic strings with \" and \\
# escapes, or 'literal' strings), `key = true|false` (include_conductor only),
# `key = ["a", "b"]` (an array of strings, on one line or
# across lines with one or more elements per line, `#` comments and a trailing comma
# allowed), and the tables above. Strings stay on one line. Table keys may be bare
# ([A-Za-z0-9_-]) or quoted. Anything else (an unknown key or table, a nested array or
# inline table, an unquoted value, a duplicate key, an unclosed array) is an error naming
# the file and line (an unclosed array names the line it opens on): vc_load returns 1 with VC_ERROR set, and each script
# reports it as a failure instead of silently using a default.
#
# After vc_load:
#   VC_CONFIG_FILE        the file read, empty when there is none
#   VC_CONDUCTOR          array, the conductor command
#   VC_CLIPPY_ARGS        array, the clippy_args; expand it as
#                         ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"} (bash 3.2 with set -u)
#   VC_TEMPLATES          the templates directory without a trailing slash, may be empty
#   VC_PREBUILD_COMMAND, VC_PREBUILD_CREATES, VC_PREBUILD_TOOL, VC_PREBUILD_CRATES (newline list)
#   VC_FEATURES           lines `crate<TAB>feature`; vc_features CRATE prints `--features a,b`
#   VC_SMOKE_INPUTS       lines `workflow<TAB>k=v`; vc_smoke_inputs WORKFLOW prints the k=v lines
#   VC_PATH_CRATES        lines `path<TAB>crate` (path without a trailing slash);
#                         vc_path_crates_of PATH prints the crates mapped to PATH
#   VC_REVIEW_CODE_EXTENSIONS, VC_REVIEW_CODE_NAMES  newline lists; each has a _SET flag
#                         (1 when the key is present, an empty array included)
#   VC_REVIEW_DETECT_DIFF `full` or `scope` (the default)
#   VC_REVIEW_CODE_MODE   `listed` (the default) or `all-except`
#   VC_REVIEW_NOT_CODE_EXTENSIONS, VC_REVIEW_NOT_CODE_GLOBS  newline lists (all-except only)
#   VC_REVIEW_INCLUDE_CONDUCTOR  1 when include_conductor = true, else 0
#   VC_COMMAND_MODE       1 when [commands] is present, else 0; vc_command_mode tests it
#   VC_CMD_BUILD          the build command, may be empty
#   VC_CMD_TEST, VC_CMD_LINT, VC_CMD_FIX  newline lists of commands; vc_cmd_checks KIND
#                         prints `label<TAB>command` lines with unique check labels
# vc_resolve_crates (verify.sh and analyze-lint.sh only, it runs cargo; a no-op setting
# VC_CRATES empty in command mode) then sets
#   VC_CRATES             lines `name<TAB>dir` (dir relative to the repo root, `.` for a
#                         root package), in `crates` order or cargo's order
# vc_crate_of PATH prints the crate a changed file belongs to (longest dir prefix).

_VC_US=$'\037'
_VC_TAB=$'\t'

# _vc_parse FILE — print one record per value, fields separated by US:
#   V US table US key US element     (an empty array prints `E US table US key`)
#   T US table                       (a table header, before its keys)
#   ERR US line US message           (and stop)
# table is `top`, `prebuild`, `features`, `smoke_inputs`, `path_crates`, `review` or `commands`.
_vc_parse() {
  awk '
    function err(msg) { err_at(NR, msg) }
    function err_at(ln, msg) { printf "ERR\037%d\037%s\n", ln, msg; bad = 1 }
    function trim(s) { sub(/^[ \t]+/, "", s); sub(/[ \t\r]+$/, "", s); return s }
    # pstr(s): parse a quoted string at the start of s into PS_VAL, the rest into PS_REST.
    function pstr(s,   q, i, c, out, n) {
      q = substr(s, 1, 1)
      if (q != "\"" && q != "\047") return 0
      out = ""; n = length(s)
      for (i = 2; i <= n; i++) {
        c = substr(s, i, 1)
        if (c == q) { PS_VAL = out; PS_REST = substr(s, i + 1); return 1 }
        if (q == "\"" && c == "\\") {
          i++; c = substr(s, i, 1)
          if (c == "\"" || c == "\\") { out = out c; continue }
          return 0
        }
        out = out c
      }
      return 0
    }
    function blank_or_comment(s) { s = trim(s); return (s == "" || substr(s, 1, 1) == "#") }
    function kind(tbl, key) {
      if (tbl == "top") {
        if (key == "conductor" || key == "templates") return "string"
        if (key == "crates" || key == "clippy_args") return "array"
        return ""
      }
      if (tbl == "prebuild") {
        if (key == "command" || key == "creates" || key == "requires_tool") return "string"
        if (key == "crates") return "array"
        return ""
      }
      if (tbl == "review") {
        if (key == "detect_diff" || key == "code") return "string"
        if (key == "code_extensions" || key == "code_names" || key == "not_code_extensions" || key == "not_code_globs") return "array"
        if (key == "include_conductor") return "bool"
        return ""
      }
      if (tbl == "commands") {
        if (key == "build") return "string"
        if (key == "test" || key == "lint" || key == "fix") return "array"
        return ""
      }
      return "array"   # features, smoke_inputs and path_crates: any key, array of strings
    }
    # arr_scan(s): read array elements from s, the text after `[` or a continuation line
    # of an open array. Returns 1 when `]` closes the array (the text after it in ARR_REST),
    # 0 when the line ends (or a # comment starts) with the array still open, -1 on an
    # error. arr_need_sep is 1 after an element until its comma.
    function arr_scan(s,   c) {
      while (1) {
        s = trim(s)
        c = substr(s, 1, 1)
        if (s == "" || c == "#") return 0
        if (c == "]") { ARR_REST = substr(s, 2); return 1 }
        if (c == ",") {
          if (!arr_need_sep) { err("expected a quoted string before `,` in the array"); return -1 }
          arr_need_sep = 0; s = substr(s, 2); continue
        }
        if (c == "[") { err("nested arrays are not supported"); return -1 }
        if (c == "{") { err("inline tables are not supported"); return -1 }
        if (arr_need_sep) { err("expected , or ] in the array"); return -1 }
        if (c == "\"" || c == "\047") {
          if (!pstr(s)) { err("unterminated or unsupported string (only \\\" and \\\\ escapes)"); return -1 }
        } else { err("array elements must be quoted strings"); return -1 }
        elem[++nelem] = PS_VAL; elem_line[nelem] = NR; arr_need_sep = 1
        s = PS_REST
      }
    }
    # emit(): check the value of table/key (elem[1..nelem]) and print its records. An
    # error names the line of the element at fault. Returns 0 on an error.
    function emit(   i, v) {
      for (i = 1; i <= nelem; i++) {
        v = elem[i]
        if (index(v, "\t") || index(v, "\037")) { err_at(elem_line[i], "a value contains a tab or control character"); return 0 }
        if (table == "top" && key == "clippy_args" && v == "--") { err_at(elem_line[i], "clippy_args takes cargo flags; lint flags after `--` are not supported"); return 0 }
        if (table == "smoke_inputs" && v !~ /^[^=]+=/) { err_at(elem_line[i], "smoke_inputs entries must be k=v, got `" v "`"); return 0 }
        if (table == "path_crates" && v !~ /^[A-Za-z0-9_-]+$/) { err_at(elem_line[i], "path_crates entries are crate names (letters, digits, _ and - only), got `" v "`"); return 0 }
        if (table == "review" && (key == "code_extensions" || key == "not_code_extensions") && v !~ /^[A-Za-z0-9_+-]+(\.[A-Za-z0-9_+-]+)*$/) { err_at(elem_line[i], key " entries are extensions without the dot (letters, digits and _ + - .), got `" v "`"); return 0 }
        if (table == "review" && key == "code_names" && (v == "" || v ~ /[\/*?[]/)) { err_at(elem_line[i], "code_names entries are file names without a directory or glob characters, got `" v "`"); return 0 }
        if (table == "review" && key == "not_code_globs" && (v == "" || substr(v, 1, 1) == "/")) { err_at(elem_line[i], "not_code_globs entries are patterns on the repo-relative path, not empty or absolute, got `" v "`"); return 0 }
        if (table == "review" && key == "code" && v != "listed" && v != "all-except") { err_at(elem_line[i], "code must be \"listed\" or \"all-except\", got `" v "`"); return 0 }
        if (table == "review" && key == "detect_diff" && v != "full" && v != "scope") { err_at(elem_line[i], "detect_diff must be \"full\" or \"scope\", got `" v "`"); return 0 }
        if (table == "features" && v !~ /^[A-Za-z0-9_\/:.-]+$/) { err_at(elem_line[i], "feature names may use letters, digits and _ / : . - only, got `" v "`"); return 0 }
        if (table == "commands" && trim(v) == "") { err_at(elem_line[i], "[commands] `" key "` must not hold an empty command"); return 0 }
      }
      if (table == "path_crates" && (key == "" || key == "/" || substr(key, 1, 1) == "/")) { err_at(key_line, "path_crates keys are paths relative to the repo root, not empty or absolute"); return 0 }
      if (nelem == 0) printf "E\037%s\037%s\n", table, key
      for (i = 1; i <= nelem; i++) printf "V\037%s\037%s\037%s\n", table, key, elem[i]
      return 1
    }
    BEGIN { table = "top"; in_arr = 0 }
    {
      if (bad) next
      line = $0; sub(/\r$/, "", line)
      # A continuation line of an open array comes before the comment skip and the table
      # header check: a `]` line closes the array, a `[` line is a nested array.
      if (in_arr) {
        r = arr_scan(line)
        if (r <= 0) next
        in_arr = 0
        if (!blank_or_comment(ARR_REST)) { err("unexpected text after the array"); next }
        emit()
        next
      }
      sub(/^[ \t]+/, "", line)
      if (line == "" || substr(line, 1, 1) == "#") next
      if (substr(line, 1, 1) == "[") {
        if (line !~ /^\[[A-Za-z_]+\][ \t]*(#.*)?$/) { err("malformed table header (arrays of tables and dotted tables are not supported)"); next }
        t = line; sub(/^\[/, "", t); sub(/\].*$/, "", t)
        if (t != "prebuild" && t != "features" && t != "smoke_inputs" && t != "path_crates" && t != "review" && t != "commands") { err("unknown table [" t "]"); next }
        if (t in seen_table) { err("duplicate table [" t "]"); next }
        seen_table[t] = 1; table = t
        printf "T\037%s\n", t
        next
      }
      if (pstr(line)) { key = PS_VAL; rest = PS_REST }
      else if (match(line, /^[A-Za-z0-9_-]+/)) { key = substr(line, 1, RLENGTH); rest = substr(line, RLENGTH + 1) }
      else { err("expected a key (dotted keys are not supported; quote keys with other characters)"); next }
      if (rest ~ /^\./) { err("dotted keys are not supported (use a [table] instead)"); next }
      if (rest !~ /^[ \t]*=/) { err("expected `=` after the key `" key "`"); next }
      sub(/^[ \t]*=[ \t]*/, "", rest)
      k = kind(table, key)
      if (k == "") { err("unknown key `" key "`" (table == "top" ? "" : " in [" table "]")); next }
      if ((table SUBSEP key) in seen) { err("duplicate key `" key "`"); next }
      seen[table SUBSEP key] = 1
      key_line = NR
      nelem = 0
      first = substr(rest, 1, 1)
      if (k == "bool") {
        if (rest !~ /^(true|false)[ \t]*(#.*)?$/) { err("`" key "` must be true or false (unquoted)"); next }
        elem[++nelem] = (substr(rest, 1, 4) == "true" ? "true" : "false"); elem_line[nelem] = NR
      } else if (first == "\"" || first == "\047") {
        if (k != "string") { err("`" key "` must be an array of strings, like [\"a\", \"b\"]"); next }
        if (!pstr(rest)) { err("unterminated or unsupported string (only \\\" and \\\\ escapes)"); next }
        if (!blank_or_comment(PS_REST)) { err("unexpected text after the string"); next }
        elem[++nelem] = PS_VAL; elem_line[nelem] = NR
      } else if (first == "[") {
        if (k != "array") { err("`" key "` must be a string"); next }
        arr_need_sep = 0; arr_line = NR
        r = arr_scan(substr(rest, 2))
        if (r < 0) next
        if (r == 0) { in_arr = 1; next }
        if (!blank_or_comment(ARR_REST)) { err("unexpected text after the array"); next }
      } else {
        err("the value of `" key "` must be a quoted string or an array of quoted strings")
        next
      }
      emit()
    }
    END { if (in_arr && !bad) err_at(arr_line, "unterminated array: missing ]") }
  ' "$1"
}

# vc_load — read the config into the VC_* variables. Returns 1 with VC_ERROR set on a
# parse or validation error (the variables are then unusable). Runs no cargo.
vc_load() {
  VC_ERROR=""
  VC_CONFIG_FILE=""
  VC_CONDUCTOR=(conductor)
  VC_TEMPLATES=""
  VC_CLIPPY_ARGS=()
  VC_PREBUILD_COMMAND=""
  VC_PREBUILD_CREATES=""
  VC_PREBUILD_TOOL=""
  VC_PREBUILD_CRATES=""
  VC_FEATURES=""
  VC_SMOKE_INPUTS=""
  VC_PATH_CRATES=""
  VC_REVIEW_CODE_EXTENSIONS=""
  VC_REVIEW_CODE_EXTENSIONS_SET=0
  VC_REVIEW_CODE_NAMES=""
  VC_REVIEW_CODE_NAMES_SET=0
  VC_REVIEW_DETECT_DIFF="scope"
  VC_REVIEW_CODE_MODE="listed"
  VC_REVIEW_NOT_CODE_EXTENSIONS=""
  VC_REVIEW_NOT_CODE_GLOBS=""
  VC_REVIEW_INCLUDE_CONDUCTOR=0
  VC_CRATES=""
  VC_COMMAND_MODE=0
  VC_CMD_BUILD=""
  VC_CMD_TEST=""
  VC_CMD_LINT=""
  VC_CMD_FIX=""
  _VC_CFG_CRATES=""
  _VC_CFG_CRATES_SET=0

  local file="${VERIFY_CONFIG:-.conductor/verify.toml}"
  [ -f "${file}" ] || return 0
  VC_CONFIG_FILE="${file}"

  local parsed rec kind a b c d nl=$'\n' have_prebuild=0 conductor_str="" cargo_only="" not_code_key=""
  if ! parsed=$(_vc_parse "${file}" 2>&1); then
    VC_ERROR="${file}: could not read the file: ${parsed}"
    return 1
  fi
  while IFS="${_VC_US}" read -r kind a b c d; do
    [ -n "${kind}" ] || continue
    case "${kind}" in
      ERR)
        VC_ERROR="${file}:${a}: ${b}"
        return 1
        ;;
      T)
        # a table header; [commands] selects command mode even with no keys
        case "${a}" in
          commands) VC_COMMAND_MODE=1 ;;
          prebuild|features|path_crates) [ -n "${cargo_only}" ] || cargo_only="[${a}]" ;;
        esac
        ;;
      E|V)
        # E: an empty array (the key is set, with no elements); V: a = table, b = key, c = element
        case "${a}:${b}" in
          top:crates|top:clippy_args) [ -n "${cargo_only}" ] || cargo_only="${b}" ;;
        esac
        if [ "${kind}" = E ]; then
          [ "${a}:${b}" = "top:crates" ] && _VC_CFG_CRATES_SET=1
          [ "${a}" = "prebuild" ] && have_prebuild=1
          [ "${a}:${b}" = "review:code_extensions" ] && VC_REVIEW_CODE_EXTENSIONS_SET=1
          [ "${a}:${b}" = "review:code_names" ] && VC_REVIEW_CODE_NAMES_SET=1
          case "${a}:${b}" in
            review:not_code_extensions|review:not_code_globs) [ -n "${not_code_key}" ] || not_code_key="${b}" ;;
          esac
          continue
        fi
        case "${a}:${b}" in
          top:conductor) conductor_str="${c}" ;;
          top:templates) VC_TEMPLATES="${c}" ;;
          top:clippy_args) VC_CLIPPY_ARGS+=("${c}") ;;
          top:crates) _VC_CFG_CRATES_SET=1; _VC_CFG_CRATES="${_VC_CFG_CRATES:+${_VC_CFG_CRATES}${nl}}${c}" ;;
          prebuild:command) have_prebuild=1; VC_PREBUILD_COMMAND="${c}" ;;
          prebuild:creates) have_prebuild=1; VC_PREBUILD_CREATES="${c}" ;;
          prebuild:requires_tool) have_prebuild=1; VC_PREBUILD_TOOL="${c}" ;;
          prebuild:crates) have_prebuild=1; VC_PREBUILD_CRATES="${VC_PREBUILD_CRATES:+${VC_PREBUILD_CRATES}${nl}}${c}" ;;
          features:*) VC_FEATURES="${VC_FEATURES:+${VC_FEATURES}${nl}}${b}${_VC_TAB}${c}" ;;
          smoke_inputs:*) VC_SMOKE_INPUTS="${VC_SMOKE_INPUTS:+${VC_SMOKE_INPUTS}${nl}}${b}${_VC_TAB}${c}" ;;
          review:code_extensions) VC_REVIEW_CODE_EXTENSIONS_SET=1; VC_REVIEW_CODE_EXTENSIONS="${VC_REVIEW_CODE_EXTENSIONS:+${VC_REVIEW_CODE_EXTENSIONS}${nl}}${c}" ;;
          review:code_names) VC_REVIEW_CODE_NAMES_SET=1; VC_REVIEW_CODE_NAMES="${VC_REVIEW_CODE_NAMES:+${VC_REVIEW_CODE_NAMES}${nl}}${c}" ;;
          review:detect_diff) VC_REVIEW_DETECT_DIFF="${c}" ;;
          review:code) VC_REVIEW_CODE_MODE="${c}" ;;
          review:not_code_extensions) [ -n "${not_code_key}" ] || not_code_key="${b}"; VC_REVIEW_NOT_CODE_EXTENSIONS="${VC_REVIEW_NOT_CODE_EXTENSIONS:+${VC_REVIEW_NOT_CODE_EXTENSIONS}${nl}}${c}" ;;
          review:not_code_globs) [ -n "${not_code_key}" ] || not_code_key="${b}"; VC_REVIEW_NOT_CODE_GLOBS="${VC_REVIEW_NOT_CODE_GLOBS:+${VC_REVIEW_NOT_CODE_GLOBS}${nl}}${c}" ;;
          review:include_conductor) if [ "${c}" = true ]; then VC_REVIEW_INCLUDE_CONDUCTOR=1; fi ;;
          path_crates:*) VC_PATH_CRATES="${VC_PATH_CRATES:+${VC_PATH_CRATES}${nl}}${b%/}${_VC_TAB}${c}" ;;
          commands:build) VC_CMD_BUILD="${c}" ;;
          commands:test) VC_CMD_TEST="${VC_CMD_TEST:+${VC_CMD_TEST}${nl}}${c}" ;;
          commands:lint) VC_CMD_LINT="${VC_CMD_LINT:+${VC_CMD_LINT}${nl}}${c}" ;;
          commands:fix) VC_CMD_FIX="${VC_CMD_FIX:+${VC_CMD_FIX}${nl}}${c}" ;;
        esac
        ;;
    esac
  done <<< "${parsed}"

  if [ -n "${conductor_str}" ]; then
    read -ra VC_CONDUCTOR <<< "${conductor_str}"
  elif grep -qE '^[[:space:]]*conductor[[:space:]]*=' "${file}"; then
    VC_ERROR="${file}: conductor must not be empty"
    return 1
  fi
  VC_TEMPLATES="${VC_TEMPLATES%/}"
  if [ "${VC_COMMAND_MODE}" -eq 1 ] && [ -n "${cargo_only}" ]; then
    VC_ERROR="${file}: [commands] replaces cargo; remove \`${cargo_only}\`"
    return 1
  fi
  # [review] modes (#3664): the deny lists need deny-list mode, and the allow-list keys
  # can't be combined with it.
  if [ -n "${not_code_key}" ] && [ "${VC_REVIEW_CODE_MODE}" != all-except ]; then
    VC_ERROR="${file}: [review] \`${not_code_key}\` needs code = \"all-except\""
    return 1
  fi
  if [ "${VC_REVIEW_CODE_MODE}" = all-except ]; then
    local allow_key=""
    [ "${VC_REVIEW_CODE_NAMES_SET}" -eq 1 ] && allow_key="code_names"
    [ "${VC_REVIEW_CODE_EXTENSIONS_SET}" -eq 1 ] && allow_key="code_extensions"
    if [ -n "${allow_key}" ]; then
      VC_ERROR="${file}: [review] \`${allow_key}\` is the allow-list; it can't be combined with code = \"all-except\""
      return 1
    fi
  fi
  if [ "${have_prebuild}" -eq 1 ] && { [ -z "${VC_PREBUILD_COMMAND}" ] || [ -z "${VC_PREBUILD_CREATES}" ]; }; then
    VC_ERROR="${file}: [prebuild] needs both command and creates"
    return 1
  fi
  return 0
}

# vc_resolve_crates — set VC_CRATES (`name<TAB>dir` lines) from `cargo metadata --no-deps`
# (the workspace members and their directories), filtered and ordered by `crates` when
# configured. Returns 1 with VC_ERROR set when a configured crate is not a member, or
# when cargo metadata fails and no `crates` list is configured (verify must fail closed,
# not skip every crate). With a `crates` list and a failing cargo metadata, each crate's
# dir is its name, with a warning. Call after a successful vc_load.
vc_resolve_crates() {
  VC_CRATES=""
  # Command mode (#3625): no cargo, no crates.
  [ "${VC_COMMAND_MODE:-0}" -ne 1 ] || return 0
  local meta members="" metadata_ok=1 nl=$'\n' name dir line found errf err=""
  errf=$(mktemp "${TMPDIR:-/tmp}/vc-meta-err.XXXXXX") || errf=/dev/null
  # stdout only goes to jq: cargo warnings on stderr must not corrupt the JSON.
  if ! meta=$(cargo metadata --no-deps --format-version 1 2>"${errf}"); then
    metadata_ok=0
    err="$(cat "${errf}" 2>/dev/null)"
    meta="${err:-${meta}}"
  elif ! members=$(printf '%s' "${meta}" | jq -r '
      .workspace_root as $r
      | .packages[]
      | (.manifest_path | sub("/Cargo\\.toml$"; "")) as $d
      | [.name, (if $d == $r then "." else ($d | ltrimstr($r + "/")) end)]
      | join("\t")' 2>&1); then
    metadata_ok=0
    meta="${members}"
  fi
  [ "${errf}" = /dev/null ] || rm -f "${errf}"

  if [ "${_VC_CFG_CRATES_SET}" -eq 1 ]; then
    while IFS= read -r name; do
      [ -n "${name}" ] || continue
      if [ "${metadata_ok}" -eq 1 ]; then
        found=""
        while IFS= read -r line; do
          [ "${line%%${_VC_TAB}*}" = "${name}" ] && found="${line}"
        done <<< "${members}"
        if [ -z "${found}" ]; then
          VC_ERROR="${VC_CONFIG_FILE}: crate \`${name}\` is not a workspace member (cargo metadata lists: $(printf '%s' "${members}" | cut -f1 | paste -sd' ' -))"
          VC_CRATES=""
          return 1
        fi
        VC_CRATES="${VC_CRATES:+${VC_CRATES}${nl}}${found}"
      else
        VC_CRATES="${VC_CRATES:+${VC_CRATES}${nl}}${name}${_VC_TAB}${name}"
      fi
    done <<< "${_VC_CFG_CRATES}"
    if [ "${metadata_ok}" -eq 0 ]; then
      echo "WARNING: cargo metadata failed; assuming each configured crate's directory is its name (a crate whose directory differs from its name will not match its changed files): $(printf '%s' "${meta}" | tail -n 3)" >&2
    fi
    _vc_check_path_crates || return 1
    return 0
  fi

  if [ "${metadata_ok}" -eq 0 ]; then
    VC_ERROR="cargo metadata failed, so the workspace crates are unknown (set \`crates\` in .conductor/verify.toml to skip it): $(printf '%s' "${meta}" | tail -n 5)"
    return 1
  fi
  VC_CRATES="${members}"
  _vc_check_path_crates || return 1
  return 0
}

# _vc_check_path_crates — fail (VC_ERROR set, VC_CRATES cleared) when a [path_crates] crate
# is not one of the resolved, checked crates: a non-member, or a member `crates` leaves out.
_vc_check_path_crates() {
  local path crate names
  [ -n "${VC_PATH_CRATES}" ] || return 0
  names=$(vc_crate_names)
  while IFS="${_VC_TAB}" read -r path crate; do
    [ -n "${path}" ] || continue
    if ! grep -qxF -- "${crate}" <<< "${names}"; then
      VC_ERROR="${VC_CONFIG_FILE}: [path_crates] \"${path}\" lists \`${crate}\`, which is not a checked crate (checked: $(printf '%s' "${names}" | paste -sd' ' -))"
      VC_CRATES=""
      return 1
    fi
  done <<< "${VC_PATH_CRATES}"
  return 0
}

# vc_command_mode — succeeds when the config has a [commands] table (#3625).
vc_command_mode() {
  [ "${VC_COMMAND_MODE:-0}" -eq 1 ]
}

# vc_cmd_label KIND CMD — the check name `KIND: CMD`, CMD cut to 60 characters with `…`.
vc_cmd_label() {
  local cmd="$2"
  [ "${#cmd}" -le 60 ] || cmd="${cmd:0:59}…"
  printf '%s: %s' "$1" "${cmd}"
}

# vc_cmd_checks KIND — for KIND test, lint or fix, print one `label<TAB>command` line per
# configured command, in order. A label that repeats an earlier one (two commands that
# cut to the same 60 characters) gets ` (2)`, ` (3)`… so every label is unique.
vc_cmd_checks() {
  local list cmd base label n used=""
  case "$1" in
    test) list="${VC_CMD_TEST}" ;;
    lint) list="${VC_CMD_LINT}" ;;
    fix) list="${VC_CMD_FIX}" ;;
    *) return 1 ;;
  esac
  [ -n "${list}" ] || return 0
  while IFS= read -r cmd; do
    [ -n "${cmd}" ] || continue
    base=$(vc_cmd_label "$1" "${cmd}")
    label="${base}"
    n=2
    while grep -qxF -- "${label}" <<< "${used}"; do
      label="${base} (${n})"
      n=$((n + 1))
    done
    used="${used}
${label}"
    printf '%s\t%s\n' "${label}" "${cmd}"
  done <<< "${list}"
}

# vc_templates_regex — VC_TEMPLATES escaped for use as a regex prefix (empty when unset).
vc_templates_regex() {
  [ -n "${VC_TEMPLATES}" ] || return 0
  printf '%s' "${VC_TEMPLATES}" | sed 's/[][\\.^$*+?(){}|]/\\&/g'
}

# vc_crate_names — the crate names of VC_CRATES, one per line.
vc_crate_names() {
  printf '%s\n' "${VC_CRATES}" | cut -f1 | sed '/^$/d'
}

# vc_crate_of PATH — print the crate PATH (relative to the repo root) belongs to: the
# one whose dir is the longest prefix of PATH (`.` matches everything). Prints nothing
# when no crate contains it.
vc_crate_of() {
  local path="$1" best="" bestlen=-1 name dir len
  while IFS="${_VC_TAB}" read -r name dir; do
    [ -n "${name}" ] || continue
    if [ "${dir}" = "." ]; then
      len=0
    else
      case "${path}" in
        "${dir}"/*) len=${#dir} ;;
        *) continue ;;
      esac
    fi
    if [ "${len}" -gt "${bestlen}" ]; then
      best="${name}"
      bestlen="${len}"
    fi
  done <<< "${VC_CRATES}"
  printf '%s' "${best}"
}

# vc_path_crates_of PATH — print, one per line, the crates mapped by every [path_crates]
# key that equals PATH or is a directory prefix of it (`.conductor` matches
# `.conductor/x`, not `.conductorx/x`).
vc_path_crates_of() {
  local path="$1" key crate
  [ -n "${VC_PATH_CRATES}" ] || return 0
  while IFS="${_VC_TAB}" read -r key crate; do
    [ -n "${key}" ] || continue
    case "${path}" in
      "${key}"|"${key}"/*) printf '%s\n' "${crate}" ;;
    esac
  done <<< "${VC_PATH_CRATES}"
}

# vc_features CRATE — print `--features a,b` for the crate, or nothing.
vc_features() {
  local list
  list=$(printf '%s\n' "${VC_FEATURES}" | awk -F'\t' -v c="$1" '$1 == c { printf "%s%s", (n++ ? "," : ""), $2 }')
  [ -z "${list}" ] || printf '%s' "--features ${list}"
}

# vc_smoke_inputs WORKFLOW — print the configured `k=v` inputs for the workflow, one per line.
vc_smoke_inputs() {
  printf '%s\n' "${VC_SMOKE_INPUTS}" | awk -F'\t' -v w="$1" '$1 == w { print $2 }'
}

# vc_prebuild_missing CRATE — succeeds when CRATE depends on the pre-build and its
# `creates` path is still missing.
vc_prebuild_missing() {
  [ -n "${VC_PREBUILD_CREATES}" ] || return 1
  grep -qxF -- "$1" <<< "${VC_PREBUILD_CRATES}" || return 1
  [ ! -e "${VC_PREBUILD_CREATES}" ]
}

# vc_run_prebuild — run the pre-build when one is configured, its `creates` path is
# missing and its `requires_tool` (if any) is on PATH. Never fails the caller: a failed
# pre-build shows up as the crates that need it being skipped.
vc_run_prebuild() {
  [ -n "${VC_PREBUILD_COMMAND}" ] || return 0
  [ ! -e "${VC_PREBUILD_CREATES}" ] || return 0
  if [ -n "${VC_PREBUILD_TOOL}" ] && ! command -v "${VC_PREBUILD_TOOL}" > /dev/null 2>&1; then
    return 0
  fi
  bash -c "${VC_PREBUILD_COMMAND}" 2>&1 || true
  return 0
}

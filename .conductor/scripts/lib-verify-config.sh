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
# The keys below have their current names. An old name (#4605: `after_review`, `[review] code`,
# `[review] detect_diff`) still works; the table of old names is "Old setting names" in
# pipeline/README.md, and conductor's parser reads them.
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
#   checks_after_review = "quick"  # conductor 0.44.0+ (#4367; the name needs 0.49.0+, older
#                                  # ones read `after_review`): after a review fix run only the
#                                  # build, lint and the tests near it, and after a base merge
#                                  # only the build; CI runs the rest. Needs CI on the repo's
#                                  # PRs with `ran: <check>` steps, else the file is refused.
#                                  # Default "full": the full verify each time. Top-level, in
#                                  # either mode; with [commands] a review fix still gets the
#                                  # full verify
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
#   [path_tests]                   # conductor 0.39.0+ (#4204): a change under a path runs only
#   ".conductor/" = { core = "test(x)" } # these nextest filters (-E, --no-tests=fail) for a crate
#                                  # nothing else selects, and no clippy on it. A crate's own
#                                  # files, Cargo.toml/lock or [path_crates] still run it whole.
#                                  # Read only by `conductor pipeline verify`, never exported to
#                                  # VC_*. A key may not also be a [path_crates] key
#
#   [commands]                     # present (even empty) = command mode (#3625): verify,
#   build = "make"                 # analyze-lint and fmt-fix run these instead of cargo and
#   test = ["make test"]           # the repo needs no Cargo.toml. Each runs with bash -c from
#   lint = ["swiftlint || true"]   # the repo root. build (string) runs first in verify, a
#   fix = ["swiftformat ."]        # failure skips test; test and lint (arrays) are verify's
#                                  # checks, lint also analyze-lint's; fix (array) is what
#                                  # fmt-fix runs. Every key is optional. crates, clippy_args,
#                                  # [prebuild], [features], [path_crates] and [path_tests] are cargo-only:
#                                  # combining one with [commands] is an error
#   [[test_when]]                  # verify only (#3785), in either mode: when a changed file
#   paths = ["ui/**"]              # matches one of the `**`-style globs, run `run` (bash -c,
#   run = "./ui-test.sh"           # FEATURE_BASE_BRANCH exported) up to `repeat` times (1 to
#   repeat = 3                     # 100, default 1) after the other checks, stopping at the
#                                  # first failure; else record it as skipped. Repeatable;
#                                  # top-level, not under [commands]. verify.sh reads the
#                                  # entries, matched, from vc_plan; vc_load sets no variable
#   run_early = "./ui-test.sh -q"  # conductor 0.47.0+ (#4470), only with stage = "device":
#                                  # what ticket-to-pr's first verify runs in place of `run`;
#                                  # not a pass of the stage, so `run` still runs at approval
#   [review]                       # detect-file-types.sh only (#3628)
#   code_extensions = ["swift"]    # extensions without the dot that count as code; replaces
#                                  # the default rs ts tsx js css. An empty array: none
#   code_names = ["Package.resolved"] # exact base names that count as code; replaces the
#                                  # default Cargo.toml Cargo.lock. An empty array: none
#   pick_reviewers_from = "full-diff" # "full-diff": decide from the PR's full diff even on an
#                                  # incremental review. Default "review-scope"
#   files_are_code = "unless-listed" # deny-list mode (#3664): every changed file is code
#                                  # unless not_code_* excludes it. Default "if-listed" (the
#                                  # allow-list above); code_extensions and code_names
#                                  # can't be combined with "unless-listed"
#   not_code_extensions = ["md"]   # unless-listed only: extensions without the dot that are
#                                  # not code
#   not_code_globs = ["docs/**"]   # unless-listed only: globs on the repo-relative path that
#                                  # are not code, matched as [[test_when]] paths are (`*`
#                                  # stays in one folder, `**` crosses folders); not empty,
#                                  # not absolute
#   include_conductor = true       # classify .conductor/ files like any others, in either
#                                  # mode (a bare TOML bool). Default false: only *.sh there
#   [fix]                          # the fix-verify agent (#3990), in either mode
#   run_checks = false             # a bare TOML bool. Default true: after its edits it may
#                                  # run once the build, lint or single-test command
#                                  # (vc_fix_checks) that reproduces each failure it fixed.
#                                  # false: it runs nothing (for a slow build)
#   [acceptance]                   # the verify-acceptance agent (#4194), in either mode;
#   probe_copy = ["target"]        # needs conductor 0.37.3+. Build output probe-copy.sh clones,
#                                  # where the file system can (#4563), from the worktree into
#                                  # a probe worktree (one the agent adds to build a changed
#                                  # tree) before the probe's first build.
#                                  # Paths relative to the repo root; no `..`, globs or .git;
#                                  # a trailing / is dropped. Default: none, copy nothing
#   [[test_pattern]]               # review-pr's detect-removed-tests (#3986), in either mode:
#   paths = ["**/*.kt"]            # a test declaration to recognise, on top of the built-in
#   pattern = '@Test\s+fun\s+(\w+)' # Rust, Swift and JS/TS ones, in files matching the
#                                  # `**`-style globs; capture group 1 is the test name.
#                                  # Repeatable. `conductor pipeline removed-tests` reads it
#                                  # from the BASE branch's file, never the PR's
#
# The file is TOML, parsed and validated by `conductor pipeline verify-config` (#3705;
# conductor-verify's pipeline::verify_config), whose `--format sh` output vc_load evals. An
# unknown key or table, a value of the wrong type, a TOML syntax error or a broken rule
# above is an error naming the file and line: vc_load returns 1 with VC_ERROR set, and each
# script reports it as a failure instead of silently using a default. Without a file
# vc_load runs nothing and every default applies.
#
# The parser command is VERIFY_CONFIG_CONDUCTOR (word-split; the test harness sets it to
# a real binary, since the tests stub `conductor` and `cargo`; lib-pipeline-conductor.sh
# runs it, #3707), else `conductor` (in a
# workflow script step, the running binary). The file's own `conductor` key is never used
# to parse it: the file is under review, and the detect-* scripts load it too. It needs
# conductor 0.29.0 or later: an older one has no `pipeline verify-config`, which vc_load
# reports as such, after trying any binaries the caller listed in
# VERIFY_CONFIG_CONDUCTOR_FALLBACK (space-separated, empty by default). A conductor built in
# the checkout never runs unless listed there: it is built from the code under review (#3755).
#
# After vc_load:
#   VC_CONFIG_FILE        the file read, empty when there is none
#   VC_CONDUCTOR          array, the conductor command
#   VC_CLIPPY_ARGS        array, the clippy_args; expand it as
#                         ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"} (bash 3.2 with set -u)
#   VC_TEMPLATES          the templates directory without a trailing slash, may be empty
#   VC_AFTER_REVIEW       `quick` or `full` (the default, and what a conductor that doesn't know the
#                         key gives); vc_after_review_quick WHO tests it
#   VC_PREBUILD_COMMAND, VC_PREBUILD_CREATES, VC_PREBUILD_TOOL, VC_PREBUILD_CRATES (newline list)
#   VC_FEATURES           lines `crate<TAB>feature`; vc_features CRATE prints `--features a,b`
#   VC_SMOKE_INPUTS       lines `workflow<TAB>k=v`; vc_smoke_inputs WORKFLOW prints the k=v lines
#   VC_PATH_CRATES        lines `path<TAB>crate` (path without a trailing slash);
#                         vc_path_crates_of PATH prints the crates mapped to PATH
#   VC_REVIEW_CODE_EXTENSIONS, VC_REVIEW_CODE_NAMES  newline lists; each has a _SET flag
#                         (1 when the key is present, an empty array included)
#   VC_REVIEW_DETECT_DIFF `full` or `scope` (the default): pick_reviewers_from's full-diff or
#                         review-scope, under the old values, which an older base compares with
#   VC_REVIEW_CODE_MODE   `listed` (the default) or `all-except`: files_are_code's if-listed or
#                         unless-listed, under the old values
#   VC_REVIEW_NOT_CODE_EXTENSIONS, VC_REVIEW_NOT_CODE_GLOBS  newline lists (all-except only)
#   VC_REVIEW_INCLUDE_CONDUCTOR  1 when include_conductor = true, else 0
#   VC_COMMAND_MODE       1 when [commands] is present, else 0; vc_command_mode tests it
#   VC_CMD_BUILD          the build command, may be empty
#   VC_CMD_TEST, VC_CMD_LINT, VC_CMD_FIX  newline lists of commands; vc_cmd_checks KIND
#                         prints `label<TAB>command` lines with unique check labels
#   VC_FIX_RUN_CHECKS     1 unless [fix] run_checks = false, then 0; vc_fix_checks prints
#                         the commands fix-verify may run
#   VC_ACCEPTANCE_PROBE_COPY  newline list, the [acceptance] probe_copy paths
#   VC_TEST_PATTERNS      lines `path<TAB>pattern`, one per [[test_pattern]] glob
# vc_resolve_crates (verify.sh and analyze-lint.sh only, it runs cargo; a no-op setting
# VC_CRATES empty in command mode) then sets
#   VC_CRATES             lines `name<TAB>dir` (dir relative to the repo root, `.` for a
#                         root package), in `crates` order or cargo's order
# vc_crate_of PATH prints the crate a changed file belongs to (longest dir prefix).
# vc_plan (verify.sh) and vc_smoke_targets (smoke-workflows.sh) set VC_PLAN, the JSON of
# `conductor pipeline verify-plan` (#3706): which checks verify runs and which workflows
# it smokes, decided in conductor-verify's pipeline::verify_plan.

_VC_TAB=$'\t'

# shellcheck source=lib-pipeline-conductor.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); if [ -f "$d/lib-pipeline-conductor.sh" ]; then
  echo "$d/lib-pipeline-conductor.sh"; else lib_path lib-pipeline-conductor.sh; fi)"

# _vc_run_parser ARGS... — run `<parser conductor> ARGS...` with pipeline_conductor
# (lib-pipeline-conductor.sh: VERIFY_CONFIG_CONDUCTOR, else the installed `conductor`, with
# any VERIFY_CONFIG_CONDUCTOR_FALLBACK binaries the caller set when it predates the
# subcommand; none by default) and set
# _VC_OUT (stdout), _VC_ERR (stderr), _VC_RC (exit status), _VC_CMD_TEXT (the command as
# text) and _VC_TMPFAIL (1 when no temp file could be made; then nothing ran). The parser is
# never the file's own `conductor` key: that file is under review (a PR can edit it), and the
# detect-* and review scripts load it too, so running its command there would run
# PR-controlled code. The key only sets VC_CONDUCTOR, which the verify, smoke and validate
# scripts run later. It also keeps a `cargo run` conductor from paying cargo's freshness
# check on every load. Succeeds when the command did.
_vc_run_parser() {
  local rc=0
  pipeline_conductor "$@" || rc=$?
  _VC_OUT="${PC_OUT}"
  _VC_ERR="${PC_ERR}"
  _VC_RC="${PC_RC}"
  _VC_CMD_TEXT="${PC_CMD_TEXT}"
  _VC_TMPFAIL="${PC_TMPFAIL}"
  return "${rc}"
}

# vc_load — read the config into the VC_* variables. Returns 1 with VC_ERROR set on a
# parse or validation error (the variables then hold the defaults and must not be used).
# Runs no cargo itself (a configured `cargo run` conductor builds conductor).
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
  VC_FIX_RUN_CHECKS=1
  VC_ACCEPTANCE_PROBE_COPY=""
  VC_AFTER_REVIEW="full"
  _VC_CFG_CRATES=""
  _VC_CFG_CRATES_SET=0

  local file="${VERIFY_CONFIG:-.conductor/verify.toml}"
  [ -f "${file}" ] || return 0

  local out err rc cmd_text
  if ! _vc_run_parser pipeline verify-config --file "${file}" --format sh \
     && [ "${_VC_TMPFAIL}" -eq 1 ]; then
    VC_ERROR="${file}: could not create a temp file to read it"
    return 1
  fi
  out="${_VC_OUT}" err="${_VC_ERR}" rc="${_VC_RC}" cmd_text="${_VC_CMD_TEXT}"

  if [ "${rc}" -eq 0 ]; then
    case "${out}" in
      *"VC_CONFIG_FILE="*)
        eval "${out}"
        return 0
        ;;
    esac
    VC_ERROR="${file}: \`${cmd_text} pipeline verify-config\` printed no settings"
    return 1
  fi
  case "${err}" in
    *"unrecognized subcommand"*)
      VC_ERROR="${file}: \`${cmd_text}\` has no \`pipeline verify-config\` (conductor older than 0.29.0), which reads this file; run ./install-cli.sh, or point VERIFY_CONFIG_CONDUCTOR at a newer conductor"
      return 1
      ;;
  esac
  if [ "${rc}" -eq 126 ] || [ "${rc}" -eq 127 ]; then
    VC_ERROR="${file}: \`${cmd_text}\` could not be run (exit ${rc}), and it reads this file with \`pipeline verify-config\` (conductor 0.29.0 or later): $(printf '%s' "${err}" | tail -n 3)"
    return 1
  fi
  if [ -n "${err}" ]; then
    # The subcommand prints one `<file>:<line>: <message>` line; a build failure of a
    # `cargo run` conductor prints more, so keep its end.
    VC_ERROR=$(printf '%s\n' "${err}" | sed '/^[[:space:]]*$/d' | tail -n 20)
  else
    VC_ERROR="${file}: \`${cmd_text} pipeline verify-config\` failed (exit ${rc})"
  fi
  return 1
}

# vc_after_review_quick WHO — succeeds when verify.toml says checks_after_review = "quick" (#4367), which
# leaves the full tests after a review fix or a base merge to CI. A file that can't be read (a
# conductor older than 0.44.0 refuses the key) counts as "full", with a warning on stderr that
# names WHO, the calling script, and returns 2 with VC_ERROR set; returns 1 when the file was read
# and doesn't say "quick". Calls vc_load.
vc_after_review_quick() {
  if ! vc_load; then
    echo "WARNING: $1: checks_after_review can't be read, so the full checks run: ${VC_ERROR}" >&2
    return 2
  fi
  [ "${VC_AFTER_REVIEW:-full}" = "quick" ]
}

# vc_plan [ARGS...] — ask `conductor pipeline verify-plan --file <config> --format json
# ARGS...` which checks verify runs (#3706), with the parser conductor (never the file's
# own `conductor` key: the plan is made before anything is built, from a file under
# review). Sets VC_PLAN to the JSON and passes the command's warnings on to stderr.
# Returns 1 with VC_ERROR set on a config or crate error; VC_PLAN_UNAVAILABLE is then 1
# when no parser conductor has the subcommand (conductor older than 0.29.0).
vc_plan() {
  VC_PLAN=""
  VC_ERROR=""
  VC_PLAN_UNAVAILABLE=0
  local file="${VERIFY_CONFIG:-.conductor/verify.toml}"
  if _vc_run_parser pipeline verify-plan --file "${file}" --format json "$@"; then
    [ -z "${_VC_ERR}" ] || printf '%s\n' "${_VC_ERR}" >&2
    if jq -e 'type == "object"' > /dev/null 2>&1 <<< "${_VC_OUT}"; then
      VC_PLAN="${_VC_OUT}"
      return 0
    fi
    VC_ERROR="\`${_VC_CMD_TEXT} pipeline verify-plan\` printed no plan"
    return 1
  fi
  if [ "${_VC_TMPFAIL}" -eq 1 ]; then
    VC_ERROR="could not create a temp file to run \`pipeline verify-plan\`"
    return 1
  fi
  case "${_VC_ERR}" in
    *"unrecognized subcommand"*)
      VC_PLAN_UNAVAILABLE=1
      VC_ERROR="\`${_VC_CMD_TEXT}\` has no \`pipeline verify-plan\` (conductor older than 0.29.0); run ./install-cli.sh, or point VERIFY_CONFIG_CONDUCTOR at a newer conductor"
      return 1
      ;;
  esac
  if [ "${_VC_RC}" -eq 126 ] || [ "${_VC_RC}" -eq 127 ]; then
    VC_PLAN_UNAVAILABLE=1
    VC_ERROR="\`${_VC_CMD_TEXT}\` could not be run (exit ${_VC_RC}) to make the verify plan: $(printf '%s' "${_VC_ERR}" | tail -n 3)"
    return 1
  fi
  if [ -n "${_VC_ERR}" ]; then
    VC_ERROR=$(printf '%s\n' "${_VC_ERR}" | sed '/^[[:space:]]*$/d' | tail -n 20)
  else
    VC_ERROR="\`${_VC_CMD_TEXT} pipeline verify-plan\` failed (exit ${_VC_RC})"
  fi
  return 1
}

# vc_smoke_targets — the smoke targets for the changed paths on stdin (one per line):
# VC_PLAN is `{smokes: [{workflow, reason}], smoke_skips: [{workflow, detail}]}` from
# `pipeline verify-plan --smokes-only`. Returns 1 with VC_ERROR set, as vc_plan.
vc_smoke_targets() {
  local pathsf rc=0
  pathsf=$(mktemp "${TMPDIR:-/tmp}/vc-paths.XXXXXX") || {
    VC_ERROR="could not create a temp file for the changed paths"
    return 1
  }
  cat > "${pathsf}"
  vc_plan --paths "${pathsf}" --smokes-only || rc=$?
  rm -f "${pathsf}"
  return "${rc}"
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

# vc_fix_checks — print the commands the fix-verify agent may run once after its edits
# (#3990), as Markdown bullet lines, one per kind of failure: the narrowest command that
# reproduces it. verify.sh emits them as `fix_checks`, which fix-verify reads as
# {{fix_checks}}. Prints nothing when [fix] run_checks = false. Command mode: the `build`
# command, each `lint` command and each `test` command (narrowed by the agent). Cargo
# mode: the build, clippy and nextest commands verify runs, with clippy_args and a line per
# crate with [features]. Reads only VC_* variables (no cargo); call after a successful
# vc_load. fmt, [[test_when]] suites, validation and smokes are never listed.
vc_fix_checks() {
  [ "${VC_FIX_RUN_CHECKS:-1}" = "1" ] || return 0
  local cmd crates crate args=""
  if vc_command_mode; then
    [ -z "${VC_CMD_BUILD}" ] || printf -- '- Compile error: `%s`\n' "${VC_CMD_BUILD}"
    while IFS= read -r cmd; do
      [ -n "${cmd}" ] || continue
      printf -- '- Lint error: `%s` (limit it to the changed files where the tool allows it)\n' "${cmd}"
    done <<< "${VC_CMD_LINT}"
    while IFS= read -r cmd; do
      [ -n "${cmd}" ] || continue
      printf -- "- Failing test: \`%s\`, narrowed to that one test (skip it when the runner can't select one)\n" "${cmd}"
    done <<< "${VC_CMD_TEST}"
    return 0
  fi
  for cmd in ${VC_CLIPPY_ARGS[@]+"${VC_CLIPPY_ARGS[@]}"}; do
    args="${args} $(printf '%q' "${cmd}")"
  done
  printf -- '- Compile error: `cargo build`\n'
  printf -- '- Clippy error: `cargo clippy -p <crate> --all-targets%s -- -D warnings`, for the crate the error is in\n' "${args}"
  printf -- "- Failing test: \`cargo nextest run -p <crate> <features> <test name>\`, with \`<features>\` the crate's line below (none when it has no line)\n"
  crates=$(printf '%s\n' "${VC_FEATURES}" | cut -f1 | sed '/^$/d' | awk '!seen[$0]++')
  while IFS= read -r crate; do
    [ -n "${crate}" ] || continue
    printf -- '  - %s: `%s`\n' "${crate}" "$(vc_features "${crate}")"
  done <<< "${crates}"
  return 0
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

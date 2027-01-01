#!/usr/bin/env bash
# lib-release-config.sh — what the `release` workflow's scripts share (#3842): the `[release]`
# settings and the hook results they read from prior_contexts. Source it after lib-path.sh:
#   source "$(lib_path lib-release-config.sh)"
# It defines functions and runs nothing. Bash 3.2 compatible.
#
# release_config_load BRANCH
#   Reads the `[release]` table of .conductor/pipeline.toml on origin/BRANCH (the caller fetches
#   it first), never the worktree or the environment, so what is released decides its own
#   process, as lib-pr-checks.sh reads `[ci]`. Sets:
#     RC_MILESTONE           the milestone title, with `{version}` still in it; "{version}" when
#                            unset, "" to skip the milestone check
#     RC_MERGE_METHOD        rebase (default), squash or merge
#     RC_CHECK_BEFORE_MERGE  what a person checks before approving; "" when unset
#     RC_AFTER_MERGE         the after_merge lines, newline-separated; "" when unset
#     RC_TAG                 the tag a release ships with, with `{version}` still in it;
#                            "v{version}" when unset (#4476). The queue reads it from the
#                            registered checkout to tell that a release shipped
#     RC_DELETES_BRANCH      true (default) or false: whether delete-release-branch deletes
#                            release/<version> once the PR merged (#4783)
#     RC_SOURCE              where the values came from, for a note
#   Returns 1 with the reason in RC_ERROR when the table has an unknown key, a value that isn't
#   a string (or, for after_merge, an array of strings; for deletes_branch, true or false), a
#   merge_method that isn't one of the three or a tag without `{version}`. conductor refuses the same file (conductor-core's
#   pipeline::pin, ReleaseConfig). No file or no table means the defaults.
#
# release_test_lines PRIOR_CONTEXTS
#   Prints one Markdown list line per `release-test-*` step (the last entry of each name), its
#   context as the result: "- release-test-suite: 512 tests passed", flattened to one line and cut
#   at 1500 characters with "…" (long enough for a smokes line with run IDs and skip reasons,
#   #3966). Without such a step it
#   prints one line saying no tests ran, and whether the repo has a hook-release-test at all.
#
# release_check_lines PRIOR_CONTEXTS
#   Prints the gate's checks section from the check_results of the last `wait-for-release-checks`
#   entry (wait-for-pr-checks.sh with WAIT_ALL_CHECKS=true, #4105): all N passed, or the failed and
#   the unfinished checks with their links, or that none were reported. Without usable
#   check_results it says that the checks weren't read, never that they passed.
#
# release_gate_notes PRIOR_CONTEXTS / release_manual_steps PRIOR_CONTEXTS
#   Print every non-empty `release_gate_note` / `release_manual_step` string field of a step's
#   structured output, one per line, in run order and without repeats. Any hook step can export
#   one.
#
# release_flat TEXT
#   Prints TEXT on one line (newlines and tabs become spaces), for a refusal or a gate line.

release_flat() {
  printf '%s' "$1" | tr '\r\n\t' '   '
}

# The awk reader prints one "KEY<TAB>VALUE" line per string, several for after_merge, and
# "error<TAB>REASON" for anything it refuses. Strings are TOML basic ("…", with \" \\ \n \t)
# or literal ('…') strings on one line; an array may span lines. deletes_branch is the one
# boolean: a bare true or false, never a string, as conductor refuses "true".
_RELEASE_TOML_AWK='
function scan(s,   n, i, c, q, cur) {
  n = length(s); i = 1
  while (i <= n) {
    c = substr(s, i, 1)
    if (c == " " || c == "\t") { i++; continue }
    if (c == "#") return
    if (DONE) { BAD = 1; return }
    if (c == "\"" || c == "\047") {
      q = c; cur = ""; i++
      while (i <= n) {
        c = substr(s, i, 1)
        if (q == "\"" && c == "\\") {
          i++; c = substr(s, i, 1)
          if (c == "n" || c == "t" || c == "r") c = " "
          else if (c != "\"" && c != "\\") c = "\\" c
          cur = cur c; i++; continue
        }
        if (c == q) break
        cur = cur c; i++
      }
      if (i > n) { BAD = 1; return }
      S[++NS] = cur; i++
      if (!ARR) DONE = 1
      continue
    }
    if (c == "[") { if (ARR || NS > 0) { BAD = 1; return } ARR = 1; i++; continue }
    if (c == "]") { if (!ARR) { BAD = 1; return } DONE = 1; i++; continue }
    if (c == ",") { if (!ARR) { BAD = 1; return } i++; continue }
    BAD = 1; return
  }
}
function finish(   j) {
  if (BAD || !DONE) {
    print "error\t`" KEY "` must be " (KEY == "after_merge" ? "an array of strings" : "a string")
  } else if (KEY == "after_merge" && !ARR) {
    print "error\t`after_merge` must be an array of strings"
  } else if (KEY != "after_merge" && ARR) {
    print "error\t`" KEY "` must be a string"
  } else {
    if (KEY == "after_merge") print "after_merge_set\t"
    for (j = 1; j <= NS; j++) print KEY "\t" S[j]
  }
  PEND = 0
}
{ line = $0; sub(/\r$/, "", line) }
PEND { scan(line); if (BAD || DONE) finish(); next }
{ sub(/^[ \t]+/, "", line) }
line ~ /^\[/ { in_rel = (line ~ /^\[[ \t]*release[ \t]*\][ \t]*(#.*)?$/); next }
!in_rel || line == "" || line ~ /^#/ { next }
{
  if (!match(line, /^[A-Za-z0-9_-]+[ \t]*=/)) { print "error\tunreadable line: " line; next }
  KEY = substr(line, 1, RLENGTH); sub(/[ \t]*=$/, "", KEY)
  rest = substr(line, RLENGTH + 1)
  if (KEY != "milestone" && KEY != "merge_method" && KEY != "check_before_merge" && KEY != "after_merge" && KEY != "tag" && KEY != "deletes_branch") {
    print "error\tunknown key `" KEY "` (allowed: milestone, merge_method, check_before_merge, after_merge, tag, deletes_branch)"
    next
  }
  if (KEY == "deletes_branch") {
    if (match(rest, /^[ \t]*(true|false)[ \t]*(#.*)?$/)) {
      v = rest; sub(/^[ \t]*/, "", v); sub(/[ \t#].*$/, "", v)
      print "deletes_branch\t" v
    } else print "error\t`deletes_branch` must be true or false"
    next
  }
  NS = 0; ARR = 0; BAD = 0; DONE = 0; PEND = 1
  scan(rest)
  if (BAD || DONE || !ARR) finish()
}
END { if (PEND) { BAD = 1; finish() } }
'

release_config_load() {
  local branch="$1" text parsed k v errors=""
  RC_MILESTONE="{version}"
  RC_MERGE_METHOD="rebase"
  RC_CHECK_BEFORE_MERGE=""
  RC_AFTER_MERGE=""
  RC_TAG="v{version}"
  RC_DELETES_BRANCH="true"
  RC_ERROR=""
  RC_SOURCE="the defaults (no .conductor/pipeline.toml on origin/${branch})"
  text=$(git show "origin/${branch}:.conductor/pipeline.toml" 2>/dev/null) || return 0
  RC_SOURCE="[release] in .conductor/pipeline.toml on origin/${branch}"
  parsed=$(awk "${_RELEASE_TOML_AWK}" <<< "${text}") || {
    RC_ERROR="could not read .conductor/pipeline.toml on origin/${branch}"
    return 1
  }
  while IFS="	" read -r k v; do
    case "${k}" in
      "") ;;
      error) errors="${errors:+${errors}; }${v}" ;;
      milestone) RC_MILESTONE="${v}" ;;
      merge_method) RC_MERGE_METHOD="${v}" ;;
      check_before_merge) RC_CHECK_BEFORE_MERGE="${v}" ;;
      tag) RC_TAG="${v}" ;;
      deletes_branch) RC_DELETES_BRANCH="${v}" ;;
      after_merge_set) RC_AFTER_MERGE="" ;;
      after_merge) [ -z "${v}" ] || RC_AFTER_MERGE="${RC_AFTER_MERGE:+${RC_AFTER_MERGE}
}${v}" ;;
    esac
  done <<< "${parsed}"
  case "${RC_MERGE_METHOD}" in
    rebase|squash|merge) ;;
    *) errors="${errors:+${errors}; }\`merge_method\` must be rebase, squash or merge, got \"${RC_MERGE_METHOD}\"" ;;
  esac
  case "${RC_TAG}" in
    *"{version}"*) ;;
    *) errors="${errors:+${errors}; }\`tag\` must contain {version}, got \"${RC_TAG}\"" ;;
  esac
  if [ -n "${errors}" ]; then
    RC_ERROR="[release] in .conductor/pipeline.toml on origin/${branch}: ${errors}"
    return 1
  fi
  return 0
}

release_test_lines() {
  jq -r '
    (if type == "array" then . else [] end) as $all
    | [ $all[] | objects | select((.step // "") | test("^release-test-")) ] as $tests
    | if ($tests | length) > 0 then
        reduce ($tests[] | .step) as $s ([]; if index($s) then . else . + [$s] end)
        | .[] as $n
        | ([ $tests[] | select(.step == $n) ] | last | (.context // "") | tostring
           | gsub("[\\r\\n\\t]+"; " ") | if length > 1500 then .[:1500] + "…" else . end) as $c
        | "- `\($n)`: \(if $c == "" then "passed (no result line)" else $c end)"
      elif any($all[]; objects | .step == "hook-release-test") then
        "- The `hook-release-test` hook ran but reported no `release-test-*` step."
      else
        "- No tests ran: this repo has no `hook-release-test`."
      end
  ' <<< "${1:-[]}" 2>/dev/null || echo "- The test results could not be read."
}

release_check_lines() {
  local unread="**Checks:** Not read in this run; look at the PR."
  jq -r --arg unread "${unread}" '
    # {{ arrives: check names and links read from GitHub, which go into a gate prompt; a gate
    # prompt keeps an unknown {{name}} literally, so they must not bring one.
    def name: (.name // "") | tostring | gsub("[\\r\\n\\t]+"; " ") | gsub("`"; "") | gsub("\\{\\{"; "")
      | if test("[^ ]") then . else "(unnamed)" end;
    def link: (.link // "") | tostring
      # {{ arrives: a link read from GitHub (see name above).
      | if startswith("https://") and (test("\\s") | not) and (contains("{{") | not) then ": " + . else "." end;
    [ (if type == "array" then .[] else empty end) | objects | select(.step == "wait-for-release-checks") ] | last
    | ((.structured_output // "") | if type == "string" then (try fromjson catch {}) else . end) as $out
    | (if ($out | type) == "object" then $out.check_results else null end) as $r
    | if ($r | type) != "object" or ($r.total | type) != "number"
         or ($r.failed | type) != "array" or ($r.unfinished | type) != "array" then $unread
      elif $r.total == 0 then "**Checks:** None were reported on this head."
      elif ($r.failed | length) + ($r.unfinished | length) == 0 then
        if ($r.passed // 0) + ($r.skipped // 0) != $r.total then $unread
        else "**Checks:** All \($r.total) checks passed"
          + (if ($r.skipped // 0) > 0 then " (\($r.skipped) of them skipped)." else "." end)
        end
      else
        [ (if ($r.failed | length) > 0 then "**Failed checks:**\n" + ($r.failed
             | map("- `" + name + "` " + (if .bucket == "cancel" then "was cancelled" else "failed" end)
                   + ", not required" + link) | join("\n")) else empty end),
          (if ($r.unfinished | length) > 0 then "**Checks not finished:**\n" + ($r.unfinished
             | map("- `" + name + "` had not finished when the wait ended, not required" + link)
             | join("\n")) else empty end),
          "\($r.passed // 0) of \($r.total) checks passed"
            + (if ($r.skipped // 0) > 0 then ", \($r.skipped) skipped." else "." end)
        ] | join("\n\n")
      end
  ' <<< "${1:-[]}" 2>/dev/null || echo "${unread}"
}

# _release_field_lines PRIOR_CONTEXTS FIELD — the shared reader for the two below.
_release_field_lines() {
  jq -r --arg f "$2" '
    [ (if type == "array" then .[] else empty end) | objects
      | (.structured_output // "") | if type == "string" then (try fromjson catch {}) else . end
      | objects | .[$f] // empty | strings
      | gsub("[\\r\\n\\t]+"; " ") | select(test("[^ ]")) ]
    | reduce .[] as $x ([]; if index($x) then . else . + [$x] end) | .[]
  ' <<< "${1:-[]}" 2>/dev/null || true
}

release_gate_notes() { _release_field_lines "${1:-[]}" release_gate_note; }
release_manual_steps() { _release_field_lines "${1:-[]}" release_manual_step; }

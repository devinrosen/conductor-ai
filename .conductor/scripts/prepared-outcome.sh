#!/usr/bin/env bash
# prepared-outcome.sh — merge-prepared, before the merge (#4216): decides whether the prepared PR
# merges, or has to be prepared again. Pure: it reads only PRIOR_CONTEXTS, no gh or git.
#
# It reads the entries after the last read-prepared one: read-prepared, sync-base, merged-build,
# merged-base-suites, verify, wait-for-merged-checks and wait-for-refused-checks, and with
# after_review = "quick" (#4367) verify-build, wait-for-merged-results, merged-checks and
# merged-suites (the last of each).
#   - read-prepared or sync-base said prepare_again: passes their reason and files on
#     (not_prepared, conflict, head_moved). read-prepared says conflict when GitHub says the PR
#     conflicts and it has no record for its head (#4628), sync-base when the merge conflicts.
#   - merged-base-suites, wait-for-merged-results, merged-checks or merged-suites has
#     suites_failed, merged-build, verify or
#     verify-build has has_failures, or wait-for-merged-checks
#     has checks_failed: reason failed_after_base, with checks naming the failing suites, verify
#     checks and CI checks. Any failure after the base moved counts, whatever caused it: prepare
#     decides with its fix whether the PR or the base is wrong. After a failure in
#     merged-base-suites, verify and wait-for-merged-checks don't run (merge-prepared 1.3.0,
#     #4410): their entries are missing and the outcome comes from the suites alone. After a
#     failure in merged-build, the build before the suites (merge-prepared 1.5.0, #4595), no
#     suites, verify or wait entry exists: the outcome names the failing build check, as it does
#     for a build that fails in verify. The checks are split in two steps since merge-prepared
#     1.7.0 (#4617): wait-for-merged-results ends them itself when CI left nothing to run, and
#     merged-checks runs what is left otherwise. A failure in either is named as merged-checks'
#     (its failing checks, or "merged-checks"), so it reads the same on both paths; a hand-over
#     (checks_left) without a merged-checks entry counts as a failed merged-checks, since the
#     checks left didn't run. A run stored before the split has only merged-checks.
#   - wait-for-refused-checks has checks_failed (merge-prepared runs it, and this script a second
#     time, after squash-merge reported merge_refused, #4269): reason checks_failed, with its
#     failed_checks in checks, unless the above already gave failed_after_base. The base may not
#     have moved, so "after base" would be wrong on its own.
#   - otherwise the PR merges: no marker, and base_moved says whether sync-base merged the base.
#
# Always emits prepare_again ("true" or "false"), reason, files, checks and base_moved, with the
# marker prepare_again when it is true. These are the output the milestone queue reads.
#
# Env vars: PRIOR_CONTEXTS (or PRIOR_CONTEXTS_FILE, a file holding it, when it is too large for
# the environment, #4413). An empty or unreadable one is an error: a merge must not go on
# without knowing what ran.
set -euo pipefail

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"

fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
  || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so whether the prepared PR merges can't be decided; nothing was merged"
CTX="${PRIOR_CONTEXTS}"
case "${CTX}" in *"{{"*) CTX="" ;; esac
jq -e 'type == "array"' <<< "${CTX}" >/dev/null 2>&1 \
  || fail "could not read prior_contexts to decide whether the prepared PR merges; nothing was merged"

OUT=$(jq -c '
  def out: (.structured_output // null) as $s
    | ([$s, .context] | map(strings | try fromjson catch empty | objects) | first) // {};
  def marks: (.markers // []) + ((out | .markers // []) | if type == "array" then . else [] end);
  def marked(m): any(marks[]?; . == m);
  def str: if . == null then "" else tostring end;
  def failed_suites(name): if . != null and marked("suites_failed") then
      (out | .suite_report) | str | try fromjson catch {} | [ (.checks // [])[]? | select(.result == "fail") | .command ] | if length == 0 then [name] else . end
    else [] end;
  def failed_verify(name): if . != null and marked("has_failures") then
      out | [ (.checks // [])[]? | objects | select(.status == "fail") | .name ] | if length == 0 then [name] else . end
    else [] end;
  def failed_names: (out | .failed_checks) | str | split(",") | map(sub("^ +"; "") | sub(" +$"; "")) | map(select(. != ""));
  [ .[] | objects ] as $all
  | ([ $all | to_entries[] | select(.value.step == "read-prepared") | .key ] | last) as $from
  | (if $from == null then $all else $all[$from:] end) as $e
  | def last_of(name): [ $e[] | select(.step == name) ] | last;
  last_of("read-prepared") as $read
  | last_of("sync-base") as $sync
  | last_of("merged-build") as $merged_build
  | last_of("merged-base-suites") as $suites
  | last_of("verify") as $verify
  | last_of("verify-build") as $build
  | last_of("wait-for-merged-results") as $ciwait
  | last_of("merged-checks") as $checks
  | last_of("merged-suites") as $device
  | ([ $e[] | select(.step == "wait-for-merged-checks" or .step == "wait-for-ci-merged-checks") ] | last) as $wait
  | last_of("wait-for-refused-checks") as $refused
  | (if $sync != null and ($sync | marked("base_synced")) then "true" else "false" end) as $moved
  | if $read != null and ($read | marked("prepare_again")) then
      {again: "true", reason: ($read | (out | .reason) | str), files: "", checks: "",
       context: ($read.context // "")}
    elif $sync != null and ($sync | marked("prepare_again")) then
      {again: "true", reason: ($sync | (out | .reason) | str), files: ($sync | (out | .files) | str), checks: "",
       context: ($sync.context // "")}
    else
      ([ ($merged_build | failed_verify("merged-build")),
         ($suites | failed_suites("merged-base-suites")),
         ($verify | failed_verify("verify")),
         ($build | failed_verify("verify-build")),
         (if $wait != null and ($wait | marked("checks_failed")) then
            ($wait | failed_names | if length == 0 then ["required checks"] else . end)
          else [] end),
         ($ciwait | failed_suites("merged-checks")),
         (if $ciwait != null and ($ciwait | marked("checks_left")) and $checks == null then
            ["merged-checks"]
          else [] end),
         ($checks | failed_suites("merged-checks")),
         ($device | failed_suites("merged-suites"))
       ] | add | map(tostring)) as $failed
      | (if $refused != null and ($refused | marked("checks_failed")) then
           ($refused | failed_names | if length == 0 then ["required checks"] else . end)
         else [] end | map(tostring)) as $refused_failed
      | if ($failed | length) > 0 then
          ($failed + ($refused_failed | map(select(. as $n | ($failed | index([$n])) == null)))) as $all_failed
          | {again: "true", reason: "failed_after_base", files: "", checks: ($all_failed | join(", ")),
             context: "the base moved and the merged head fails: \($all_failed | join(", "))"}
        elif ($refused_failed | length) > 0 then
          {again: "true", reason: "checks_failed", files: "", checks: ($refused_failed | join(", ")),
           context: "the merge was refused and a required check failed or did not finish: \($refused_failed | join(", "))"}
        else
          {again: "false", reason: "", files: "", checks: "", context: ""}
        end
    end
  | . + {moved: $moved}
' <<< "${CTX}") || fail "could not read prior_contexts to decide whether the prepared PR merges; nothing was merged"

field() { jq -r ".$1" <<< "${OUT}"; }
AGAIN=$(field again)
REASON=$(field reason)
MOVED=$(field moved)
if [ "${AGAIN}" = "true" ]; then
  [ -n "${REASON}" ] || REASON="not_prepared"
  CONTEXT="Prepare again (${REASON}): $(field context)"
  MARKERS='["prepare_again"]'
elif [ "${MOVED}" = "true" ]; then
  CONTEXT="The base moved since the PR was prepared and merged without conflict; the merged head passes. Merging."
  MARKERS='[]'
else
  CONTEXT="The base hasn't moved since the PR was prepared. Merging."
  MARKERS='[]'
fi

jq -n --argjson markers "${MARKERS}" --arg ctx "${CONTEXT}" --arg again "${AGAIN}" --arg reason "${REASON}" \
  --arg files "$(field files)" --arg checks "$(field checks)" --arg moved "${MOVED}" \
  '{markers: $markers, context: $ctx, prepare_again: $again, reason: (if $again == "true" then $reason else "" end),
    files: $files, checks: $checks, base_moved: $moved}' \
  | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }

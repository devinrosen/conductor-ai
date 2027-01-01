#!/usr/bin/env bash
# acceptance-fix.sh — verify-and-merge: checks, and then pushes, the one fix the fix-acceptance
# agent makes after a failed verification (#3876). fix-failed-verification.wf runs it twice:
#
# - STAGE=check (check-acceptance-fix), right after the agent. Refuses when the agent declined
#   (fixed false: a person or a decision is needed, the cause isn't in the PR, or it is
#   unclear) or when the fix is unsafe (below). Otherwise emits fix_report, the agent's fixes and
#   test changes as a JSON string, for the push stage's PR comment: by then prior_output is
#   verify's. It also records the fix (#4766): fix_head, the full HEAD after the agent, and
#   fix_commits, a JSON string of [{sha, subject}] for HEAD_SHA..HEAD, oldest first. The queue reads
#   them when the run ends before the push, and a retry continues that fix (continue-fix.sh).
#   One decline goes to a person instead (#4171): the agent declined `unclear` (it couldn't show
#   whether the criterion holds) and FIRST_VERIFICATION, post-verification.sh's
#   first_verification, has exactly one failed criterion, no failed check and incomplete_checks
#   0. The checkout is put back on HEAD_SHA (as for a refusal; a restore that fails refuses),
#   and it emits the accept_unverified marker, fix_report "" and unverified_criterion (a JSON
#   string: the criterion, the verifier's evidence and the agent's reason). The workflows then
#   skip the build, push, review and second verification, and merge-gate.sh asks a person at
#   human_review. An unreadable or missing FIRST_VERIFICATION, any other reason, or another
#   shape of report refuses as before.
# - STAGE=push (push-acceptance-fix), after `verify` built and tested the fix (and may have added
#   fix-verify commits). Repeats the safety checks over every commit since HEAD_SHA, refuses when
#   the PR head moved off HEAD_SHA, pushes, posts a "Fix after a failed verification" comment
#   listing each fix and each changed test with its reason, and emits head_sha (the new head)
#   and rereview_since (HEAD_SHA), for the incremental review of the new commits.
# - STAGE=note (note-fix, in prepare-merge, #4251): pure, and reads only PERSON_NOTE. Emits the fix_from_note marker when
#   PERSON_NOTE, the note of the human_review gate a person rejected (the queue's `retry
#   --fix-from-note`), is set: not empty and not blank. prepare-merge then calls fix-failed-verification with the note.
#
# With PERSON_NOTE (fix-failed-verification's person_note), the fix is for a person's note
# instead of a failed verification: STAGE=check refuses every decline with the agent's reason
# (no accept_unverified route: the person already answered at the gate), and STAGE=push posts a
# "Fix for the note" comment (marker conductor-note-fix) that links the gate's rejection comment
# (the trusted conductor-gate-answer comment with decision=rejected and the note's checksum, else
# the newest rejected one) and quotes the note, then the fixes, test changes and commits.
#
# Unsafe: no commit, a head that doesn't descend from HEAD_SHA, a merge commit, a merge in
# progress, uncommitted changes, or a change under .conductor/ or .github/ (the review pipeline,
# the verify recipe and config, and the scripts and workflows that verify and merge). Those need
# a person; the wording never says "a person must approve", which the queue reads as a request
# for a sign-off that can't help here, since nothing was pushed.
#
# Every refusal first puts the checkout back on HEAD_SHA (aborts a merge in progress, resets to
# HEAD_SHA when HEAD descends from it, and removes untracked files that aren't ignored:
# post-verification found the tree clean before the agent ran), so nothing is pushed and a
# retry starts clean. A refusal that couldn't restore it says so.
#
# Env vars: STAGE (check, push, status or note; status reads PRIOR_CONTEXTS only), HEAD_SHA (the PR head that failed verification), PR_NUMBER,
# DRY_RUN; PRIOR_OUTPUT (check: fix-acceptance's output); FIRST_VERIFICATION (check, optional:
# the failed report, above); FIX_REPORT (push: the check stage's
# fix_report); TRUSTED_REVIEW_BOTS (push, optional: bot logins whose earlier fix comment counts
# as already posted); PERSON_NOTE (note, check and push, optional: the person's note, above).
set -euo pipefail

# A deliberate refusal (the run ends stopped) and an error (it ends failed): see check-pr-ready.sh.
stop() { printf 'FLOW_STOP: not merged: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }
fail() { printf 'verify-and-merge: %s\n' "$(printf '%s' "$*" | tr '\r\n' '  ')" >&2; exit 1; }

STAGE="${STAGE:-}"
case "${STAGE}" in check | push | status | note) ;; *) fail "STAGE must be check, push, status or note, got '${STAGE}'" ;; esac
# STAGE=note only reads PERSON_NOTE.
if [ "${STAGE}" != "note" ]; then
  [[ "${PR_NUMBER:-}" =~ ^[0-9]+$ ]] || fail "no valid PR number"
  [[ "${HEAD_SHA:-}" =~ ^[0-9a-f]{40}$ ]] || fail "no valid head SHA"
fi

# restore_head: put the checkout back on HEAD_SHA (header). Returns 1 when it couldn't, with
# RESTORE_NOTE saying why. Git's own output is captured, so FLOW_STOP stays the last stderr line.
RESTORE_NOTE=""
restore_head() {
  local err="" unrestored="; the checkout could not be restored to ${HEAD_SHA:0:7}"
  RESTORE_NOTE=""
  if [ -f "$(git rev-parse --git-path MERGE_HEAD)" ]; then
    err=$(git merge --abort 2>&1) || RESTORE_NOTE="${unrestored} (merge --abort failed: ${err:0:200})"
  fi
  if git merge-base --is-ancestor "${HEAD_SHA}" HEAD 2>/dev/null; then
    err=$(git reset --hard --quiet "${HEAD_SHA}" 2>&1) || RESTORE_NOTE="${unrestored} (reset failed: ${err:0:200})"
    err=$(git clean -fdq 2>&1) || RESTORE_NOTE="${unrestored} (clean failed: ${err:0:200})"
  else
    RESTORE_NOTE="${unrestored}: HEAD does not descend from it"
  fi
  [ -z "${RESTORE_NOTE}" ]
}

# refuse REASON: restore the checkout, then stop.
refuse() {
  restore_head || true
  stop "$*; nothing was pushed, PR #${PR_NUMBER} left open${RESTORE_NOTE}"
}

emit() { # JSON — print it as the FLOW_OUTPUT block and exit
  printf '<<<FLOW_OUTPUT>>>\n%s\n<<<END_FLOW_OUTPUT>>>\n' "$1"
  exit 0
}

# The person's note (header): empty when unset or blank.
PERSON_NOTE="${PERSON_NOTE:-}"
[[ "${PERSON_NOTE}" =~ [^[:space:]] ]] || PERSON_NOTE=""

# STAGE=note (note-fix, in prepare-merge): whether to fix the PR from a person's note first.
if [ "${STAGE}" = "note" ]; then
  if [ -n "${PERSON_NOTE}" ]; then
    emit '{"markers":["fix_from_note"],"context":"A person rejected the merge at human_review with a note; one fix round makes the change it asks for before the checks."}'
  fi
  emit '{"markers":[],"context":"No note from a person to fix from."}'
fi

# STAGE=status (fix-outcome, in verify-and-merge itself): a condition can't name a step of a
# called workflow, so this repeats check-acceptance-fix's accept_unverified marker from the
# last such entry of PRIOR_CONTEXTS. Pure: it changes nothing.
if [ "${STAGE}" = "status" ]; then
  # The history may arrive as PRIOR_CONTEXTS_FILE when it is too large for the environment
  # (#4413); a file that can't be read fails, as unreadable JSON does.
  # shellcheck source=lib-path.sh
  source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
    || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
  # shellcheck source=lib-env-value.sh
  source "$(lib_path lib-env-value.sh)"
  PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) \
    || fail "PRIOR_CONTEXTS_FILE names ${PRIOR_CONTEXTS_FILE:-}, which can't be read, so the check-acceptance-fix output can't be read"
  # jq -e: 0 = marker present, 1 = absent, 4 = no input (no earlier contexts). Anything else
  # (2 usage or parse error, 3 and 5 runtime errors) means the marker can't be read, and
  # treating that as "absent" would silently drop it, so fail.
  status_rc=0
  status_err=$(printf '%s' "${PRIOR_CONTEXTS}" | jq -e '[ .[]? | select(type == "object" and .step == "check-acceptance-fix") ] | last
      | (.markers // []) | type == "array" and any(.[]; . == "accept_unverified")' 2>&1 >/dev/null) || status_rc=$?
  case "${status_rc}" in
    0)
      emit '{"markers":["accept_unverified"],"context":"The fix agent declined; a person is asked at human_review."}'
      ;;
    1 | 4) ;;
    *) fail "could not read the check-acceptance-fix output from PRIOR_CONTEXTS (jq exit ${status_rc}): ${status_err}" ;;
  esac
  emit '{"markers":[],"context":"The fix, if any, goes on to its checks."}'
fi

if [ "${DRY_RUN:-}" = "true" ]; then
  if [ "${STAGE}" = "check" ]; then
    echo "[dry run] would check the fix on top of ${HEAD_SHA:0:7}"
    emit "$(jq -nc '{markers: [], context: "dry run: would check the fix", fix_report: ""}')"
  fi
  echo "[dry run] would push the fix on top of ${HEAD_SHA:0:7} to PR #${PR_NUMBER} and comment on it"
  emit "$(jq -nc --arg sha "${HEAD_SHA}" '{markers: [], context: "dry run: would push the fix", head_sha: $sha, rereview_since: $sha}')"
fi

# The pipeline and CI files review, verify and merge the PR, so a fix may not change them. This
# runs before any library is loaded from the worktree, and counts every file a commit touched
# (also one changed and changed back), the net change and anything uncommitted.
GUARD_PATHS=(.conductor .github)
guarded=$({ git log --no-renames --format= --name-only "${HEAD_SHA}..HEAD" -- "${GUARD_PATHS[@]}" \
  && git diff --no-renames --name-only "${HEAD_SHA}" -- "${GUARD_PATHS[@]}" \
  && git ls-files --others --exclude-standard -- "${GUARD_PATHS[@]}"; } | awk 'NF' | sort -u | paste -sd ',' - | sed 's/,/, /g') \
  || fail "could not list the files the fix changed"
[ -z "${guarded}" ] || refuse "the fix changes pipeline or CI files (${guarded}); a person must fix it"

# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
# shellcheck source=lib-git-retry.sh
source "$(lib_path lib-git-retry.sh)"
# shellcheck source=lib-trusted-review.sh
source "$(lib_path lib-trusted-review.sh)"
# shellcheck source=lib-dirty-tree.sh
source "$(lib_path lib-dirty-tree.sh)"
# shellcheck source=lib-check-text.sh
source "$(lib_path lib-check-text.sh)"

# check_commits — the safety checks over HEAD_SHA..HEAD; sets HEAD.
check_commits() {
  HEAD=$(git rev-parse HEAD) || fail "could not read HEAD"
  [ ! -f "$(git rev-parse --git-path MERGE_HEAD)" ] || refuse "the fix left a merge unfinished"
  git merge-base --is-ancestor "${HEAD_SHA}" HEAD 2>/dev/null \
    || refuse "the fix's head ${HEAD:0:7} does not descend from ${HEAD_SHA:0:7}"
  [ "${HEAD}" != "${HEAD_SHA}" ] || refuse "the fixing agent reported a fix but made no commit"
  [ -z "$(git rev-list --merges "${HEAD_SHA}..HEAD")" ] || refuse "the fix includes a merge commit"
  # The list is refuse's argument, so it is taken before refuse resets and cleans the checkout;
  # built inside refuse it would always be empty.
  [ -z "$(git status --porcelain)" ] || refuse "the fix left uncommitted changes: $(dirty_files)"
}

if [ "${STAGE}" = "check" ]; then
  PRIOR="${PRIOR_OUTPUT:-}"
  printf '%s' "${PRIOR}" | jq -e '(.fixed | type) == "boolean"' >/dev/null 2>&1 \
    || refuse "verification failed, and the fixing agent's report could not be read"
  if [ "$(printf '%s' "${PRIOR}" | jq -r '.fixed')" != "true" ]; then
    REASON=$(printf '%s' "${PRIOR}" | jq -r '(.reason // "unclear") | tostring')
    SUMMARY=$(printf '%s' "${PRIOR}" | jq -r '(.summary // "no reason given") | tostring')
    DECLINED="verification failed; the fixing agent made no fix (${REASON}): ${SUMMARY}"
    # A person's note already had its answer at the gate: every decline stops (header).
    [ -z "${PERSON_NOTE}" ] \
      || refuse "the fixing agent made no fix for the person's note at human_review (${REASON}): ${SUMMARY}"
    # A lone failed criterion the agent can't show either way goes to a person (header, #4171).
    UNVERIFIED=""
    if [ "$(printf '%s' "${PRIOR}" | jq -r '(.reason // "") | tostring | ascii_downcase | gsub("^\\s+|\\s+$"; "")')" = "unclear" ]; then
      UNVERIFIED=$(printf '%s' "${FIRST_VERIFICATION:-}" | jq -ce --arg why "${SUMMARY}" '
        def short($n): if length > $n then .[0:$n] + " [...]" else . end;
        select(type == "object"
          and (.failed_criteria | type) == "array" and (.failed_criteria | length) == 1
          and (.failed_criteria[0] | type) == "object"
          and (.failed_checks | type) == "array" and (.failed_checks | length) == 0
          and (.incomplete_checks | type) == "number" and .incomplete_checks == 0)
        | { criterion: ((.failed_criteria[0].criterion // "") | tostring),
            evidence: ((.failed_criteria[0].evidence // "") | tostring),
            reason: ($why | short(1000)) }
        | select(.criterion | test("\\S"))' 2>/dev/null) || UNVERIFIED=""
    fi
    [ -n "${UNVERIFIED}" ] || refuse "${DECLINED}"
    restore_head || refuse "${DECLINED}"
    emit "$(jq -nc --arg u "${UNVERIFIED}" '
      ($u | fromjson | .criterion | gsub("\\s+"; " ") | if length > 200 then .[0:200] + "…" else . end) as $c
      | {markers: ["accept_unverified"],
         context: "The fixing agent couldn\u0027t show whether criterion \u0027\($c)\u0027 holds (unclear); nothing was pushed, and a person is asked at human_review.",
         fix_report: "", unverified_criterion: $u}')"
  fi
  check_commits
  N=$(git rev-list --count "${HEAD_SHA}..HEAD")
  REPORT=$(printf '%s' "${PRIOR}" | jq -c '{
      fixes: [ (.fixes // []) | if type == "array" then .[] else empty end | select(type == "object") ],
      test_changes: [ (.test_changes // []) | if type == "array" then .[] else empty end | select(type == "object") ],
      summary: ((.summary // "") | tostring) }') || fail "could not read the fixing agent's fixes"
  FIX_COMMITS=$(git log --reverse --format='%H%x1f%s' "${HEAD_SHA}..HEAD" \
    | jq -Rsc '[split("\n")[] | select(length > 0) | split("\u001f") | {sha: .[0], subject: (.[1] // "")}]') \
    || fail "could not list the fix commits"
  emit "$(jq -nc --arg report "${REPORT}" --arg n "${N}" --arg head "${HEAD}" --arg commits "${FIX_COMMITS}" \
    '{markers: [], context: "The fix (\($n) commit(s), head \($head[0:7])) is safe to build and test.", fix_report: $report, fix_head: $head, fix_commits: $commits}')"
fi

# --- STAGE=push ---
check_commits
PR=$(gh_retry gh pr view "${PR_NUMBER}" --json headRefName,headRefOid) \
  || fail "could not read PR #${PR_NUMBER}"
HEAD_BRANCH=$(printf '%s' "${PR}" | jq -er '.headRefName') || fail "could not read PR #${PR_NUMBER}"
PR_HEAD=$(printf '%s' "${PR}" | jq -er '.headRefOid') || fail "could not read PR #${PR_NUMBER}"
# A push would restore commits that were force-pushed away, or bury new ones, while the fix ran.
[ "${PR_HEAD}" = "${HEAD_SHA}" ] || [ "${PR_HEAD}" = "${HEAD}" ] \
  || refuse "PR #${PR_NUMBER} changed while the fix was made (its head is ${PR_HEAD:0:7}); run verify-and-merge again"
PUSH_OUT=$(git_push_retry origin "HEAD:refs/heads/${HEAD_BRANCH}") \
  || fail "the fix after a failed verification is committed but the push failed: ${PUSH_OUT}"

# The comment: what was fixed, and why each changed test was wrong. Agent text: one line per
# table cell, with the separator escaped, and no HTML comment opener: the comment is posted as a
# trusted author, so one could forge a pipeline marker.
FIX_REPORT="${FIX_REPORT:-}"
if ! printf '%s' "${FIX_REPORT}" | jq -e 'type == "object"' >/dev/null 2>&1; then
  FIX_REPORT='{"unavailable":true}'
fi
COMMITS=$(git log --reverse --format='- `%h` %s' "${HEAD_SHA}..HEAD")
BODY_FILE=$(mktemp "${TMPDIR:-/tmp}/verification_fix.XXXXXX")
trap 'rm -f "${BODY_FILE}"' EXIT

OWNER_REPO=$(gh_retry gh repo view --json nameWithOwner -q .nameWithOwner) || fail "could not resolve the repository"
COMMENTS=$(gh_retry gh api --paginate "repos/${OWNER_REPO}/issues/${PR_NUMBER}/comments" | jq -cs 'add // []') \
  || fail "could not list the comments of PR #${PR_NUMBER}"

# A fix for a person's note links the gate's rejection comment (header). Only a trusted author's
# comment counts; one with the note's checksum first, else the newest rejection.
MARKER="<!-- conductor-verification-fix -->"
GATE_URL=""
if [ -n "${PERSON_NOTE}" ]; then
  MARKER="<!-- conductor-note-fix -->"
  NOTE_SUM=$(printf '%s' "${PERSON_NOTE}" | cksum | cut -d' ' -f1)
  GATE_URL=$(printf '%s' "${COMMENTS}" | jq -r --arg sum "${NOTE_SUM}" --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
    [ .[] | select(trusted_author($bots))
      | select((.body // "") | test("<!-- conductor-gate-answer run=[^ ]+ decision=rejected note=[0-9]+ -->")) ] as $rejected
    | (([ $rejected[] | select(.body | contains("decision=rejected note=" + $sum + " -->")) ] | last) // ($rejected | last))
    | (.html_url // "") | tostring') || GATE_URL=""
fi

printf '%s' "${FIX_REPORT}" | jq -r --arg head "${HEAD:0:7}" --arg was "${HEAD_SHA:0:7}" --arg commits "${COMMITS}" \
  --arg marker "${MARKER}" --arg note "${PERSON_NOTE}" --arg gate "${GATE_URL}" --arg pr "${PR_NUMBER}" '
  def inert: tostring | gsub("<!--"; "&lt;!--");
  def cell: inert | gsub("\r?\n"; " ") | gsub("\\|"; "\\|");
  $marker,
  (if $note == "" then
     "## verify-and-merge — Fix after a failed verification",
     "",
     "Head: `\($head)` (was `\($was)`). The fix was built and tested; the new commits are reviewed, and every criterion is verified again, before the merge."
   else
     "## verify-and-merge — Fix for the note at the gate",
     "",
     (if $gate == "" then "Fix for the note at the gate (#\($pr)): `\($head)`"
      else "Fix for the note on \($gate): `\($head)`" end),
     "",
     "Head: `\($head)` (was `\($was)`). The fix was built and tested; the new commits are reviewed, every criterion is verified again, and a person is asked at the gate again if a criterion still needs one, before the merge.",
     "",
     "Note:",
     "",
     # GitHub refuses a body over 65536 characters.
     ((if ($note | length) > 20000 then $note[0:20000] + "…" else $note end)
      | gsub("\r"; "") | gsub("<!--"; "&lt;!--") | split("\n")[] | "> " + .)
   end),
  "",
  (if ((.summary // "") | length) > 0 then (.summary | inert), "" else empty end),
  (if ((.fixes // []) | length) > 0 then
     "### Fixes", "", "| Failure | Change |", "| --- | --- |",
     (.fixes[] | "| \((.criterion // "") | cell) | \((.change // "") | cell) |"), ""
   else empty end),
  (if ((.test_changes // []) | length) > 0 then
     "### Tests changed", "", "Each test was changed because its own assumption was wrong:", "",
     "| Test | Why |", "| --- | --- |",
     (.test_changes[] | "| \((.file // "") | cell) | \((.why // "no reason given") | cell) |"), ""
   elif .unavailable then "The fixing agent\u0027s report is unavailable: check the commits for changed tests.", ""
   else "No test was changed.", "" end),
  "### Commits", "", ($commits | inert)
' > "${BODY_FILE}" || fail "could not write the fix comment"

# A resume must not post the same comment twice; only a trusted author's comment counts.
EXISTING=$(printf '%s' "${COMMENTS}" | jq --arg head "${HEAD:0:7}" --arg marker "${MARKER}" --arg bots "${TRUSTED_REVIEW_BOTS:-}" "$(trusted_author_jq)"'
  [ .[] | select((.body // "") | contains($marker))
    | select(trusted_author($bots))
    | select((.body // "") | contains("Head: `" + $head + "`")) ] | length') \
  || fail "could not list the comments of PR #${PR_NUMBER}"
if [ "${EXISTING}" -gt 0 ]; then
  echo "The fix comment for ${HEAD:0:7} is already on PR #${PR_NUMBER}; not posting another." >&2
else
  check_text_before_post "${OWNER_REPO}" "${BODY_FILE}" \
    || fail "pushed the fix but did not comment on PR #${PR_NUMBER}: the comment names a private registered repo (${CHECK_TEXT_MATCHES}); see docs/private-names.md"
  gh_retry gh pr comment "${PR_NUMBER}" --body-file "${BODY_FILE}" >/dev/null \
    || fail "pushed the fix but could not comment on PR #${PR_NUMBER}"
fi

FIXED_WHAT="the fix after a failed verification"
[ -z "${PERSON_NOTE}" ] || FIXED_WHAT="the fix for the person's note"
emit "$(jq -nc --arg head "${HEAD}" --arg since "${HEAD_SHA}" --arg what "${FIXED_WHAT}" \
  '{markers: [], context: "Pushed \($what) (new head \($head[0:7])); its commits are reviewed next.", head_sha: $head, rereview_since: $since}')"

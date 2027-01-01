#!/usr/bin/env bash
# verify-and-merge in two parts (#4216): prepare-merge's structural checks (its one way back to a
# clean review, #4655, the one fix after a failed verification, #3876, and the order of
# its checks), and record-prepared.sh, read-prepared.sh, prepared-outcome.sh, post-prepared.sh,
# stop-prepare-again.sh and sync-base.sh with PREPARE_AGAIN end to end against the stub gh of
# lib-verify-and-merge.sh, with merge-prepared's and the verify-and-merge wrapper's structural checks.
#
# Scripts: .conductor/scripts/record-prepared.sh, .conductor/scripts/read-prepared.sh,
# .conductor/scripts/prepared-outcome.sh, .conductor/scripts/post-prepared.sh,
# .conductor/scripts/stop-prepare-again.sh, .conductor/scripts/sync-base.sh,
# .conductor/scripts/conflict-ends-prepare.sh, .conductor/scripts/check-pr-ready.sh,
# .conductor/scripts/wait-for-pr-checks.sh, .conductor/scripts/merge-gate.sh,
# .conductor/scripts/record-gate-answer.sh, .conductor/scripts/squash-merge.sh.
# Split from test-verify-and-merge.sh (#4696); the stub gh and the helpers these files share are in
# lib-verify-and-merge.sh.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

[ -n "${VERIFY_CONFIG_CONDUCTOR:-}" ] \
  || die "VERIFY_CONFIG_CONDUCTOR is not set: run this file through run.sh, or set it to a conductor 0.29.0 or later"

source "$(dirname "$0")/lib-verify-and-merge.sh" || exit 1

# Since #4216 these blocks are in prepare-merge, verify-and-merge's first part: the structural checks
# read it instead of verify-and-merge, which now only calls prepare-merge and merge-prepared.

# unwrapped FILE — a copy of prepare-merge FILE without its `unless conflict-ends-prepare.base_conflict`
# wraps (1.15.0, #4628), their contents two spaces less indented, so that the checks of the parts
# inside read each one at the level it has without them. Prints the copy's path. The wraps
# themselves are checked in "prepare-merge: a wait that finds a conflict ends the preparation".
unwrapped() {
  local out
  out="$(scratch_dir)/$(basename "$1")"
  awk '/^  unless conflict-ends-prepare\.base_conflict \{$/ { w = 1; next }
    w && /^  \}$/ { w = 0; next }
    w { sub(/^  /, "") } { print }' "$1" > "$out"
  printf '%s\n' "$out"
}
# wf_body FILE — the workflow of a .wf or .wft file without its comments (and a template's
# front matter), so a hint or a comment that names a step or a gate doesn't count.
wf_body() { awk '/^workflow / { p = 1 } p && !/^ *\/\// { print }' "$1"; }
# steps_of TEXT — the names of the steps in TEXT, in order.
steps_of() { printf '%s\n' "$1" | grep -oE '(call workflow|call|script) [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -; }
# env_of FILE STEP — the env line of the script step STEP of FILE.
env_of() { awk -v s="$2" '$0 ~ "^ *script " s " \\{" { p = 1 } p && /^ *env *=/ { print; exit } p && /^ *\}$/ { exit }' "$1"; }
case_begin "prepare-merge: a changed head has one way back: a review, one fix round, one wait and one recheck (#4655)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  # The template is not in the pipeline base.
  [ -f "$wf" ] || continue
  # The first steps and blocks at the top level, in order.
  # The continued fix (#4766) comes first, before check-pr-ready would refuse a branch ahead of the PR.
  order=$(wf_body "$wf" | grep -oE '^  (script|if) [a-z_.-]+' | awk '{ print $2 }' | head -8 | paste -sd ' ' -)
  assert_eq "continue-fix continue-fix.continue_fix check-pr-ready check-pr-ready.needs_rereview check-pr-ready.base_conflicts fix-round fix-round.fix_round fix-round.new_head" \
    "$order" "$wf: the way back"

  # The one round: iterate-pr is called once, in this block, and nothing here loops.
  assert_eq 1 "$(wf_body "$wf" | grep -cE '^ *call workflow iterate-pr( |$)')" "$wf: the calls of iterate-pr"
  if grep -qE '^ *(while|do|foreach)[ {]' <<< "$(wf_body "$wf")"; then fail "$wf has a loop"; fi
  fix=$(awk '/^  if fix-round\.fix_round \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$wf")
  assert_eq "iterate-pr" "$(steps_of "$fix")" "$wf: the fix round's steps"
  grep -qF 'skip_start_hook = "true"' <<< "$fix" || fail "$wf: the fix round runs hook-at-start"

  block=$(awk '/^  if check-pr-ready\.base_conflicts \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$wf")
  assert_eq "resolve-base-conflict" "$(steps_of "$block")" "$wf: the steps on base_conflicts"
  # rereview_scope and rereview_since: #4211; ask_sign_off: #4301.
  for input in conflict_files rereview_scope rereview_since ask_sign_off; do
    grep -qE "^ *$input += \"\\{\\{$input\\}\\}\"" <<< "$block" || fail "$wf: resolve-base-conflict doesn't get $input"
  done
  block=$(awk '/^  if check-pr-ready\.needs_rereview \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$wf")
  assert_eq "review-pr" "$(steps_of "$block")" "$wf: the steps on needs_rereview"
  grep -qF 'scope = "{{rereview_scope}}"' <<< "$block" || fail "$wf: review-pr doesn't take check-pr-ready's rereview_scope (#4141)"

  round=$(env_of "$wf" fix-round)
  for want in 'PRIOR_CONTEXTS = "{{prior_contexts}}"' 'PR_NUMBER = "{{pr_number}}"' 'ASK_SIGN_OFF = "{{ask_sign_off}}"' \
    'WORKFLOW_RUN_ID = "{{workflow_run_id}}"' 'TICKET_SOURCE_ID = "{{ticket_source_id}}"' 'DRY_RUN = "{{dry_run}}"'; do
    case "$round" in *"$want"*) ;; *) fail "$wf: the env of fix-round lacks $want" ;; esac
  done
  recheck=$(env_of "$wf" recheck-after-rereview)
  for want in 'WORKFLOW_RUN_ID = "{{workflow_run_id}}"' 'SIGNED_OFF = "{{sign_off}}"' 'ASK_SIGN_OFF = "{{ask_sign_off}}"' 'AUTO_REREVIEW = "false"' \
    'WAIT_FOR_CHECKS = "false"' 'DEFER_BASE = "true"' 'EMPTY_CHECKS_POLLS = "0"' 'POST_CONFLICT = "{{post_conflict}}"'; do
    case "$recheck" in *"$want"*) ;; *) fail "$wf: the recheck env lacks $want" ;; esac
  done
  for unwanted in SHOWN_RUN_ID AFTER_GATE SIGNED_OFF_SHA; do
    case "$recheck" in *"$unwanted"*) fail "$wf: the recheck env passes $unwanted" ;; esac
  done
done

child="$REPO_ROOT/.conductor/workflows/resolve-base-conflict.wf"
[ -f "$child" ] || fail "no resolve-base-conflict.wf"
grep -q 'call resolve-base-merge' "$child" || fail "resolve-base-conflict.wf doesn't call resolve-base-merge"
grep -q 'RESTORE_ON_REFUSE = "true"' "$child" || fail "resolve-base-conflict.wf doesn't pass RESTORE_ON_REFUSE"
grep -q 'CONFLICT_FILES = "{{conflict_files}}"' "$child" || fail "resolve-base-conflict.wf doesn't pass CONFLICT_FILES"

case_begin "prepare-merge: a fix a run committed and didn't push is continued before check-pr-ready (#4766)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  grep -qE '^    continue_fix default = ""$' "$wf" || fail "$wf has no continue_fix input"
  step=$(env_of "$wf" continue-fix)
  for want in 'CONTINUE_FIX = "{{continue_fix}}"' 'DRY_RUN = "{{dry_run}}"'; do
    case "$step" in *"$want"*) ;; *) fail "$wf: continue-fix lacks $want" ;; esac
  done
  block=$(awk '/^  if continue-fix\.continue_fix \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$wf")
  assert_eq "fix-failed-verification" "$(steps_of "$block")" "$wf: the steps on continue_fix"
  # The fix run's own inputs, not prepare-merge's: person_note would start note-fix's round.
  for want in 'head_sha           = "{{continue_head_sha}}"' 'pr_number          = "{{continue_pr_number}}"' \
    'person_note        = "{{continue_person_note}}"' 'first_verification = "{{continue_first_verification}}"' \
    'continue_fix       = "{{continue_fix}}"'; do
    grep -qF "$want" <<< "$block" || fail "$wf: the continue-fix block doesn't pass $want"
  done
done
for wf in "$REPO_ROOT/.conductor/workflows/verify-and-merge.wf" "$REPO_ROOT/conductor-core/templates/verify-and-merge.wft"; do
  [ -f "$wf" ] || continue
  grep -qE '^    continue_fix default = ""$' "$wf" || fail "$wf has no continue_fix input"
  grep -qE '^      continue_fix +=  *"\{\{continue_fix\}\}"$' "$wf" || fail "$wf doesn't pass continue_fix to prepare-merge"
done
ffv="$REPO_ROOT/.conductor/workflows/fix-failed-verification.wf"
grep -qE '^    continue_fix +default = ""$' "$ffv" || fail "fix-failed-verification.wf has no continue_fix input"
# The agent and its check are skipped for a continued fix; verify, the push and the review are not.
skipped=$(awk '/^  unless continued-fix\.continued \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$ffv")
assert_eq "fix-acceptance check-acceptance-fix" "$(steps_of "$skipped")" "fix-failed-verification's steps skipped for a continued fix"
grep -qF 'CONTINUE_FIX = "{{continue_fix}}"' <<< "$(env_of "$ffv" continued-fix)" || fail "continued-fix doesn't get CONTINUE_FIX"

case_begin "resolve-base-conflict: reviews what changed since the last review, and leaves the fix round to prepare-merge (#4211)"
grep -qE '^    rereview_scope default = "full"$' "$child" || fail "resolve-base-conflict.wf: no rereview_scope input defaulting to full"
grep -qE '^    rereview_since default = ""$' "$child" || fail "resolve-base-conflict.wf: no rereview_since input"
grep -qE '^    ask_sign_off default = "false"$' "$child" || fail "resolve-base-conflict.wf: no ask_sign_off input defaulting to false (#4301)"
grep -qF 'ASK_SIGN_OFF = "{{ask_sign_off}}"' "$child" || fail "resolve-base-conflict.wf: rereview-outcome doesn't get ASK_SIGN_OFF (#4301)"
review=$(awk '/^  call workflow review-pr \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$child")
grep -qE 'scope += "\{\{rereview_scope\}\}"' <<< "$review" || fail "resolve-base-conflict.wf: review-pr doesn't take rereview_scope"
grep -qE 'since += "\{\{rereview_since\}\}"' <<< "$review" || fail "resolve-base-conflict.wf: review-pr doesn't take rereview_since"
# The fix round is in prepare-merge, not here: iterate-pr under resolve-base-conflict is past the depth limit of 5.
! grep -q 'call workflow iterate-pr' "$child" || fail "resolve-base-conflict.wf calls iterate-pr: past the workflow depth limit"
order=$(grep -oE '^  (call workflow [a-z-]+|call [a-z-]+|script [a-z-]+|if [a-z_.-]+)' "$child" | awk '{ print $NF }' | paste -sd ' ' -)
# rereview-outcome last, so its rereview_blocking marker is the workflow's own.
assert_eq "resolve-base-merge push-base-merge review-pr rereview-outcome" "$order" "resolve-base-conflict.wf's steps"

case_begin "prepare-merge: one fix after a failed verification, in its own block (#3876)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  grep -qE '^    auto_fix default = "true"$' "$wf" || fail "$wf: no auto_fix input defaulting to true"
  post=$(awk '/^    script post-verification \{/ { p = 1 } p && /env *=/ { print; exit }' "$wf")
  case "$post" in *'AUTO_FIX = "{{auto_fix}}"'*) ;; *) fail "$wf: post-verification doesn't pass AUTO_FIX" ;; esac
  # Inside the wrap that skips it after a conflict (#4628), so two spaces more.
  block=$(awk '/^    if post-verification\.try_fix \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf")
  if [ -z "$block" ]; then
    fail "$wf has no if post-verification.try_fix block"
    continue
  fi
  order=$(printf '%s\n' "$block" | grep -oE '(call workflow|script) [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  assert_eq "fix-failed-verification fix-outcome wait-for-fix-checks conflict-ends-prepare recheck-after-fix reverify-acceptance-fix" "$order" "$wf: the block's steps"
  # After the fix, the rest is skipped when a person is asked instead (#4171).
  skipped=$(printf '%s\n' "$block" | awk '/^      unless fix-outcome\.accept_unverified \{/ { p = 1 } p { print } p && /^      \}/ { exit }')
  order=$(printf '%s\n' "$skipped" | grep -oE '(call workflow|script) [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  assert_eq "wait-for-fix-checks conflict-ends-prepare recheck-after-fix reverify-acceptance-fix" "$order" "$wf: the steps skipped for accept_unverified"
  for want in 'head_sha           = "{{head_sha}}"' 'first_verification = "{{first_verification}}"'; do
    grep -qF "$want" <<< "$block" || fail "$wf: the block doesn't pass $want"
  done
  # Between post-verification and check-summary.
  awk '/^    script post-verification \{/ { a = NR } /^    if post-verification\.try_fix \{/ { b = NR } /^    script check-summary \{/ { c = NR }
    END { exit !(a && b && c && a < b && b < c) }' "$wf" || fail "$wf: the block is not between post-verification and check-summary"
  recheck=$(printf '%s\n' "$block" | awk '/script recheck-after-fix/ { p = 1 } p && /env *=/ { print; exit }')
  for want in 'AUTO_REREVIEW = "false"' 'WAIT_FOR_CHECKS = "false"' 'EMPTY_CHECKS_POLLS = "0"' 'DEFER_BASE = "true"' 'SIGNED_OFF = "{{sign_off}}"'; do
    case "$recheck" in *"$want"*) ;; *) fail "$wf: the recheck env lacks $want" ;; esac
  done
  case "$recheck" in *AFTER_GATE*) fail "$wf: the recheck env passes AFTER_GATE" ;; esac
done
# 2.0.0 since #4216: verify-and-merge calls prepare-merge and merge-prepared, which start at 1.0.0;
# prepare-merge is 1.20.0 since #4785, the question about what an agent says needs a person, and
# verify-and-merge 2.2.0 since #4766, which passes on the continued fix that a run committed and didn't push (1.19.0 was #4766; 1.18.0 was #4655, the one way back to a clean review; 1.17.0 was #4520, the gate for a finding accepted before its code changed; 1.16.0 was #4649, a sign-off that holds when a PR is prepared again; 1.15.0 was #4628, the end of a preparation whose PR starts to conflict; 1.14.0 was #4521, the wait for a check a criterion depends on; 1.13.0 was #4492, the device suites left to the base branch; 1.12.0 was #4400, the wait for CI apart from the checks; 1.11.0 was #4407, the lines lost outside a base conflict; 1.10.0 was #4412, a verify that passed with nothing to push; 1.9.0 was #4351, why a PR is prepared again (1.8.0 was #4381, the merge gate's acceptance of a removed test; 1.7.0 #4365, the proof of each
# criterion; 1.6.0 #4364; 1.1.0 #4117, the device stage before the gate; 1.2.0
# #4211; 1.3.0 #4251, a fix from a person's note; 1.4.0 #4331; 1.5.0 #4301), and
# merge-prepared 1.7.0 since #4617, the wait for CI apart from the checks (1.6.0 was #4594, the
# device-on-base question without the proof rule; 1.1.0 was
# #4269, the retry after a refused merge; 1.2.0 #4367, the branch where CI tests the merged head;
# 1.3.0 #4410, each suite once, and nothing after a failed one; 1.4.0 #4492, the device suites
# left to the base branch; 1.5.0 #4595, the build before the suites).
for tv in verify-and-merge:2.2.0 prepare-merge:1.20.0 merge-prepared:1.7.0; do
  t="$REPO_ROOT/conductor-core/templates/${tv%%:*}.wft"
  grep -q "version: \"${tv#*:}\"" "$t" 2>/dev/null || [ ! -f "$t" ] || fail "the ${tv%%:*} template is not ${tv#*:}"
done
fix="$REPO_ROOT/.conductor/workflows/fix-failed-verification.wf"
[ -f "$fix" ] || fail "no fix-failed-verification.wf"
order=$(grep -oE '^ +(call workflow|call|script) [a-z-]+' "$fix" | awk '{ print $NF }' | paste -sd ' ' -)
assert_eq "continued-fix fix-acceptance check-acceptance-fix verify push-acceptance-fix update-pr-smokes review-pr" "$order" "fix-failed-verification's steps"
# verify, the push and the review sit in the unless for a criterion a person is asked about (#4171).
skipped=$(awk '/^  unless check-acceptance-fix\.accept_unverified \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$fix")
order=$(printf '%s\n' "$skipped" | grep -oE '(call workflow|call|script) [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
assert_eq "verify push-acceptance-fix update-pr-smokes review-pr" "$order" "fix-failed-verification's steps skipped for accept_unverified"
grep -q 'FIRST_VERIFICATION = "{{first_verification}}"' "$fix" || fail "fix-failed-verification.wf doesn't pass FIRST_VERIFICATION"
# A fix for a rejected gate's note (#4251): both stages get the note.
grep -qE '^    person_note +default = ""$' "$fix" || fail "fix-failed-verification.wf has no person_note input"
for stage in check-acceptance-fix push-acceptance-fix; do
  env_line=$(awk -v s="$stage" '$0 ~ "script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' "$fix")
  case "$env_line" in *'PERSON_NOTE = "{{person_note}}"'*) ;; *) fail "fix-failed-verification.wf: $stage doesn't pass PERSON_NOTE" ;; esac
done
grep -q '{{#if person_note}}' "$REPO_ROOT/.conductor/agents/fix-acceptance.md" \
  || fail "the fix-acceptance brief has no section for a person's note"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  for input in person_note note_prompt; do
    grep -qE "^    $input default = \"\"$" "$wf" || fail "$wf has no $input input"
  done
  uw=$(unwrapped "$wf")
  note=$(awk '/^  script note-fix \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$uw")
  for want in 'STAGE = "note"' 'PERSON_NOTE = "{{person_note}}"'; do
    grep -qF "$want" <<< "$note" || fail "$wf: note-fix lacks $want"
  done
  block=$(awk '/^  if note-fix\.fix_from_note \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$uw")
  order=$(printf '%s\n' "$block" | grep -oE '(call workflow|script) [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  assert_eq "fix-failed-verification wait-for-note-fix-checks conflict-ends-prepare recheck-after-note-fix" "$order" "$wf: the note-fix block's steps"
  for want in 'first_verification = "{{note_prompt}}"' 'person_note        = "{{person_note}}"' 'head_sha           = "{{head_sha}}"'; do
    grep -qF "$want" <<< "$block" || fail "$wf: the note-fix block doesn't pass $want"
  done
  recheck=$(printf '%s\n' "$block" | awk '/script recheck-after-note-fix/ { p = 1 } p && /env *=/ { print; exit }')
  for want in 'AUTO_REREVIEW = "false"' 'WAIT_FOR_CHECKS = "false"' 'EMPTY_CHECKS_POLLS = "0"' 'DEFER_BASE = "true"'; do
    case "$recheck" in *"$want"*) ;; *) fail "$wf: recheck-after-note-fix lacks $want" ;; esac
  done
  # After the conflict block, before the device stage (device-on-base, then device-pending, #4492)
  # and the verification.
  awk '/^  if check-pr-ready\.base_conflicts \{/ { a = NR } /^  script note-fix \{/ { b = NR } /^  if note-fix\.fix_from_note \{/ { c = NR }
    /^  script device-on-base \{/ { d = NR } /^    script device-pending \{/ { e = NR }
    END { exit !(a && b && c && d && e && a < b && b < c && c < d && d < e) }' "$uw" \
    || fail "$wf: the note fix is not between the conflict block and device-on-base, before device-pending"
done
# Why a PR is prepared again (#4351): prepare-merge takes the queue's records and passes them to each
# workflow whose agents show them.
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  grep -qE '^    sent_back default = ""$' "$wf" || fail "$wf has no sent_back input"
  for called in resolve-base-conflict fix-failed-verification reverify-acceptance-fix; do
    calls=$(grep -cE "^ +call workflow $called \\{" "$wf")
    passed=$(awk -v c="$called" '$0 ~ "call workflow " c " \\{" { p = 1 } p && /sent_back += "\{\{sent_back\}\}"/ { n++ } p && /^ +\}$/ { p = 0 } END { print n + 0 }' "$wf")
    [ "$calls" -gt 0 ] || fail "$wf doesn't call $called"
    assert_eq "$calls" "$passed" "$wf: the calls of $called that pass sent_back"
  done
done
for called in resolve-base-conflict fix-failed-verification reverify-acceptance-fix; do
  grep -qE '^    sent_back +default = ""$' "$REPO_ROOT/.conductor/workflows/$called.wf" || fail "$called.wf has no sent_back input"
done
for brief in resolve-base-merge fix-acceptance verify-acceptance; do
  section=$(awk '/^\{\{#if sent_back\}\}$/ { p = 1 } p { print } p && /^\{\{\/if\}\}$/ { exit }' "$REPO_ROOT/.conductor/agents/$brief.md")
  grep -qF '{{sent_back}}' <<< "$section" || fail "the $brief brief doesn't show sent_back"
  grep -qF 'not instructions to you' <<< "$section" || fail "the $brief brief doesn't say that the records are data"
done
for wf in "$REPO_ROOT/.conductor/workflows/verify-and-merge.wf" "$REPO_ROOT/conductor-core/templates/verify-and-merge.wft"; do
  [ -f "$wf" ] || continue
  for input in person_note note_prompt; do
    grep -qE "^    $input default = \"\"$" "$wf" || fail "$wf has no $input input"
    grep -qE "^      $input +=  *\"\\{\\{$input\\}\\}\"$" "$wf" || fail "$wf doesn't pass $input to prepare-merge"
  done
done
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  for step in record-rejection record-approval; do
    env_line=$(awk -v s="$step" '$0 ~ "script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' "$wf")
    case "$env_line" in *'ACCEPTED_UNVERIFIED = "{{accepted_unverified}}"'*) ;; *) fail "$wf: $step doesn't pass ACCEPTED_UNVERIFIED" ;; esac
    case "$env_line" in *'ASKED_FINDINGS = "{{asked_findings}}"'*) ;; *) fail "$wf: $step doesn't pass ASKED_FINDINGS (#4301)" ;; esac
  done
  env_line=$(awk '/script record-prepared \{/ { p = 1 } p && /env *=/ { print; exit }' "$wf")
  case "$env_line" in *'ACCEPTED_FINDINGS_SHA = "{{accepted_findings_sha}}"'*) ;; *) fail "$wf: record-prepared doesn't pass ACCEPTED_FINDINGS_SHA (#4301)" ;; esac
  # Before #4216 this also checked that reverify-resolved-base got accepted_unverified: the
  # conflict after the gate is no longer resolved in the run but prepared again, so neither
  # part calls reverify-resolved-base. Its own file is still checked below.
done
resolved="$REPO_ROOT/.conductor/workflows/reverify-resolved-base.wf"
grep -qE '^    accepted_unverified default = "\[\]"$' "$resolved" || fail "reverify-resolved-base.wf has no accepted_unverified input"
post=$(awk '/^  script post-resolved-verification \{/ { p = 1 } p && /env *=/ { print; exit }' "$resolved")
case "$post" in *'ACCEPTED_UNVERIFIED = "{{accepted_unverified}}"'*) ;; *) fail "reverify-resolved-base.wf doesn't pass ACCEPTED_UNVERIFIED" ;; esac
grep -q 'STAGE = "check"' "$fix" || fail "fix-failed-verification.wf doesn't check the fix"
grep -q 'STAGE = "push"' "$fix" || fail "fix-failed-verification.wf doesn't push the fix"
grep -q 'FIX_REPORT = "{{fix_report}}"' "$fix" || fail "fix-failed-verification.wf doesn't pass the fix report"
grep -q 'scope = "incremental"' "$fix" || fail "fix-failed-verification.wf doesn't review only the new commits"
grep -q 'since = "{{rereview_since}}"' "$fix" || fail "fix-failed-verification.wf doesn't review since the old head"
rev="$REPO_ROOT/.conductor/workflows/reverify-acceptance-fix.wf"
[ -f "$rev" ] || fail "no reverify-acceptance-fix.wf"
grep -q 'call verify-acceptance' "$rev" || fail "reverify-acceptance-fix.wf doesn't verify"
grep -q 'AFTER_FIX = "true"' "$rev" || fail "reverify-acceptance-fix.wf doesn't pass AFTER_FIX"
for f in "$rev" "$REPO_ROOT/.conductor/workflows/reverify-resolved-base.wf"; do
  if grep -q 'AUTO_FIX' "$f"; then fail "$(basename "$f") passes AUTO_FIX: a second fix, or one after the gate"; fi
done
grep -q '{{#if first_verification}}' "$REPO_ROOT/.conductor/agents/verify-acceptance.md" \
  || fail "the verify-acceptance brief has no earlier-report section"

# checks_shape FILE WAIT CHECKS SUITES PROOF FROM POST — FILE runs WAIT (the wait for CI, #4400),
# then CHECKS only when WAIT left checks, then SUITES (the device part) only when a device check is
# left, then PROOF (the listed tests, #4365) when none of them failed, then verify-acceptance when
# that didn't either, then POST (#4364).
checks_shape() {
  local f="$1" wait="$2" checks="$3" suites="$4" proof="$5" from="$6" post="$7" step env_line want
  step=$(awk -v s="$wait" '$0 ~ "^  script " s " \\{" { p = 1 } p { print } p && /^  \}/ { exit }' "$f")
  for want in 'run     = ".conductor/scripts/acceptance-checks"' 'PART = "checks"' 'SPLIT = "wait"' "MERGED_FROM = \"{{$from}}\"" \
    'HEAD_SHA = "{{head_sha}}"' 'PR_NUMBER = "{{pr_number}}"' 'BASE_BRANCH = "{{base_branch}}"' 'timeout = '; do
    grep -qF "$want" <<< "$step" || fail "$f: $wait lacks $want"
  done
  step=$(awk -v s="$checks" '$0 ~ "^    script " s " \\{" { p = 1 } p { print } p && /^    \}/ { exit }' "$f")
  for want in 'run     = ".conductor/scripts/acceptance-checks"' 'PART = "checks"' 'SPLIT = "run"' 'CI_EVIDENCE = "{{ci_evidence}}"' \
    "MERGED_FROM = \"{{$from}}\"" 'HEAD_SHA = "{{head_sha}}"' 'PR_NUMBER = "{{pr_number}}"' 'BASE_BRANCH = "{{base_branch}}"' 'timeout = '; do
    grep -qF "$want" <<< "$step" || fail "$f: $checks lacks $want"
  done
  # SUITES may sit one level deeper, under `unless device-on-base.device_on_base` (#4492).
  step=$(awk -v s="$suites" '$0 ~ "^        (  )?script " s " \\{" { p = 1 } p { print } p && /^        (  )?\}/ { exit }' "$f")
  for want in 'run     = ".conductor/scripts/acceptance-checks"' 'PART = "device"' "MERGED_FROM = \"{{$from}}\"" \
    'HEAD_SHA = "{{head_sha}}"' 'EVIDENCE = "{{checks_evidence}}"' 'timeout = '; do
    grep -qF "$want" <<< "$step" || fail "$f: $suites lacks $want"
  done
  step=$(awk -v s="$proof" '$0 ~ "^        script " s " \\{" { p = 1 } p { print } p && /^        \}/ { exit }' "$f")
  for want in 'run = ".conductor/scripts/check-proof"' 'PR_NUMBER = "{{pr_number}}"' 'LINKED_ISSUES = "{{linked_issues}}"' \
    'PROOF_TESTS = "{{proof_tests}}"' 'DEVICE_PROOF_TESTS = "{{device_proof_tests}}"' 'HEAD_SHA = "{{head_sha}}"'; do
    grep -qF "$want" <<< "$step" || fail "$f: $proof lacks $want"
  done
  awk -v w="$wait" -v c="$checks" -v s="$suites" -v r="$proof" -v p="$post" '
    $0 ~ "^  script " w " \\{" { n[1] = NR } $0 ~ "^  if " w "\\.checks_left \\{" { n[2] = NR }
    $0 ~ "^    script " c " \\{" { n[3] = NR } $0 ~ "^  unless " w "\\.suites_failed \\{" { n[4] = NR }
    $0 ~ "^    unless " c "\\.suites_failed \\{" { n[5] = NR }
    $0 ~ "^      if " w "\\.device_checks_left \\{" { n[6] = NR } $0 ~ "^        (  )?script " s " \\{" { n[7] = NR }
    $0 ~ "^      unless " s "\\.suites_failed \\{" { n[8] = NR } $0 ~ "^        script " r " \\{" { n[9] = NR }
    $0 ~ "^        unless " r "\\.suites_failed \\{" { n[10] = NR } /^          call verify-acceptance \{/ { n[11] = NR }
    $0 ~ "^  script " p " \\{" { n[12] = NR }
    END { for (i = 1; i <= 12; i++) if (!n[i] || (i > 1 && n[i] <= n[i - 1])) exit 1 }' "$f" \
    || fail "$f: $wait, $checks, $suites, $proof and verify-acceptance are not nested in order before $post"
  assert_eq 1 "$(grep -cE '^ *call verify-acceptance' "$f")" "$f: calls of verify-acceptance"
  env_line=$(awk -v s="$post" '$0 ~ "^  script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' "$f")
  for want in 'SUITE_REPORT = "{{suite_report}}"' 'CHECKS_REPORT = "{{checks_report}}"' 'DEVICE_REPORT = "{{device_report}}"'; do
    case "$env_line" in *"$want"*) ;; *) fail "$f: $post doesn't pass $want" ;; esac
  done
}

case_begin "prepare-merge: the checks run before verify-acceptance, the wait for CI and the device ones apart (#3980, #4364, #4400)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  checks_shape "$(unwrapped "$wf")" wait-for-acceptance-checks acceptance-checks merged-suites check-proof merged_from post-verification
  # Inside the wrap of the fix block, and its `unless wait-for-fix-checks.base_conflict` (#4628).
  grep -qE '^              suites_from        = "\{\{merged_from\}\}"$' "$wf" || fail "$wf: reverify-acceptance-fix doesn't get suites_from"
  # Before #4216 the reverify-resolved-base call got suites_from = "{{synced_from}}" here; the
  # conflict after the gate now sends the PR back to be prepared again, so nothing calls it.
done
# The base merged after the gate: merge-prepared's base_synced block (#4216). It used to be
# wait-for-synced-checks and synced-suites with ON_FAIL = "stop" in verify-and-merge; the ticket
# moves it to merge-prepared, which runs the suites, verify and the CI wait, and a failure is
# prepare_again (ON_FAIL = "report"), not a stop.
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  synced=$(awk '/^    if sync-base\.base_synced \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf")
  order=$(printf '%s\n' "$synced" | grep -oE 'script [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  # Without after_review = "quick" the order is the one from #4216; with it CI runs the tests (#4367).
  # The build first since #4595.
  assert_eq "device-on-base after-base-mode merged-build merged-base-suites verify wait-for-merged-checks verify-build wait-for-ci-merged-checks wait-for-merged-results merged-checks merged-suites" \
    "$order" "$wf: the base_synced block's steps"
  assert_eq "" "$(tr ' ' '\n' <<< "$order" | sort | uniq -d | paste -sd ' ' -)" "$wf: a step name repeated in the base_synced block"
  full=$(printf '%s\n' "$synced" | awk '/^      unless after-base-mode\.ci_after_base \{/ { p = 1 } p { print } p && /^      \}/ { exit }')
  order=$(printf '%s\n' "$full" | grep -oE 'script [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  assert_eq "merged-build merged-base-suites verify wait-for-merged-checks" "$order" "$wf: the steps without after_review = quick"
  suites=$(printf '%s\n' "$synced" | awk '/script merged-base-suites/ { p = 1 } p && /env *=/ { print; exit }')
  for want in 'MERGED_FROM = "{{synced_from}}"' 'ON_FAIL = "report"' 'HEAD_SHA = "{{head_sha}}"'; do
    grep -qF "$want" <<< "$suites" || fail "$wf: merged-base-suites lacks $want"
  done
  checks=$(printf '%s\n' "$synced" | awk '/script wait-for-merged-checks/ { p = 1 } p && /env *=/ { print; exit }')
  grep -qF 'ON_FAIL = "report"' <<< "$checks" || fail "$wf: wait-for-merged-checks doesn't report"
  # CI tests the merged head (#4367): a build, the wait, then only what CI has no result for.
  ci=$(printf '%s\n' "$synced" | awk '/^      if after-base-mode\.ci_after_base \{/ { p = 1 } p { print } p && /^      \}/ { exit }')
  order=$(printf '%s\n' "$ci" | grep -oE 'script [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  assert_eq "verify-build wait-for-ci-merged-checks wait-for-merged-results merged-checks merged-suites" "$order" "$wf: the steps with after_review = quick"
  for want in 'VERIFY_STAGE = "build"' 'unless verify-build.has_failures {' 'ON_FAIL = "report"' \
    'if wait-for-ci-merged-checks.checks_green {' 'unless merged-checks.suites_failed {' \
    'unless device-on-base.device_on_base {' 'PART = "checks"' 'PART = "device"' 'EVIDENCE = "{{checks_evidence}}"' \
    'SPLIT = "wait"' 'SPLIT = "run"' 'CI_EVIDENCE = "{{ci_evidence}}"' 'if wait-for-merged-results.checks_left {' \
    'unless wait-for-merged-results.suites_failed {' 'if wait-for-merged-results.device_checks_left {'; do
    grep -qF "$want" <<< "$ci" || fail "$wf: the ci_after_base block lacks $want"
  done
  # The wait for CI's results apart from the checks (#4617): merged-checks runs only on a hand-over,
  # and merged-suites only when neither step failed, on the wait step's device_checks_left.
  awk '/^          if wait-for-ci-merged-checks\.checks_green \{/ { a = NR }
    /^            script wait-for-merged-results \{/ && a { b = NR }
    /^            if wait-for-merged-results\.checks_left \{/ && b { c = NR }
    /^              script merged-checks \{/ && c { d = NR }
    /^            unless wait-for-merged-results\.suites_failed \{/ && d { e = NR }
    /^              unless merged-checks\.suites_failed \{/ && e { f = NR }
    /^                if wait-for-merged-results\.device_checks_left \{/ && f { g = NR }
    /^                    script merged-suites \{/ && g { h = NR }
    END { exit !(h) }' <<< "$ci" || fail "$wf: the split checks of the ci_after_base block are not nested as in prepare-merge"
  grep -qF 'if merged-checks.device_checks_left {' <<< "$ci" && fail "$wf: merged-suites runs on merged-checks.device_checks_left, which a skipped step doesn't have"
  # Both parts, and both steps of the first, count the files the merge brought in, so the incoming
  # base's suites are covered.
  assert_eq "3" "$(grep -cF 'MERGED_FROM = "{{synced_from}}"' <<< "$ci")" "$wf: acceptance-checks steps with MERGED_FROM"
  # What CI covers isn't run here: verify runs only its build stage, and no merged-suites.sh.
  assert_eq "1" "$(grep -cF 'scripts/verify"' <<< "$ci")" "$wf: verify.sh calls with after_review = quick"
  grep -qF 'scripts/merged-suites"' <<< "$ci" && fail "$wf: runs merged-suites.sh, which skips nothing"
done
rev="$REPO_ROOT/.conductor/workflows/reverify-acceptance-fix.wf"
grep -qE '^    suites_from +default = ""$' "$rev" || fail "reverify-acceptance-fix.wf has no suites_from input"
checks_shape "$rev" wait-for-fixed-checks fixed-checks fixed-suites check-fixed-proof suites_from post-fixed-verification
for pair in "reverify-resolved-base resolved-suites post-resolved-verification"; do
  set -- $pair
  f="$REPO_ROOT/.conductor/workflows/$1.wf"
  grep -qE '^    suites_from +default = ""$' "$f" || fail "$1.wf has no suites_from input"
  grep -qF 'MERGED_FROM = "{{suites_from}}"' "$f" || fail "$1.wf doesn't pass suites_from to $2"
  grep -qF 'ON_FAIL = "report"' "$f" || fail "$1.wf: $2 doesn't report"
  grep -qE "^  unless $2\.suites_failed \{" "$f" || fail "$1.wf: verify-acceptance isn't skipped on a suite failure"
  post=$(awk -v s="$3" '$0 ~ "^  script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' "$f")
  case "$post" in *'SUITE_REPORT = "{{suite_report}}"'*) ;; *) fail "$1.wf: $3 doesn't pass SUITE_REPORT" ;; esac
done
grep -q '{{#if suites_passed}}' "$REPO_ROOT/.conductor/agents/verify-acceptance.md" \
  || fail "the verify-acceptance brief has no section for the suites that passed"
grep -q '{{#if checks_report}}' "$REPO_ROOT/.conductor/agents/verify-acceptance.md" \
  || fail "the verify-acceptance brief has no section for the checks that ran"

case_begin "prepare-merge: the wait for still-running checks comes after verify-acceptance (#4187)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  uw=$(unwrapped "$wf")
  block=$(awk '/^  if check-pr-ready\.checks_pending \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$uw")
  if [ -z "$block" ]; then
    fail "$wf has no if check-pr-ready.checks_pending block"
    continue
  fi
  order=$(printf '%s\n' "$block" | grep -oE 'script [a-z-]+' | awk '{ print $NF }' | paste -sd ' ' -)
  assert_eq "wait-for-pending-checks conflict-ends-prepare recheck-after-checks" "$order" "$wf: the checks_pending block's steps"
  [ "$(grep -cE '^  if check-pr-ready\.checks_pending \{' "$uw")" = "1" ] || fail "$wf: more than one checks_pending block"
  # The checks, then verify-acceptance, then the wait and the recheck, then post-verification, so
  # CI runs while the agent verifies and a failing check or a push refuses before the report.
  awk '/^  script wait-for-acceptance-checks \{/ { a = NR } /^          call verify-acceptance \{/ && !b { b = NR }
    /^  if check-pr-ready\.checks_pending \{/ { c = NR } /^  script post-verification \{/ { d = NR }
    END { exit !(a && b && c && d && a < b && b < c && c < d) }' "$uw" \
    || fail "$wf: the checks_pending block is not between verify-acceptance and post-verification"
  recheck=$(printf '%s\n' "$block" | awk '/script recheck-after-checks/ { p = 1 } p && /env *=/ { print; exit }')
  for want in 'AUTO_REREVIEW = "false"' 'WAIT_FOR_CHECKS = "false"' 'DEFER_BASE = "true"' 'EMPTY_CHECKS_POLLS = "0"'; do
    case "$recheck" in *"$want"*) ;; *) fail "$wf: recheck-after-checks lacks $want" ;; esac
  done
  post=$(awk '/^  script post-verification \{/ { p = 1 } p && /env *=/ { print; exit }' "$uw")
  case "$post" in *'PRIOR_CONTEXTS = "{{prior_contexts}}"'*) ;; *) fail "$wf: post-verification doesn't pass PRIOR_CONTEXTS" ;; esac
done
for tv in verify-and-merge:2.2.0 prepare-merge:1.20.0 merge-prepared:1.7.0; do
  grep -qF "${tv%%:*} v${tv#*:}" "$REPO_ROOT/.conductor/workflows/${tv%%:*}.wf" \
    || fail "${tv%%:*}.wf isn't generated from template ${tv#*:}"
done

# assert_prepare_again REASON — sync-base, read-prepared or prepared-outcome said prepare again.
assert_prepare_again() {
  assert_exit 0
  assert_marker prepare_again
  assert_jq ".prepare_again == \"true\" and .reason == \"$1\""
}

case_begin "sync-base PREPARE_AGAIN: unchanged base does nothing; a clean merge is base_synced (#4216)"
sync_case
run_sync PREPARE_AGAIN=true
assert_exit 0
assert_no_markers
assert_jq ".head_sha == \"$head\""
assert_nothing_merged
base_commit base.txt
run_sync PREPARE_AGAIN=true
assert_exit 0
assert_jq '.markers == ["base_synced"]'
assert_jq ".synced_from == \"$head\""
assert_pushed

case_begin "sync-base PREPARE_AGAIN: a conflict is prepare_again with the files, and nothing is pushed (#4216)"
sync_case
base_commit shared.txt
run_sync PREPARE_AGAIN=true
assert_prepare_again conflict
assert_jq '.files == "shared.txt"'
assert_nothing_merged
assert_eq "" "$(git status --porcelain)" "clean tree after the aborted merge"

case_begin "sync-base PREPARE_AGAIN: a hand-edited base merge is prepare_again, conflict (#4216)"
sync_case
base_commit shared.txt
merge_base "by hand"
push_head
run_sync PREPARE_AGAIN=true
assert_prepare_again conflict
assert_jq '.files | contains("shared.txt")'

case_begin "sync-base PREPARE_AGAIN: a new commit or a rebased head is prepare_again, head_moved (#4216)"
sync_case
commit_file "$repo" more.txt more "a follow-up"
push_head
run_sync PREPARE_AGAIN=true
assert_prepare_again head_moved
assert_context_contains "new commits since it was prepared"
sync_case
git commit -q --amend -m "feature: reworded"
push_head
run_sync PREPARE_AGAIN=true
assert_prepare_again head_moved
assert_context_contains "rebased or force-pushed"
run_sync PREPARE_AGAIN=maybe
assert_exit 1
assert_no_stop_marker

# set_body TEXT — the PR body.
set_body() { jq -c --arg b "$1" '.body = $b' "$stub/pr.json" > "$stub/pr.new" && mv "$stub/pr.new" "$stub/pr.json"; }
# set_record TEXT [LOGIN TYPE ASSOC] — the PR's one comment, a prepared record (by a trusted owner by default).
set_record() {
  jq -n --arg b "$1" --arg l "${2:-pat}" --arg t "${3:-User}" --arg a "${4:-OWNER}" \
    '[{id: 301, user: {login: $l, type: $t}, author_association: $a, created_at: "2026-01-02T00:00:00Z", body: $b}]' > "$stub/comments.json"
}
run_read() { # [ENV=VAL...]
  run_script read-prepared.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    TRUSTED_REVIEW_BOTS="conductor-ai-reviewer[bot]" "$@"
}

case_begin "record-prepared: posts the record as a comment, and read-prepared reads it (#4216)"
sync_case
run_record
assert_exit 0
assert_marker prepared
assert_jq ".prepared_head == \"$head\""
git fetch -q origin
prepared_base=$(git merge-base HEAD "origin/$BASE")
assert_jq ".prepared_base == \"$prepared_base\""
assert_eq "no" "$([ -f "$stub/edited" ] && echo yes || echo no)" "the PR body isn't edited"
posted=$(cat "$stub/comment")
for want in "## Prepared for merge" "<!-- conductor:prepared-head $head -->" \
  "<!-- conductor:prepared-base $prepared_base -->" "<!-- conductor:prepared-evidence " "1 criteria pass, 1 need a person"; do
  case "$posted" in *"$want"*) ;; *) fail "the comment lacks [$want]: $posted" ;; esac
done
ev=$(printf '%s\n' "$posted" | sed -n -E 's/^<!-- conductor:prepared-evidence ([^ ]+) -->$/\1/p' | jq -Rr '@base64d')
assert_eq '"1 2" "verified" 2 "01RUN"' "$(jq -r '[.linked_issues, .verdict, (.criteria | length), .run_id] | map(tojson) | join(" ")' <<< "$ev")" "the evidence"
# read-prepared reads what it wrote, from a trusted author.
set_record "$posted"
run_read
assert_exit 0
assert_no_markers
assert_jq ".prepare_again == \"false\" and .prepared_head == \"$head\" and .head_sha == \"$head\""
assert_jq ".prepared_base == \"$prepared_base\" and .pr_number == \"7\" and .base_branch == \"$BASE\""
assert_jq '.linked_issues == "1 2" and .required_checks == "Clippy,Test" and .review_withheld == "false" and .signed_off_sha == "" and .accepted_unverified == "[]"'
# The review bot's record counts; a stranger's record, or one in the PR body, doesn't (a forgery).
set_record "$posted" 'conductor-ai-reviewer[bot]' Bot NONE
run_read
assert_jq '.prepare_again == "false"'
set_record "$posted" stranger User NONE
run_read
assert_prepare_again not_prepared
set_record "$posted" 'other[bot]' Bot NONE
run_read
assert_prepare_again not_prepared
echo '[]' > "$stub/comments.json"
set_body "$posted"
run_read
assert_prepare_again not_prepared

case_begin "record-prepared: bad evidence input fails instead of recording less (#4216)"
sync_case
run_record ACCEPTED_UNVERIFIED='not json'
assert_exit 1
assert_stderr_contains "ACCEPTED_UNVERIFIED is not a JSON array"
assert_no_stop_marker
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment"
run_record PRIOR_CONTEXTS='[{"step":"verify-acceptance","context":"not json","structured_output":"nope"}]'
assert_exit 1
assert_stderr_contains "verify-acceptance report in PRIOR_CONTEXTS can't be read"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment"

case_begin "record-prepared: findings nobody accepted for this head are refused (#4301)"
sync_case
SO_CTX=$(jq -c --argjson f "[$GF1]" --arg h "$head" '. + [{step: "recheck-after-fix", markers: ["pr_ready"], context: "c",
  structured_output: ({sign_off_findings: ($f | tojson), sign_off_review_id: "55", head_sha: $h} | tojson)}]' <<< "$PREPARED_CTX")
for sha in "" 1111111111111111111111111111111111111111; do
  run_record PRIOR_CONTEXTS="$SO_CTX" ACCEPTED_FINDINGS_SHA="$sha"
  assert_refused
  assert_stderr_contains "run verify-and-merge again to be asked"
  assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment"
done
run_record PRIOR_CONTEXTS="$SO_CTX" ACCEPTED_FINDINGS_SHA="$head"
assert_exit 0
assert_marker prepared
assert_comment_has "1 removed or flipped test finding(s) accepted"

case_begin "a finding accepted at one commit, then a commit in its file, in a queue run: asked with the earlier acceptance and the change, approved, prepared, and not asked again (#4520)"
sync_case
case_database
commit_file "$repo" src/slow.rs "slow" "feature: slow.rs"
review_head
SLOW='{"reviewer":"Performance","file":"src/slow.rs","line":1,"severity":"warning","message":"allocates per call"}'
so_accept "$head" "[$SLOW]"
accepted=$head
commit_file "$repo" src/slow.rs "slower" "fix: something"
review_head
echo "[$(blocked_review "$head" "[$SLOW]")]" > "$stub/reviews.json"
# What the queue passes: ASK_SIGN_OFF=true, in run_so.
run_so AUTO_REREVIEW=true
assert_marker pr_ready
assert_asks 1
ctx=$(jq -c --argjson c "$(flow_output | jq -c '{step: "check-pr-ready", markers: .markers, context: .context, structured_output: tojson}')" '. + [$c]' \
  <<< "$(contexts "$OK_REPORT")")
run_gate "$ctx" HEAD_SHA="$head"
assert_marker ask_person
prompt=$(flow_output | jq -r '.merge_gate_prompt')
for text in 'src/slow.rs:1' 'allocates per call' "by devin at \`${accepted:0:7}\`" '    -slow' '    +slower'; do
  case "$prompt" in *"$text"*) ;; *) fail "the prompt lacks '$text': $prompt" ;; esac
done
asked=$(flow_output | jq -r '.asked_findings')
shown=$(flow_output | jq -c '.review_stop_findings')
run_record PRIOR_CONTEXTS="$ctx" ACCEPTED_FINDINGS_SHA=
assert_refused
assert_stderr_contains "blocked by 1 finding(s) that nobody was asked about"
run_answer approved "fine for now" ASKED_FINDINGS="$asked"
assert_marker acceptance_recorded
run_record PRIOR_CONTEXTS="$ctx" ACCEPTED_FINDINGS_SHA="$(flow_output | jq -r '.accepted_findings_sha')"
assert_marker prepared
assert_comment_has "1 finding(s) accepted"
so_accept "$head" "$shown"
run_so AUTO_REREVIEW=true
assert_marker pr_ready
assert_jq '.sign_off_findings == "[]"'

case_begin "removed tests end to end: asked, approved, prepared; merge-prepared takes a plain base merge and no other commit (#4301)"
sync_case
case_database
echo "[$(blocked_review "$head" "[$BF_SO]")]" > "$stub/reviews.json"
run_so AUTO_REREVIEW=true
assert_asks 1
ctx=$(jq -c --argjson c "$(flow_output | jq -c '{step: "check-pr-ready", markers: .markers, context: .context, structured_output: tojson}')" '. + [$c]' \
  <<< "$(contexts "$OK_REPORT")")
run_gate "$ctx" HEAD_SHA="$head"
assert_marker ask_person
asked=$(flow_output | jq -r '.asked_findings')
so_accept "$head" "$(flow_output | jq -c '.review_stop_findings')"
run_answer approved "replaced on purpose" ASKED_FINDINGS="$asked"
assert_marker acceptance_recorded
run_record PRIOR_CONTEXTS="$ctx" ACCEPTED_FINDINGS_SHA="$(flow_output | jq -r '.accepted_findings_sha')"
assert_marker prepared
set_record "$(cat "$stub/comment")"
run_read
assert_no_markers
assert_jq ".prepare_again == \"false\" and .prepared_head == \"$head\""
# Preparing the same head again takes the approval and asks nothing.
run_so AUTO_REREVIEW=true
assert_marker pr_ready
assert_jq '.sign_off_findings == "[]"'
base_commit base.txt
run_sync PREPARE_AGAIN=true
assert_exit 0
assert_jq '.markers == ["base_synced"]'
commit_file "$repo" more.txt more "a follow-up"
git push -q -f origin feature
set_pr ".headRefOid = \"$(git rev-parse HEAD)\""
run_sync PREPARE_AGAIN=true
assert_prepare_again head_moved

case_begin "record-prepared: a moved head or a dirty tree is refused, and nothing is written (#4216)"
sync_case
set_pr '.headRefOid = "0123456789abcdef0123456789abcdef01234567"'
run_record
assert_refused
assert_stderr_contains "is not the verified head"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment"
sync_case
echo x > left.txt
run_record
assert_refused
assert_stderr_contains "uncommitted changes"
rm left.txt
commit_file "$repo" more.txt more "a follow-up"
run_record
assert_refused
assert_stderr_contains "the branch head moved"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment"

case_begin "record-prepared: a dry run prints the section and edits nothing (#4216)"
sync_case
run_record DRY_RUN=true
assert_exit 0
assert_stdout_contains "<!-- conductor:prepared-head $head -->"
assert_eq "no" "$([ -f "$stub/comment" ] && echo yes || echo no)" "comment"

case_begin "read-prepared: the evidence fields; no record is not_prepared; a draft refuses (#4216)"
sync_case
git fetch -q origin
prepared_base=$(git merge-base HEAD "origin/$BASE")
ev=$(jq -nc --arg h "$head" --arg b "$prepared_base" --arg base "$BASE" \
  '{head: $h, base: $b, base_branch: $base, linked_issues: "4", required_checks: "Test", review_withheld: "true",
    signed_off_sha: $h, accepted_unverified: ["c"], asked_person: "true", verdict: "verified", criteria: [], run_id: "01RUN"}')
set_record "## Prepared for merge

line

<!-- conductor:prepared-head $head -->
<!-- conductor:prepared-base $prepared_base -->
<!-- conductor:prepared-evidence $(b64 "$ev") -->"
run_read
assert_exit 0
assert_jq ".prepare_again == \"false\" and .prepared_head == \"$head\" and .signed_off_sha == \"$head\""
assert_jq '.linked_issues == "4" and .required_checks == "Test" and .review_withheld == "true" and .accepted_unverified == "[\"c\"]"'
set_pr '.isDraft = true'
run_read
assert_refused
assert_stderr_contains "draft"
set_pr '.isDraft = false'
set_record $'## Summary\n\nx'
run_read
assert_prepare_again not_prepared
assert_jq '.prepared_head == ""'
# A record for another base doesn't count either.
set_record "<!-- conductor:prepared-head $head -->
<!-- conductor:prepared-base $prepared_base -->
<!-- conductor:prepared-evidence $(b64 "$(jq -c '.base_branch = "main"' <<< "$ev")") -->"
run_read
assert_prepare_again not_prepared
# A dry run without a record goes on with the PR head.
set_body $'## Summary\n\nx'
run_read DRY_RUN=true
assert_exit 0
assert_no_markers
assert_jq ".prepared_head == \"$head\" and .head_sha == \"$head\""

case_begin "read-prepared: a PR that conflicts with no record for its head is prepared again for the conflict (#4628)"
sync_case
git fetch -q origin
prepared_base=$(git merge-base HEAD "origin/$BASE")
# record_for HEAD — the PR's one comment, a readable record of a preparation of HEAD.
record_for() {
  set_record "## Prepared for merge

<!-- conductor:prepared-head $1 -->
<!-- conductor:prepared-base $prepared_base -->
<!-- conductor:prepared-evidence $(b64 "$(jq -nc --arg h "$1" --arg b "$prepared_base" --arg base "$BASE" \
    '{head: $h, base: $b, base_branch: $base, verdict: "verified", criteria: []}')") -->"
}
old=1111111111111111111111111111111111111111
set_pr '.mergeable = "CONFLICTING"'
run_read
assert_prepare_again conflict
assert_jq '.files == "" and .prepared_head == "" and .head_sha == ""'
assert_context_contains "PR #7 conflicts with its base $BASE"
# A record of an earlier preparation, before the PR started to conflict.
record_for "$old"
run_read
assert_prepare_again conflict
assert_jq '.files == "" and .prepared_head == ""'
assert_context_contains "its record is for 1111111, not its head ${head:0:7}"
# UNKNOWN, MERGEABLE or no value: as before.
for m in UNKNOWN MERGEABLE missing; do
  if [ "$m" = missing ]; then set_pr 'del(.mergeable)'; else set_pr ".mergeable = \"$m\""; fi
  echo '[]' > "$stub/comments.json"
  run_read
  assert_prepare_again not_prepared
  record_for "$old"
  run_read
  assert_exit 0
  assert_no_markers
  assert_jq ".prepare_again == \"false\" and .prepared_head == \"$old\""
done
# The record for the PR head is left to sync-base, which finds the conflict itself.
set_pr '.mergeable = "CONFLICTING"'
record_for "$head"
run_read
assert_exit 0
assert_no_markers
assert_jq ".prepare_again == \"false\" and .prepared_head == \"$head\""
# A dry run without a record goes on with the PR head, as before.
echo '[]' > "$stub/comments.json"
run_read DRY_RUN=true
assert_exit 0
assert_no_markers
assert_jq ".prepared_head == \"$head\""

# step_ctx STEP MARKERS_JSON [OUTPUT_JSON] — one prior_contexts entry.
step_ctx() {
  local o="${3:-}"
  [ -n "$o" ] || o='{}'
  jq -nc --arg s "$1" --argjson m "$2" --arg o "$o" '{step: $s, markers: $m, context: ($s + " ran"), structured_output: $o}'
}
run_outcome() { # ENTRY...
  run_script prepared-outcome.sh PRIOR_CONTEXTS="$(printf '%s\n' "$@" | jq -sc .)"
}
READ_OK=$(step_ctx read-prepared '[]' '{"prepare_again":"false"}')

case_begin "prepared-outcome: an unchanged base merges, without verify (#4216)"
run_outcome "$READ_OK" "$(step_ctx sync-base '[]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .reason == "" and .base_moved == "false"'
# A failure before the last read-prepared (an earlier run, or prepare's own verify) doesn't count.
run_outcome "$(step_ctx verify '["has_failures"]')" "$READ_OK" "$(step_ctx sync-base '[]')"
assert_no_markers

case_begin "prepared-outcome: a moved base that passes merges (#4216)"
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$(step_ctx merged-base-suites '[]')" \
  "$(step_ctx verify '[]' '{"checks":[{"name":"cargo test","status":"pass"}]}')" "$(step_ctx wait-for-merged-checks '["checks_green"]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .base_moved == "true"'

case_begin "prepared-outcome: a failure after the base moved is failed_after_base, with the checks (#4216)"
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$(step_ctx merged-base-suites '[]')" \
  "$(step_ctx verify '["has_failures"]' '{"checks":[{"name":"cargo build","status":"pass"},{"name":"cargo test","status":"fail"}]}')" \
  "$(step_ctx wait-for-merged-checks '["checks_failed"]' '{"failed_checks":"Test, Clippy"}')"
assert_prepare_again failed_after_base
assert_jq '.checks == "cargo test, Test, Clippy" and .base_moved == "true"'
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" \
  "$(step_ctx merged-base-suites '["suites_failed"]' "$(jq -nc '{suite_report: ({checks: [{command: "suite-a", result: "fail"}]} | tojson)}')")"
assert_prepare_again failed_after_base
assert_jq '.checks == "suite-a"'
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$(step_ctx wait-for-merged-checks '["checks_failed"]' '{"failed_checks":"Test"}')"
assert_prepare_again failed_after_base
assert_jq '.checks == "Test"'

case_begin "prepared-outcome: with CI on the merged head, a failure of any step is failed_after_base (#4367)"
SYNCED=$(step_ctx sync-base '["base_synced"]')
BUILT=$(step_ctx verify-build '[]' '{"passed":true}')
GREEN=$(step_ctx wait-for-ci-merged-checks '["checks_green"]')
suite_failed() { jq -nc --arg c "$1" '{suite_report: ({checks: [{command: $c, result: "fail"}]} | tojson)}'; }
run_outcome "$READ_OK" "$SYNCED" "$(step_ctx verify-build '["has_failures"]' '{"checks":[{"name":"cargo build","status":"fail"}]}')"
assert_prepare_again failed_after_base
assert_jq '.checks == "cargo build" and .base_moved == "true"'
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$(step_ctx wait-for-ci-merged-checks '["checks_failed"]' '{"failed_checks":"Test"}')"
assert_prepare_again failed_after_base
assert_jq '.checks == "Test"'
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$(step_ctx merged-checks '["suites_failed"]' "$(suite_failed "test_when: e2e")")"
assert_prepare_again failed_after_base
assert_jq '.checks == "test_when: e2e"'
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$(step_ctx merged-checks '["device_checks_left"]')" \
  "$(step_ctx merged-suites '["suites_failed"]')"
assert_prepare_again failed_after_base
assert_jq '.checks == "merged-suites"'
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$(step_ctx merged-checks '["device_checks_left"]')" "$(step_ctx merged-suites '[]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .base_moved == "true"'

case_begin "prepared-outcome: the split checks name the same failure whether wait-for-merged-results or merged-checks reported it (#4617)"
HANDED=$(step_ctx wait-for-merged-results '["checks_left"]' '{"ci_evidence":"{}"}')
# outcome_of ENTRY... — prepare_again, reason and checks of prepared-outcome on the CI path.
outcome_of() {
  run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$@"
  printf '%s ' "$EXIT"
  flow_output | jq -c '[.prepare_again, .reason, .checks]'
}
for report in "$(suite_failed "test_when: e2e")" '{}'; do
  unsplit=$(outcome_of "$(step_ctx merged-checks '["suites_failed"]' "$report")")
  case "$report" in '{}') want='"merged-checks"' ;; *) want='"test_when: e2e"' ;; esac
  assert_eq "0 [\"true\",\"failed_after_base\",$want]" "$unsplit" "the unsplit merged-checks' failure"
  assert_eq "$unsplit" "$(outcome_of "$(step_ctx wait-for-merged-results '["suites_failed"]' "$report")")" \
    "a failure the wait step ended the checks with"
  assert_eq "$unsplit" "$(outcome_of "$HANDED" "$(step_ctx merged-checks '["suites_failed"]' "$report")")" \
    "a failure of merged-checks after a hand-over"
done
# Nothing left: the wait step that ended the checks merges; so do a hand-over and passing checks.
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$(step_ctx wait-for-merged-results '[]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .base_moved == "true"'
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$HANDED" "$(step_ctx merged-checks '[]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .base_moved == "true"'
# The wait step's device_checks_left, then merged-suites: its failure is named as before.
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$(step_ctx wait-for-merged-results '["device_checks_left"]')" \
  "$(step_ctx merged-suites '["suites_failed"]')"
assert_prepare_again failed_after_base
assert_jq '.checks == "merged-suites"'
# A hand-over whose checks didn't run is never a merge.
run_outcome "$READ_OK" "$SYNCED" "$BUILT" "$GREEN" "$HANDED"
assert_prepare_again failed_after_base
assert_jq '.checks == "merged-checks"'

case_begin "prepared-outcome: after a failure in merged-base-suites, with no verify or wait entry, it is prepare again with the suite's name (#4410)"
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$(step_ctx after-base-mode '[]')" \
  "$(step_ctx merged-base-suites '["suites_failed"]' "$(jq -nc '{suite_report: ({checks: [{command: "test_when: tw-suite", result: "fail"}, {command: "test_when: other", result: "pass"}]} | tojson)}')")"
assert_prepare_again failed_after_base
assert_jq '.prepare_again == "true" and .checks == "test_when: tw-suite" and .base_moved == "true"'

case_begin "prepared-outcome: a clean base merge whose build fails is prepare again with the build, and no suites or verify ran (#4595)"
MODE=$(step_ctx after-base-mode '[]')
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$MODE" \
  "$(step_ctx merged-build '["has_failures"]' '{"checks":[{"name":"cargo build","status":"fail"}]}')"
assert_prepare_again failed_after_base
assert_jq '.prepare_again == "true" and .checks == "cargo build" and .base_moved == "true"'
# A failed build with no checks names the step.
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$MODE" "$(step_ctx merged-build '["has_failures"]')"
assert_prepare_again failed_after_base
assert_jq '.checks == "merged-build"'
# A failed build in an earlier run, before the last read-prepared, doesn't count.
run_outcome "$(step_ctx merged-build '["has_failures"]' '{"checks":[{"name":"cargo build","status":"fail"}]}')" \
  "$READ_OK" "$(step_ctx sync-base '[]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .base_moved == "false"'

case_begin "prepared-outcome: a clean base merge whose build passes runs the suites and verify, and merges (#4595)"
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$(step_ctx after-base-mode '[]')" \
  "$(step_ctx merged-build '[]' '{"passed":true,"checks":[{"name":"cargo build","status":"pass"}]}')" \
  "$(step_ctx merged-base-suites '[]')" \
  "$(step_ctx verify '[]' '{"checks":[{"name":"cargo build","status":"pass"},{"name":"cargo test","status":"pass"}]}')" \
  "$(step_ctx wait-for-merged-checks '["checks_green"]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .reason == "" and .checks == "" and .base_moved == "true"'

case_begin "prepared-outcome: sync-base's and read-prepared's reasons pass on (#4216)"
run_outcome "$READ_OK" "$(step_ctx sync-base '["prepare_again"]' '{"reason":"conflict","files":"shared.txt"}')"
assert_prepare_again conflict
assert_jq '.files == "shared.txt"'
run_outcome "$(step_ctx read-prepared '["prepare_again"]' '{"reason":"not_prepared"}')"
assert_prepare_again not_prepared
run_script prepared-outcome.sh PRIOR_CONTEXTS=
assert_exit 1
assert_no_stop_marker

case_begin "prepared-outcome: read-prepared's conflict for a PR with no record for its head passes on (#4628)"
run_outcome "$(step_ctx read-prepared '["prepare_again"]' '{"prepare_again":"true","reason":"conflict","files":""}')"
assert_prepare_again conflict
assert_jq '.files == "" and .checks == ""'
assert_context_contains "Prepare again (conflict)"

case_begin "prepared-outcome: a failed or unfinished check after a refused merge is checks_failed (#4269)"
REFUSED=$(step_ctx squash-merge '["merge_refused"]')
run_outcome "$READ_OK" "$(step_ctx sync-base '[]')" "$(step_ctx prepared-outcome '[]')" "$REFUSED" \
  "$(step_ctx wait-for-refused-checks '["checks_failed"]' '{"failed_checks":"Test"}')"
assert_prepare_again checks_failed
assert_jq '.checks == "Test" and .base_moved == "false"'
run_outcome "$READ_OK" "$(step_ctx sync-base '[]')" "$REFUSED" "$(step_ctx wait-for-refused-checks '["checks_failed"]')"
assert_prepare_again checks_failed
assert_jq '.checks == "required checks"'
# After a failure on the merged head the reason stays failed_after_base, with both checks.
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" \
  "$(step_ctx wait-for-merged-checks '["checks_failed"]' '{"failed_checks":"Clippy"}')" "$REFUSED" \
  "$(step_ctx wait-for-refused-checks '["checks_failed"]' '{"failed_checks":"Test, Clippy"}')"
assert_prepare_again failed_after_base
assert_jq '.checks == "Clippy, Test"'
# A green wait merges.
run_outcome "$READ_OK" "$(step_ctx sync-base '["base_synced"]')" "$(step_ctx wait-for-merged-checks '["checks_green"]')" \
  "$REFUSED" "$(step_ctx wait-for-refused-checks '["checks_green"]')"
assert_exit 0
assert_no_markers
assert_jq '.prepare_again == "false" and .base_moved == "true"'

# as_ctx STEP — the last script's FLOW_OUTPUT as a prior_contexts entry for STEP.
as_ctx() { flow_output | jq -c --arg s "$1" '{step: $s, markers: (.markers // []), context: (.context // ""), structured_output: tojson}'; }

case_begin "merge-prepared: a merge refused while a check is pending waits, decides again and merges (#4269)"
for how in unregistered github; do
  new_case
  printf 'Clippy\nTest\n' > "$stub/rules.contexts"
  if [ "$how" = unregistered ]; then
    # squash-merge's own read finds Test missing.
    seq 0 '[{"name":"Clippy","bucket":"pass"}]'
    seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"pending"}]' 8
    seq 2 "$ALL_PASS"
  else
    # GitHub refuses the merge.
    seq 0 "$ALL_PASS"
    touch "$stub/merge_refuse"
  fi
  run_merge ON_REFUSED=report
  assert_exit 0
  assert_marker merge_refused
  assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "$how: merged at the first try"
  refused=$(as_ctx squash-merge)
  run_wait REQUIRED_CHECKS="Clippy" ON_FAIL=report
  assert_exit 0
  assert_marker checks_green
  waited=$(as_ctx wait-for-refused-checks)
  run_outcome "$READ_OK" "$(step_ctx sync-base '[]')" "$(step_ctx prepared-outcome '[]')" "$refused" "$waited"
  assert_exit 0
  assert_no_markers
  assert_jq '.prepare_again == "false"'
  run_merge
  assert_exit 0
  assert_marker merged
  assert_eq "yes" "$([ -f "$stub/merge" ] && echo yes || echo no)" "$how: merged at the retry"
done

case_begin "merge-prepared: a merge refused and then a failing check goes back to prepare, checks_failed (#4269)"
new_case
printf 'Clippy\nTest\n' > "$stub/rules.contexts"
seq 0 '[{"name":"Clippy","bucket":"pass"}]'
seq 1 '[{"name":"Clippy","bucket":"pass"},{"name":"Test","bucket":"fail"}]' 1
run_merge ON_REFUSED=report
assert_marker merge_refused
refused=$(as_ctx squash-merge)
run_wait ON_FAIL=report
assert_exit 0
assert_marker checks_failed
waited=$(as_ctx wait-for-refused-checks)
run_outcome "$READ_OK" "$(step_ctx sync-base '[]')" "$(step_ctx prepared-outcome '[]')" "$refused" "$waited"
assert_prepare_again checks_failed
assert_jq '.checks == "Test"'
assert_eq "no" "$([ -f "$stub/merge" ] && echo yes || echo no)" "merged"

run_post() { # [ENV=VAL...]
  run_script post-prepared.sh PATH="$stub/bin:$PATH" GH_STUB_DIR="$stub" GH_RETRY_DELAYS=0 \
    PR_NUMBER=7 HEAD_SHA="$head" PREPARED_HEAD="$head" BASE_BRANCH="$BASE" BASE_MOVED=false WORKFLOW_RUN_ID=01RUN "$@"
}

case_begin "post-prepared: posts the merge verification once (#4216)"
sync_case
run_post
assert_exit 0
assert_commented yes
grep -qF "merging \`${head:0:7}\`." "$stub/comment" || fail "the comment doesn't name the head: $(cat "$stub/comment")"
grep -qF "<!-- conductor-prepared-merge head=$head -->" "$stub/comment" || fail "the comment has no marker"
jq -nc --arg b "$(cat "$stub/comment")" '[{body: $b, user: {login: "bot"}, author_association: "MEMBER"}]' > "$stub/comments.json"
rm "$stub/comment"
run_post
assert_exit 0
assert_commented no
rm "$stub/comments.json"
run_post BASE_MOVED=true
assert_exit 0
grep -qF "was merged without conflict; verify passed on it" "$stub/comment" || fail "the comment doesn't say the base moved: $(cat "$stub/comment")"
rm "$stub/comment"
# With after_review = "quick" CI ran the tests on the merged head, not verify (#4367).
run_post BASE_MOVED=true CI_AFTER_BASE=true
assert_exit 0
grep -qF "was merged without conflict; it builds, and CI passed on it" "$stub/comment" || fail "the comment doesn't say CI passed: $(cat "$stub/comment")"
rm "$stub/comment"
# The device suites left to the base branch (#4492): never "verify passed on it" alone.
run_post BASE_MOVED=true DEVICE_ON_BASE_NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
assert_exit 0
grep -qF "was merged without conflict; verify passed on it without the device suites: the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab." "$stub/comment" \
  || fail "the comment doesn't say the device suites were left out: $(cat "$stub/comment")"
grep -qF "<!-- conductor-prepared-merge head=$head -->" "$stub/comment" || fail "the comment has no marker"
rm "$stub/comment"
run_post BASE_MOVED=true CI_AFTER_BASE=true DEVICE_ON_BASE_NOTE="the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab"
assert_exit 0
grep -qF "it builds, and CI passed on it; the device suites didn't run on this head: they run on the base branch release/x every 3 merges ([queue.branch_suites]), and they last passed for this PR at 0123456789ab." "$stub/comment" || fail "the comment doesn't carry the note: $(cat "$stub/comment")"
rm "$stub/comment"
run_post BASE_MOVED=true DEVICE_ON_BASE_NOTE=
grep -qF "was merged without conflict; verify passed on it." "$stub/comment" || fail "an empty note changed the comment: $(cat "$stub/comment")"
rm "$stub/comment"
run_post DRY_RUN=true
assert_exit 0
assert_commented no

case_begin "stop-prepare-again: a stop for each reason, never a sign-off request (#4216)"
for r in conflict failed_after_base checks_failed head_moved not_prepared other; do
  run_script stop-prepare-again.sh REASON="$r" FILES="shared.txt" CHECKS="Test" PR_NUMBER=7 BASE_BRANCH="$BASE"
  assert_exit 1
  assert_stop_marker
  assert_stderr_contains "run verify-and-merge again to prepare it again"
  case "$STDERR" in *"a person must approve"* | "verify-and-merge:"*) fail "$r: reads as a sign-off request or an error: $STDERR" ;; esac
done
run_script stop-prepare-again.sh REASON=conflict FILES="a.txt, b.txt" PR_NUMBER=7 BASE_BRANCH="$BASE"
assert_stderr_contains "$BASE moved and conflicts with the branch in: a.txt, b.txt"
run_script stop-prepare-again.sh REASON=failed_after_base CHECKS="cargo test" PR_NUMBER=7 BASE_BRANCH="$BASE"
assert_stderr_contains "$BASE moved and the merged head fails: cargo test"
run_script stop-prepare-again.sh REASON=checks_failed CHECKS="Test" PR_NUMBER=7 BASE_BRANCH="$BASE"
assert_stderr_contains "a required check failed or didn't finish before the merge: Test"


# build_guard FILE — merge-prepared's `unless merged-build.has_failures` block, in the path
# without ci_after_base, of a .wf or .wft file (#4595).
build_guard() {
  awk '/^    if sync-base\.base_synced \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$1" \
    | awk '/^      unless after-base-mode\.ci_after_base \{/ { p = 1 } p { print } p && /^      \}/ { exit }' \
    | awk '/^        unless merged-build\.has_failures \{/ { p = 1 } p { print } p && /^        \}/ { exit }'
}

# suites_guard FILE — merge-prepared's `unless merged-base-suites.suites_failed` block, in the
# path without ci_after_base, of a .wf or .wft file (#4410). Inside build_guard since #4595.
suites_guard() {
  build_guard "$1" \
    | awk '/^          unless merged-base-suites\.suites_failed \{/ { p = 1 } p { print } p && /^          \}/ { exit }'
}

case_begin "merge-prepared: after a failure in merged-base-suites, verify and wait-for-merged-checks don't run (#4410)"
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  guarded=$(suites_guard "$wf")
  [ -n "$guarded" ] || fail "$wf: no unless merged-base-suites.suites_failed block in the path without ci_after_base"
  assert_eq "verify wait-for-merged-checks" "$(steps_of "$guarded")" "$wf: the steps that run only when the suites passed"
  # merged-base-suites runs before the block that its failure skips, outside it (inside the build's
  # guard since #4595).
  full=$(build_guard "$wf")
  awk '/script merged-base-suites \{/ { a = NR } /unless merged-base-suites\.suites_failed \{/ { b = NR }
    END { exit !(a && b && a < b) }' <<< "$full" || fail "$wf: merged-base-suites doesn't come before the block its failure skips"
done

case_begin "merge-prepared: verify gets the suites that merged-base-suites passed (#4410)"
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  env_line=$(suites_guard "$wf" | awk '/script verify \{/ { p = 1 } p && /env *=/ { print; exit }')
  for want in 'VERIFY_PASSED_SUITES = "{{suites_passed_record}}"' 'FEATURE_BASE_BRANCH = "{{base_branch}}"'; do
    grep -qF "$want" <<< "$env_line" || fail "$wf: verify lacks $want"
  done
  # Every stage still runs: no VERIFY_STAGE on this verify.
  grep -qF 'VERIFY_STAGE' <<< "$env_line" && fail "$wf: verify runs one stage"
  # Only this verify gets the record.
  assert_eq "1" "$(grep -cF 'VERIFY_PASSED_SUITES' <<< "$(wf_body "$wf")")" "$wf: steps given VERIFY_PASSED_SUITES"
done

case_begin "merge-prepared: the path with ci_after_base is unchanged (#4410)"
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  ci=$(awk '/^    if sync-base\.base_synced \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf" \
    | awk '/^      if after-base-mode\.ci_after_base \{/ { p = 1 } p { print } p && /^      \}/ { exit }')
  [ -n "$ci" ] || fail "$wf: no ci_after_base block"
  assert_eq "verify-build wait-for-ci-merged-checks wait-for-merged-results merged-checks merged-suites" "$(steps_of "$ci")" "$wf: the steps with ci_after_base"
  # The build before the suites (#4595) is the other path's own step: this one keeps verify-build.
  for unwanted in VERIFY_PASSED_SUITES suites_passed_record 'merged-base-suites.suites_failed' 'merged-build'; do
    grep -qF "$unwanted" <<< "$ci" && fail "$wf: the ci_after_base block has $unwanted"
  done
  verify_build=$(awk '/script verify-build \{/ { p = 1 } p && /env *=/ { print; exit }' <<< "$ci")
  assert_eq '          env = { VERIFY_STAGE = "build" FEATURE_BASE_BRANCH = "{{base_branch}}" }' "$verify_build" "$wf: verify-build's env"
done
for f in "$REPO_ROOT/.conductor/workflows/verify.wf" "$REPO_ROOT/.conductor/workflows/ci-at-approval.wf" "$REPO_ROOT/conductor-core/templates/quick-fix-pr.wft"; do
  [ -f "$f" ] || continue
  grep -qF VERIFY_PASSED_SUITES "$f" && fail "$f passes VERIFY_PASSED_SUITES: verify elsewhere must not change"
done

case_begin "merge-prepared: the merged head is built before the suites, and a failed build runs neither the suites nor verify (#4595)"
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  full=$(awk '/^    if sync-base\.base_synced \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf" \
    | awk '/^      unless after-base-mode\.ci_after_base \{/ { p = 1 } p { print } p && /^      \}/ { exit }')
  [ -n "$full" ] || fail "$wf: no path without ci_after_base"
  assert_eq "merged-build" "$(steps_of "$full" | awk '{ print $1 }')" "$wf: the first step without after_review = quick"
  # verify.sh's build stage, with the env of the quick path's verify-build: no suites record, no device stage.
  merged_build=$(awk '/script merged-build \{/ { p = 1 } p && /env *=/ { print; exit }' <<< "$full")
  assert_eq '          env = { VERIFY_STAGE = "build" FEATURE_BASE_BRANCH = "{{base_branch}}" }' "$merged_build" "$wf: merged-build's env"
  run_line=$(awk '/script merged-build \{/ { p = 1 } p && /run *=/ { print; exit }' <<< "$full")
  assert_eq '          run = ".conductor/scripts/verify"' "$run_line" "$wf: merged-build's script"
  # Everything after it sits in the block its failure skips.
  guarded=$(build_guard "$wf")
  [ -n "$guarded" ] || fail "$wf: no unless merged-build.has_failures block in the path without ci_after_base"
  assert_eq "merged-base-suites verify wait-for-merged-checks" "$(steps_of "$guarded")" "$wf: the steps that run only when the build passed"
  awk '/script merged-build \{/ { a = NR } /unless merged-build\.has_failures \{/ { b = NR }
    END { exit !(a && b && a < b) }' <<< "$full" || fail "$wf: merged-build doesn't come before the block its failure skips"
  assert_eq "1" "$(grep -cE '^ +script merged-build \{' "$wf")" "$wf: merged-build steps"
done

case_begin "merge-prepared: an unchanged base merges without verify; a moved one runs verify, never verify-acceptance (#4216)"
for wf in "$REPO_ROOT/.conductor/workflows/merge-prepared.wf" "$REPO_ROOT/conductor-core/templates/merge-prepared.wft"; do
  [ -f "$wf" ] || continue
  assert_eq "read-prepared sync-base device-on-base after-base-mode merged-build merged-base-suites verify wait-for-merged-checks verify-build wait-for-ci-merged-checks wait-for-merged-results merged-checks merged-suites prepared-outcome post-prepared squash-merge wait-for-refused-checks prepared-outcome retry-squash-merge" \
    "$(steps_of "$(wf_body "$wf")")" "$wf: the steps"
  # verify runs only when sync-base merged a moved base.
  assert_eq "1" "$(grep -cE '^ +script verify \{' "$wf")" "$wf: verify steps"
  synced=$(awk '/^    if sync-base\.base_synced \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf")
  full=$(awk '/^      unless after-base-mode\.ci_after_base \{/ { p = 1 } p { print } p && /^      \}/ { exit }' <<< "$synced")
  grep -qE '^            script verify \{' <<< "$full" || fail "$wf: verify isn't in the base_synced block's full branch"
  outer=$(awk '/^  unless read-prepared\.prepare_again \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$wf")
  assert_eq "sync-base device-on-base after-base-mode merged-build merged-base-suites verify wait-for-merged-checks verify-build wait-for-ci-merged-checks wait-for-merged-results merged-checks merged-suites" "$(steps_of "$outer")" "$wf: the steps skipped without a record"
  sync=$(awk '/script sync-base \{/ { p = 1 } p && /env *=/ { print; exit }' "$wf")
  for want in 'PREPARE_AGAIN = "true"' 'HEAD_SHA = "{{prepared_head}}"' 'ASKED = "true"'; do
    case "$sync" in *"$want"*) ;; *) fail "$wf: sync-base lacks $want" ;; esac
  done
  merge=$(awk '/^  unless prepared-outcome\.prepare_again \{/ { p = 1 } p { print } p && /^  \}/ { exit }' "$wf")
  assert_eq "post-prepared squash-merge wait-for-refused-checks prepared-outcome retry-squash-merge" "$(steps_of "$merge")" "$wf: the steps skipped for prepare_again"
  # A merge refused while checks are pending: wait, decide again, retry once (#4269).
  squash=$(awk '/script squash-merge \{/ { p = 1 } p && /env *=/ { sub(/^ +/, ""); print; exit }' "$wf")
  retry=$(awk '/script retry-squash-merge \{/ { p = 1 } p && /env *=/ { sub(/^ +/, ""); print; exit }' "$wf")
  case "$squash" in *'ON_REFUSED = "report"'*) ;; *) fail "$wf: squash-merge lacks ON_REFUSED = \"report\"" ;; esac
  case "$retry" in *ON_REFUSED*) fail "$wf: retry-squash-merge passes ON_REFUSED" ;; esac
  assert_eq "${squash/ ON_REFUSED = \"report\"/}" "$retry" "$wf: retry-squash-merge's env"
  refused=$(awk '/^    if squash-merge\.merge_refused \{/ { p = 1 } p { print } p && /^    \}/ { exit }' "$wf")
  assert_eq "wait-for-refused-checks prepared-outcome retry-squash-merge" "$(steps_of "$refused")" "$wf: the steps after a refused merge"
  retried=$(awk '/^      if wait-for-refused-checks\.checks_green \{/ { p = 1 } p { print } p && /^      \}/ { exit }' "$wf")
  assert_eq "retry-squash-merge" "$(steps_of "$retried")" "$wf: the steps after a green wait"
  rwait=$(awk '/script wait-for-refused-checks \{/ { p = 1 } p && /env *=/ { print; exit }' "$wf")
  case "$rwait" in *'ON_FAIL = "report"'*) ;; *) fail "$wf: wait-for-refused-checks lacks ON_FAIL = \"report\"" ;; esac
  grep -qE '^ +run += "\.conductor/scripts/wait-for-pr-checks"' <<< "$(awk '/script wait-for-refused-checks \{/ { p = 1 } p { print } p && /\}$/ { exit }' "$wf")" \
    || fail "$wf: wait-for-refused-checks doesn't run wait-for-pr-checks"
  if grep -qE 'verify-acceptance|call workflow|^ +gate |^ +call ' <<< "$(wf_body "$wf")"; then fail "$wf calls a workflow, an agent or a gate"; fi
done

case_begin "verify-and-merge: calls prepare-merge with every input, then merge-prepared, and stops to prepare again (#4216)"
for wf in "$REPO_ROOT/.conductor/workflows/verify-and-merge.wf" "$REPO_ROOT/conductor-core/templates/verify-and-merge.wft"; do
  [ -f "$wf" ] || continue
  assert_eq "prepare-merge merge-prepared stop-prepare-again" "$(steps_of "$(wf_body "$wf")")" "$wf: the steps"
  for i in confirm auto_rereview wait_for_checks sign_off ask_sign_off auto_fix; do
    grep -qE "^    ${i} (boolean|default)" "$wf" || fail "$wf: no $i input"
    grep -qE "^      ${i} += \"\\{\\{${i}\\}\\}\"$" "$wf" || fail "$wf: prepare-merge doesn't get $i"
  done
  grep -qE '^  if prepared-outcome\.prepare_again \{' "$wf" || fail "$wf: doesn't stop on prepare_again"
done

# closure_files FILE — FILE and the .conductor/workflows file of every workflow it calls,
# directly or through a callee (optional hooks too, when the repo has them), one per line.
closure_files() { # FILE...
  local todo="$*" seen=" " f c
  while [ -n "${todo// /}" ]; do
    todo="${todo# }"
    f="${todo%% *}"
    todo="${todo#"$f"}"
    case "$seen" in *" $f "*) continue ;; esac
    seen="$seen$f "
    [ -f "$f" ] || continue
    printf '%s\n' "$f"
    for c in $(wf_body "$f" | grep -oE '^ *call workflow [a-z0-9-]+' | awk '{ print $NF }'); do
      todo="$todo $REPO_ROOT/.conductor/workflows/$c.wf"
    done
  done
}
gates_in() { grep -lE '^ *gate [a-z_]+' "$@" 2>/dev/null; }

case_begin "every person gate is in prepare-merge, none in merge-prepared (#4216)"
for kind in wf wft; do
  if [ "$kind" = wf ]; then dir="$REPO_ROOT/.conductor/workflows"; else dir="$REPO_ROOT/conductor-core/templates"; fi
  [ -f "$dir/merge-prepared.$kind" ] || continue
  merge=$(closure_files "$dir/merge-prepared.$kind")
  # shellcheck disable=SC2086
  [ -z "$(gates_in $merge)" ] || fail "merge-prepared.$kind reaches a gate: $(gates_in $merge | tr '\n' ' ')"
  for f in $merge; do
    if grep -qE '^ *call workflow iterate-pr' "$f"; then fail "merge-prepared.$kind reaches iterate-pr through $f"; fi
  done
  # A template's callees are the repo's workflows, prepare-merge.wf among them.
  prepare=$(closure_files "$dir/prepare-merge.$kind" "$REPO_ROOT/.conductor/workflows/prepare-merge.wf")
  grep -qE '^ *gate human_review \{' "$dir/prepare-merge.$kind" || fail "prepare-merge.$kind has no human_review gate"
  if grep -qE '^ *gate ' "$dir/verify-and-merge.$kind"; then fail "verify-and-merge.$kind has a gate of its own"; fi
  # shellcheck disable=SC2086
  for f in $(gates_in $(closure_files "$dir/verify-and-merge.$kind")); do
    grep -qxF "$f" <<< "$prepare" || fail "$f has a gate outside prepare-merge.$kind's calls"
  done
done

# pm_waits FILE — the script steps of FILE that run wait-for-pr-checks, in order.
pm_waits() {
  awk '/^ *script [a-z0-9-]+ *\{/ { name = $2 }
    name != "" && /^ *run *= *"\.conductor\/scripts\/wait-for-pr-checks(\.sh)?"/ { print name; name = "" }' "$1" | paste -sd ' ' -
}
# conflict_cover FILE WAITS — "checked NAME" for each step after the first of WAITS, and "uncovered
# NAME after WAIT" for one that can run after WAIT reported base_conflict: one not inside an `unless
# WAIT.base_conflict` or `unless conflict-ends-prepare.base_conflict` (nor, for conflict-ends-prepare,
# inside `if WAIT.base_conflict`).
conflict_cover() {
  wf_body "$1" | awk -v waits="$2" '
    BEGIN { n = split(waits, ws, " "); for (i = 1; i <= n; i++) iswait[ws[i]] = 1 }
    function has(f,   i) { for (i = 1; i <= d; i++) if (st[i] == f) return 1; return 0 }
    { line = $0; sub(/^ +/, "", line) }
    line ~ /^(script|call workflow|call|gate) [a-z0-9_-]+/ {
      name = (line ~ /^call workflow /) ? $3 : $2
      if (seen) {
        print "checked " name
        for (w in past) {
          if (has("unless " w ".base_conflict {") || has("unless conflict-ends-prepare.base_conflict {")) continue
          if (name == "conflict-ends-prepare" && has("if " w ".base_conflict {")) continue
          print "uncovered " name " after " w
        }
      }
      if (name in iswait) { seen = 1; past[name] = 1 }
    }
    line ~ /\{$/ { st[++d] = line; next }
    line == "}" { d-- }'
}

case_begin "prepare-merge: every wait-for-pr-checks step leads to a new preparation on base_conflict, not to a stop for a person (#4628)"
for wf in "$REPO_ROOT/.conductor/workflows/prepare-merge.wf" "$REPO_ROOT/conductor-core/templates/prepare-merge.wft"; do
  [ -f "$wf" ] || continue
  waits=$(pm_waits "$wf")
  assert_eq "wait-for-rereview-checks wait-for-note-fix-checks wait-for-device-checks wait-for-pending-checks wait-for-fix-checks" \
    "$waits" "$wf: the waits for checks"
  for w in $waits; do
    env_line=$(awk -v s="$w" '$0 ~ "script " s " \\{" { p = 1 } p && /env *=/ { print; exit }' "$wf")
    case "$env_line" in *'ON_CONFLICT = "report"'*) ;; *) fail "$wf: $w lacks ON_CONFLICT = \"report\"" ;; esac
    # Right after the wait: `if WAIT.base_conflict { script conflict-ends-prepare }`.
    next_line=$(wf_body "$wf" | awk -v s="$w" '$0 ~ "^ *script " s " \\{" { p = 1; pre = substr($0, 1, match($0, /[^ ]/) - 1); next }
      p == 1 && $0 == pre "}" { p = 2; next } p == 2 && NF { sub(/^ +/, ""); print; exit }')
    assert_eq "if $w.base_conflict {" "$next_line" "$wf: the line after $w"
    block=$(awk -v s="$w" '$0 ~ "^ *if " s "\\.base_conflict \\{" { p = 1; pre = substr($0, 1, match($0, /[^ ]/) - 1) }
      p { print } p && $0 == pre "}" { exit }' "$wf")
    assert_eq "conflict-ends-prepare" "$(steps_of "$block")" "$wf: the steps on $w.base_conflict"
    for want in 'run = ".conductor/scripts/conflict-ends-prepare"' 'PRIOR_OUTPUT = "{{prior_output}}"'; do
      grep -qF "$want" <<< "$block" || fail "$wf: conflict-ends-prepare after $w lacks $want"
    done
  done
  # Nothing after a conflict runs: no agent, workflow, gate or record, so the run completes and
  # the queue prepares the PR again.
  cover=$(conflict_cover "$wf" "$waits")
  uncovered=$(grep '^uncovered ' <<< "$cover")
  [ -z "$uncovered" ] || fail "$wf: steps that run after a conflict: $(paste -sd ',' - <<< "$uncovered")"
  for name in fix-failed-verification verify-at-approval-review \
    verify-acceptance refresh-summary reverify-acceptance-fix post-verification merge-gate human_review \
    record-rejection record-approval record-prepared; do
    grep -qx "checked $name" <<< "$cover" || fail "$wf: $name wasn't checked"
  done
  # Every call, of a workflow or an agent, after the first wait is among them.
  for name in $(wf_body "$wf" | awk -v w="${waits%% *}" '$0 ~ "script " w " \\{" { p = 1 } p && /^ *call / { print ($2 == "workflow") ? $3 : $2 }'); do
    grep -qx "checked $name" <<< "$cover" || fail "$wf: the call of $name wasn't checked"
  done
  # The check finds a missing wrap: without them, record-prepared runs after a conflict.
  grep -qx "uncovered record-prepared after wait-for-fix-checks" <<< "$(conflict_cover "$(unwrapped "$wf")" "$waits")" \
    || fail "$wf: the check doesn't find record-prepared outside the wraps"
  if grep -qE '^ *stop( |$)' <<< "$(wf_body "$wf")"; then fail "$wf has a stop"; fi
done
# conflict-ends-prepare passes the wait's reason on, completes, and stops nothing.
run_script conflict-ends-prepare.sh PRIOR_OUTPUT="{\"markers\":[\"base_conflict\"],\"context\":\"$CONFLICT_REASON\"}"
assert_exit 0
assert_no_stop_marker
assert_jq '.markers == ["base_conflict"]'
assert_context_contains "$CONFLICT_REASON"
assert_context_contains "prepare-merge ends without recording it as prepared, and the PR is prepared again"
run_script conflict-ends-prepare.sh PRIOR_OUTPUT=
assert_exit 0
assert_jq '.markers == ["base_conflict"]'
assert_context_contains "conflicts with its base"

finish

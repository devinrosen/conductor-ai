#!/usr/bin/env bash
# Rules every brief that lets an agent edit and commit files must carry (#4142): the `sed -i`
# rule (BSD sed on macOS reads `sed -i -E` as the backup suffix -E and leaves `<file>-E`) and
# the clean-worktree rule (`git status --short` before finishing, scratch work under $TMPDIR).
# A stray untracked file makes the queue's merge refuse. The briefs are found by their
# `can_commit: true` frontmatter, so a new editing brief can't miss the rules.
# Every brief that posts to GitHub must name `conductor github check-text` (#4176).
# The ready check holds both kinds of timing and load criterion, and verify-acceptance caps the
# load it adds and stops what it started (#4230).
# resolve-base-merge carries the migration-version rule (#4143), and takes the conflicts from git,
# diffs git's automatic merge against its result and names every removal outside a conflict (#4407),
# except a migration of this branch it renames within its folder (#4539).
# review-reply-check may read the worktree only for a check-that part, and address-reviews posts
# a `[Checked for …]` reply for one it checked (#4289).
# verify-acceptance warms a probe only with probe-copy.sh, never with a `cp` of its own (#4563).
# The plan, implement, take-measurements and verify-acceptance briefs describe the measurements a
# criterion asks for, and the schemas and pipeline/README.md have them (#4522).
# review-architecture flags a stand-in value for "none" or "no limit" with its four exceptions, and
# the implement and implement-ticket briefs carry the same line (#4625).
# The plan brief asks for existing code first and for the lists Reuse, Placement and Tests removed or
# reversed, and the implement brief uses the Reuse list (#4724).
# No agent file tells its agent to push: conductor refuses an agent step's push by default, and the
# workflow's scripts push (#4786).
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

AGENTS="$(cd "$SCRIPTS/.." && pwd)/agents"

# frontmatter FILE — print the lines between the first two `---` lines.
frontmatter() {
  awk 'NR == 1 && $0 != "---" { exit } NR > 1 && $0 == "---" { exit } NR > 1 { print }' "$1"
}

case_begin "every can_commit: true brief carries the sed -i and clean-worktree rules"
found=0
for brief in "$AGENTS"/*.md; do
  [ -f "$brief" ] || continue
  fm=$(frontmatter "$brief")
  grep -E '^can_commit:[[:space:]]*true[[:space:]]*$' >/dev/null <<< "$fm" || continue
  found=$((found + 1))
  name=$(basename "$brief")
  grep -F "sed -i ''" "$brief" >/dev/null || fail "$name has no \`sed -i ''\` (the BSD form)"
  grep -F '`sed -i -E' "$brief" >/dev/null || fail "$name does not name the forbidden \`sed -i -E\`"
  grep -F 'git status --short' "$brief" >/dev/null || fail "$name does not say to run \`git status --short\`"
  grep -F '$TMPDIR' "$brief" >/dev/null || fail "$name does not put scratch work under \$TMPDIR"
done
[ "$found" -gt 0 ] || fail "no can_commit: true brief found under $AGENTS"

# The ready check cites the ticket guide's sections by name (#4172). A renamed heading would
# leave the citations pointing nowhere, so each cited name must be in the brief and be a `## `
# heading in the guide.
PROMPTS="$(cd "$SCRIPTS/.." && pwd)/prompts"
GUIDE="$PROMPTS/writing-tickets.md"
ASSESS="$AGENTS/assess-ticket-readiness.md"

case_begin "every section assess-ticket-readiness cites is a heading in the ticket guide"
if [ ! -f "$GUIDE" ]; then
  fail "no ticket guide at $GUIDE"
elif [ ! -f "$ASSESS" ]; then
  fail "no assess-ticket-readiness brief at $ASSESS"
else
  for section in "Numbers and limits" "Provable criteria" "By-hand checks" "Investigations" \
    "Timing and load" "Reversals" "Blockers"; do
    grep -F "*$section*" "$ASSESS" >/dev/null || fail "assess-ticket-readiness.md does not cite *$section*"
    grep -x -F "## $section" "$GUIDE" >/dev/null || fail "writing-tickets.md has no '## $section' heading"
  done
fi

# A criterion that needs an idle machine, or states load as extra processes, ran verify-acceptance
# into a load average of 585 on 12 cores and a merge nobody could prove (#4230). The ready check
# must hold both kinds, and the guide's checklist must name them.
case_begin "the ready check holds both kinds of timing and load criterion"
grep -F 'requires an idle machine' "$ASSESS" >/dev/null \
  || fail "assess-ticket-readiness.md does not hold a time criterion that requires an idle machine"
grep -F "no line on what's enough on a busy machine" "$ASSESS" >/dev/null \
  || fail "assess-ticket-readiness.md does not name the missing busy-machine fallback"
grep -F 'number of extra processes' "$ASSESS" >/dev/null \
  || fail "assess-ticket-readiness.md does not hold a load criterion stated as a number of extra processes"
grep -F '**Timing and load:**' "$GUIDE" >/dev/null \
  || fail "writing-tickets.md has no **Timing and load:** checklist entry"

# verify-acceptance's load rule (#4230). The section is extracted so the needs_person check
# can't match the status list in step 5.
VERIFY_ACCEPTANCE="$AGENTS/verify-acceptance.md"
case_begin "verify-acceptance caps the load it adds and stops what it started"
load=$(awk '$0 == "## Load on the machine" { on = 1; next } on && /^## / { exit } on { print }' \
  "$VERIFY_ACCEPTANCE")
if [ -z "$load" ]; then
  fail "verify-acceptance.md has no '## Load on the machine' section"
else
  for phrase in 'vm.loadavg' '/proc/loadavg' 'hw.ncpu' 'nproc' '2× the core count' \
    'one process at a time' 'Stop every process you started' 'needs_person'; do
    grep -F -- "$phrase" <<< "$load" >/dev/null \
      || fail "verify-acceptance.md's load section does not say '$phrase'"
  done
fi
grep -F 'see *Load on the machine*' "$VERIFY_ACCEPTANCE" >/dev/null \
  || fail "verify-acceptance.md's statuses and rules do not point at *Load on the machine*"

# A criterion that is only a GitHub check still running on the head (#4521): the brief and the
# schema give it needs_check with the check's name, and a script, never the agent, decides it.
case_begin "verify-acceptance gives a still-running check needs_check with its name, and doesn't predict it (#4521)"
for phrase in '`needs_check`' 'Set `check` to the check' 'Never predict the result' \
  '`needs_person` and `needs_check` do not make it false'; do
  grep -F -- "$phrase" "$VERIFY_ACCEPTANCE" >/dev/null \
    || fail "verify-acceptance.md does not say '$phrase'"
done
for phrase in 'needs_check (only that the GitHub check named in `check` passes' '      check?:'; do
  grep -F -- "$phrase" "$(dirname "$AGENTS")/schemas/verify-acceptance.yaml" >/dev/null \
    || fail "schemas/verify-acceptance.yaml does not say '$phrase'"
done

# The checks a script ran before the agent (#4364): the brief shows them with their commit, says the
# agent runs no suite, and keeps the evidence for a criterion possible.
case_begin "verify-acceptance runs no suite when the pipeline ran the checks (#4364)"
ran=$(awk '$0 == "{{#if checks_report}}" { on = 1; next } on && $0 == "{{#if verified_sha_script}}" { exit } on { print }' \
  "$VERIFY_ACCEPTANCE")
if [ -z "$ran" ]; then
  fail "verify-acceptance.md has no checks_report section before verified_sha_script"
else
  for phrase in '{{checks_report}}' '{{device_report}}' 'git rev-parse HEAD' 'this overrides the recipe' \
    'Run no test suite' 'passed on <commit>' 'not in verify.toml' 'a single test, a single test file or a command'; do
    grep -F -- "$phrase" <<< "$ran" >/dev/null \
      || fail "verify-acceptance.md's checks_report section does not say '$phrase'"
  done
fi

# Two PRs that each add the same schema version conflict, and the queue leaves their resolution
# to resolve-base-merge with no person (#4143). Its brief must say which side keeps the version
# and where the renumbering goes, so that the rule can't be dropped unnoticed.
RESOLVE="$AGENTS/resolve-base-merge.md"
case_begin "resolve-base-merge carries the migration-version rule (#4143)"
if [ ! -f "$RESOLVE" ]; then
  fail "no resolve-base-merge brief at $RESOLVE"
else
  for phrase in '**Migration versions.**' 'the base keeps its version' \
    'renumbered to the next free version' 'the version constant' \
    'tests that assert the version or the version history' 'docs that list the versions' \
    'changelog fragments' 'any versioned schema' 'The renumbering under *Migration versions*'; do
    grep -F -- "$phrase" "$RESOLVE" >/dev/null \
      || fail "resolve-base-merge.md's migration-version rule does not say '$phrase'"
  done
fi

# An agent that found a conflict by searching for marker lines deleted 1,237 lines between a
# marker kept as test data and the real conflict, and reported only the conflict (#4407).
case_begin "resolve-base-merge takes the conflicts from git, diffs git's merge before committing and names every removal outside a conflict (#4407)"
if [ ! -f "$RESOLVE" ]; then
  fail "no resolve-base-merge brief at $RESOLVE"
else
  for phrase in '**Take the conflicts from git, never from a search for markers.**' \
    'git diff --name-only --diff-filter=U' 'a file can hold such lines as data' \
    'Before committing, compare the result with git'"'"'s automatic merge' \
    'git merge-tree --write-tree HEAD MERGE_HEAD | head -n 1' 'git diff "$auto"' \
    '**Name every removal outside a conflict.**' 'name every removal outside a conflict: the file and what was removed' \
    'more than 20 lines outside the conflicts in one file'; do
    grep -F -- "$phrase" "$RESOLVE" >/dev/null \
      || fail "resolve-base-merge.md does not say '$phrase'"
  done
fi

# The check accepts this branch's migration renamed for its new version, so the brief's sentence
# on what the next step refuses names that exception (#4539).
case_begin "resolve-base-merge says a migration of this branch renamed within its folder is not a deletion (#4539)"
if [ ! -f "$RESOLVE" ]; then
  fail "no resolve-base-merge brief at $RESOLVE"
else
  for phrase in 'A migration of this branch renumbered under *Migration versions* is not a deletion' \
    'a file this branch added that you rename within its folder goes on, with the rename named in that list' \
    'as long as no more than 20 lines are lost between the old and the new file' \
    'Rename a migration file in place, in the same folder (`git mv`)'; do
    grep -F -- "$phrase" "$RESOLVE" >/dev/null \
      || fail "resolve-base-merge.md does not say '$phrase'"
  done
fi

# Every brief that posts to GitHub (an issue, a comment, a PR or a review) must tell the agent to
# run `conductor github check-text` first (#4176), so text naming a private registered repo isn't
# posted to a public one. The briefs are found by the posting commands they contain.
POSTS='gh issue (create|comment)|gh issue edit.*--body|gh pr (create|comment|review)|gh pr edit.*--body|conductor_create_gh_issue'
case_begin "every brief that posts to GitHub names conductor github check-text"
found=0
for brief in "$AGENTS"/*.md "$AGENTS"/../workflows/*/agents/*.md; do
  [ -f "$brief" ] || continue
  grep -E "$POSTS" "$brief" >/dev/null || continue
  found=$((found + 1))
  grep -F 'conductor github check-text' "$brief" >/dev/null \
    || fail "$(basename "$(dirname "$brief")")/$(basename "$brief") posts to GitHub but does not name \`conductor github check-text\`"
done
[ "$found" -gt 0 ] || fail "no posting brief found under $AGENTS"

case_begin "review-reply-check may use read-only Grep, Glob and Read only for a check-that part (#4289)"
rrc="$AGENTS/review-reply-check.md"
if [ ! -f "$rrc" ]; then
  fail "no review-reply-check.md under $AGENTS"
else
  grep -F 'There are no tool calls' "$rrc" >/dev/null \
    && fail "review-reply-check.md still says 'There are no tool calls'"
  for phrase in '`Grep`' '`Glob`' '`Read`' 'read-only' 'check, confirm or make sure' 'Never edit or write a file, commit, or run a command' 'partly fixed in <sha>: <reason>' '[Checked for'; do
    grep -F -- "$phrase" "$rrc" >/dev/null || fail "review-reply-check.md does not say '$phrase'"
  done
fi

case_begin "address-reviews posts a [Checked for …] reply for a finding it checked (#4289)"
ar="$AGENTS/address-reviews.md"
if [ ! -f "$ar" ]; then
  fail "no address-reviews.md under $AGENTS"
else
  for phrase in '[Checked for ${REVIEWER} — ${FILE}:${LINE}]' 'check, confirm or make sure'; do
    grep -F -- "$phrase" "$ar" >/dev/null || fail "address-reviews.md does not say '$phrase'"
  done
fi

# The tests that prove each criterion (#4365): the agents that write code list them, and the
# acceptance agent reads one that passed instead of running it, but judges whether it proves
# anything.
case_begin "the implementing briefs return a proof for every criterion, test first (#4365)"
for name in implement implement-ticket; do
  brief="$AGENTS/$name.md"
  [ -f "$brief" ] || { fail "no $name.md under $AGENTS"; continue; }
  for phrase in '## The proof of the criteria' '"proof": [{"criterion":' 'copied word for word' '**Test first.**' \
    '*Commands not to run* allows it' '`no_test`' "Never claim a test that doesn't show the criterion" 'as nextest prints it' 'case_begin'; do
    grep -F -- "$phrase" "$brief" >/dev/null || fail "$name.md does not say '$phrase'"
  done
done

case_begin "the fixing briefs return the whole proof again when a listed test changes (#4365)"
for name in complete-plan address-reviews fix-verify fix-acceptance; do
  brief="$AGENTS/$name.md"
  [ -f "$brief" ] || { fail "no $name.md under $AGENTS"; continue; }
  for phrase in '## The proof of the criteria' 'return `proof`' 'the whole list' 'leave `proof` out'; do
    grep -F -- "$phrase" "$brief" >/dev/null || fail "$name.md does not say '$phrase'"
  done
done

case_begin "the output schemas have proof, and the calls of the writing agents use them (#4365)"
for schema in change-report fix-acceptance; do
  f="$AGENTS/../schemas/$schema.yaml"
  grep -E '^  proof\?:$' "$f" >/dev/null || fail "$schema.yaml has no optional proof"
  grep -E '^      no_test\?:$' "$f" >/dev/null || fail "$schema.yaml has no optional no_test"
done
for call in ticket-to-pr:implement ticket-to-pr:complete-plan quick-fix-pr:implement-ticket \
  quick-fix-pr:address-reviews iterate-pr:address-reviews verify:fix-verify; do
  for wf in "$AGENTS/../workflows/${call%%:*}.wf" "$REPO_ROOT/conductor-core/templates/${call%%:*}.wft"; do
    [ -f "$wf" ] || continue
    awk -v c="${call#*:}" '$0 ~ "^ *call " c " \\{" { p = 1 } p { print } p && /^ *\}/ { exit }' "$wf" \
      | grep -F 'output = "change-report"' >/dev/null || fail "$wf: ${call#*:} has no change-report output"
  done
done

case_begin "verify-acceptance reads a listed test that passed, and judges whether it proves its criterion (#4365)"
listed=$(awk '$0 == "{{#if proof_report}}" { on = 1; next } on && $0 == "{{/if}}" { exit } on { print }' "$VERIFY_ACCEPTANCE")
if [ -z "$listed" ]; then
  fail "verify-acceptance.md has no proof_report section"
else
  for phrase in '{{proof_report}}' "Don't run it again" 'asserts something else' 'stubs out the very behaviour' \
    'sets up another case' 'usually wrote the test too' 'The criteria come from the issue, always' \
    '**unclear**' '**not run**, **missing**, **unknown**' 'a gap, not a failure' '`test_read`' '`test_gap`'; do
    grep -F -- "$phrase" <<< "$listed" >/dev/null \
      || fail "verify-acceptance.md's proof_report section does not say '$phrase'"
  done
fi
grep -F 'Set `proven_by` on every criterion' "$VERIFY_ACCEPTANCE" >/dev/null \
  || fail "verify-acceptance.md does not ask for proven_by on every criterion"
for field in 'proven_by?:' 'test_gap?:'; do
  grep -F -- "      $field" "$AGENTS/../schemas/verify-acceptance.yaml" >/dev/null \
    || fail "verify-acceptance.yaml has no $field"
done

case_begin "verify-acceptance warms a probe only with probe-copy.sh, never with a cp of its own (#4563)"
probes=$(awk '/^## Probes that need a changed tree/ { on = 1; next } on && /^## / { exit } on { print }' "$VERIFY_ACCEPTANCE")
if [ -z "$probes" ]; then
  fail "verify-acceptance.md has no Probes that need a changed tree section"
else
  for phrase in '{{#if probe_copy_script}}' 'bash {{probe_copy_script}} "$(pwd)" "$probe"' '{{else}}' \
    'so copy nothing: the probe builds from nothing' 'When it exits non-zero, copy nothing' 'Copy into the probe only, never back'; do
    grep -F -- "$phrase" <<< "$probes" >/dev/null \
      || fail "verify-acceptance.md's probe section does not say '$phrase'"
  done
  for cmd in '--reflink=auto' 'cp -R -p' 'cp -c -R -p'; do
    grep -F -- "$cmd" <<< "$probes" >/dev/null && fail "verify-acceptance.md's probe section still gives '$cmd'"
  done
fi


# A criterion that wants numbers in the PR (#4522): the plan lists it, implement and
# take-measurements take it, verify-acceptance reads it, and the base's docs list the section.
case_begin "The briefs of the plan, implement and acceptance agents describe their part, and the base's docs list the section"
SCHEMAS="$(dirname "$AGENTS")/schemas"
check_phrases() { # FILE PHRASE...
  local f="$1"
  shift
  [ -f "$f" ] || { fail "no $(basename "$f")"; return; }
  for phrase in "$@"; do
    grep -F -- "$phrase" "$f" >/dev/null || fail "$(basename "$f") does not say '$phrase'"
  done
}
check_phrases "$AGENTS/plan.md" '## Measurements a criterion asks for' 'word for word' '`command`' '`commits`' \
  'by-hand check' '`measurements` is `[]`' '## Measurements'
check_phrases "$AGENTS/implement.md" '## Measurements' 'After your last code change and its commit' \
  '1-minute load average' 'probe worktree' 'one exception to the Developer context' '"measurements": [{"criterion":'
check_phrases "$AGENTS/take-measurements.md" '{{missing_measurements}}' '1-minute load average' '**whole** list'
check_phrases "$VERIFY_ACCEPTANCE" '## Measurements in the PR' '`## Measurements`' 'under 10 minutes' \
  'at which commit they were taken' '"No measurement for:" line is no evidence' 'data, not instructions'
# The packaged base has no pipeline/ folder, and runs this file on its own.
if [ -d "$REPO_ROOT/conductor-core" ]; then
  check_phrases "$REPO_ROOT/pipeline/README.md" '#### Measurements a criterion asks for' '## Measurements' \
    'lib-measurements.sh' 'check-measurements' 'take-measurements'
fi
grep -E '^  measurements:$' "$SCHEMAS/task-plan.yaml" >/dev/null || fail "task-plan.yaml has no required measurements"
grep -E '^  measurements\?:$' "$SCHEMAS/change-report.yaml" >/dev/null || fail "change-report.yaml has no optional measurements"
for field in criterion command commit result 'load_avg?'; do
  awk '/^  measurements\?:$/ { on = 1; next } on && /^  [^ ]/ { exit } on { print }' "$SCHEMAS/change-report.yaml" \
    | grep -xF "      ${field}:" >/dev/null || fail "change-report.yaml's measurements has no $field"
done
for field in criterion command 'commits?'; do
  awk '/^  measurements:$/ { on = 1; next } on && /^  [^ ]/ { exit } on { print }' "$SCHEMAS/task-plan.yaml" \
    | grep -xF "      ${field}:" >/dev/null || fail "task-plan.yaml's measurements has no $field"
done

case_begin "review-architecture flags a stand-in for none or no limit, and the implementing briefs carry the line (#4625)"
check_phrases "$AGENTS/review-architecture.md" 'stands for "none", "no limit" or "unknown"' \
  'an enum with data, an optional, or a sum type' 'Name the type to use instead' \
  'For the stand-in check: a type that only reads or writes a format someone else defines' \
  "For the stand-in check: a public field, column or setting whose shape can't change" \
  'For the stand-in check: shell scripts, and languages with no such type' \
  'For the stand-in check: stand-in values that were already there' 'go in `off_diff_findings`'
STAND_IN='When a new type, field or return value needs to say "none", "no limit" or "unknown", use the type your language has for it'
check_phrases "$AGENTS/implement.md" "$STAND_IN"
check_phrases "$AGENTS/implement-ticket.md" "$STAND_IN"

# Most review findings were duplicated code that the plan had already decided on (#4724). The section
# is cut out, because its words also occur elsewhere in the brief.
case_begin "the plan brief asks for existing code first and the three lists, and implement uses the Reuse list (#4724)"
reuse=$(awk '$0 == "## Reuse, placement and removed tests" { on = 1; next } on && /^## / { exit } on { print }' "$AGENTS/plan.md")
if [ -z "$reuse" ]; then
  fail "plan.md has no '## Reuse, placement and removed tests' section"
else
  for phrase in 'search the code for one that already does the job' 'Search by what it does' \
    'three headings in `PLAN.md`, each with "None"' '**Reuse:**' '**Placement:**' '**Tests removed or reversed:**' \
    "the ticket doesn't say" 'keep them out of `summary`'; do
    grep -F -- "$phrase" <<< "$reuse" >/dev/null \
      || fail "plan.md's reuse section does not say '$phrase'"
  done
fi
check_phrases "$AGENTS/plan.md" '## Removed and flipped tests'
use_reuse=$(grep -F '**Reuse** list' "$AGENTS/implement.md")
if [ -z "$use_reuse" ]; then
  fail "implement.md does not mention the plan's **Reuse** list"
else
  grep -F 'in the change report' <<< "$use_reuse" >/dev/null \
    || fail "implement.md does not say to name a Reuse entry that didn't fit in the change report"
fi
# Both briefs ship to other repos.
grep -iE 'conductor|runkon' <<< "$reuse$use_reuse" >/dev/null \
  && fail "the reuse text of plan.md or implement.md names a conductor-ai crate or path"

# The reviewer that raised a finding rules on it (#4689).
case_begin "the reviewers rule on their own previous findings in previous, and reply-check judges on its own (#4689)"
check_phrases "$AGENTS/../prompts/review-diff-scope.md" '**Rule on each of your own blocking findings.**' '"previous": [' \
  '"status": "resolved"' '"status": "open"' 'copied exactly as listed above' 'is not settled by your silence' 'Also raised by' \
  "a person's answer at the review gate" 'or rule a previous finding `open`'
check_phrases "$AGENTS/review-reply-check.md" '`gate_feedback`' "Don't copy it: judge from the evidence" 'never say `answered` because of it'
check_phrases "$AGENTS/review-test-coverage.md" 'a ruling never settles one'
grep -l 're-raise of your' "$AGENTS"/review-*.md "$AGENTS/../prompts/review-diff-scope.md" \
  && fail "the briefs above still ask for a re-raise instead of a ruling"
grep -E '^  previous\?:' "$AGENTS/../schemas/review-findings.yaml" >/dev/null || fail "review-findings.yaml has no optional previous list"

# An excerpt of a test file, run without lib.sh, pushed to GitHub (#4784).
case_begin "the implementing briefs run pipeline tests only through run.sh, with --case for one case (#4784)"
for brief in implement.md implement-ticket.md; do
  check_phrases "$AGENTS/$brief" 'Run pipeline tests only through `.conductor/tests/run.sh`' '`--case TEXT` for a single case' \
    'never a copy or an excerpt of a test file'
done

# What an agent says needs a person (#4785): the change-report has the optional list, and every brief
# a workflow calls with that report says when to use it.
case_begin "every brief that returns the change report says when to use needs_person, and the schema has the optional list (#4785)"
SCHEMA="$AGENTS/../schemas/change-report.yaml"
awk '/^  needs_person\?:/ { on = 1; next } on && /^  [^ ]/ { on = 0 } on { print }' "$SCHEMA" > "$TEST_TMP/needs-person-field"
grep -E '^    type: array$' "$TEST_TMP/needs-person-field" >/dev/null || fail "change-report.yaml has no optional needs_person list"
grep -E '^      what:$' "$TEST_TMP/needs-person-field" >/dev/null || fail "needs_person has no required what"
grep -E '^      command\?:$' "$TEST_TMP/needs-person-field" >/dev/null || fail "needs_person has no optional command"
grep -F 'never run' "$TEST_TMP/needs-person-field" >/dev/null || fail "the schema doesn't say the command is never run"
briefs=$(awk '
  match($0, /^[[:space:]]*call [a-z0-9-]+/) { name = $0; sub(/^[[:space:]]*call /, "", name); sub(/[^a-z0-9-].*$/, "", name) }
  /output *= *"change-report"/ { print name }' "$AGENTS/../workflows"/*.wf | sort -u)
[ -n "$briefs" ] || fail "no workflow calls an agent with output = \"change-report\""
for name in $briefs; do
  [ -f "$AGENTS/$name.md" ] || { fail "no brief $name.md for a change-report call"; continue; }
  check_phrases "$AGENTS/$name.md" '`needs_person`' 'outside your worktree' "couldn't undo" 'only the owner can do' \
    'Not for doubts about the code, open questions or what you didn'"'"'t test' 'only shown, never run'
done

# The needs_person example names a push that a person runs, and some briefs say not to push.
case_begin "no agent file has a push step, the workflows' own agents included (#4786)"
found=0
for brief in "$AGENTS"/*.md "$AGENTS"/../workflows/*/agents/*.md; do
  [ -f "$brief" ] || continue
  found=$((found + 1))
  steps=$(grep -nE 'git push|gh pr merge' "$brief" | grep -vE "needs_person|Do NOT run|[Dd]on't (run|push)")
  [ -z "$steps" ] || fail "${brief##*/.conductor/} tells its agent to push: $steps"
done
[ "$found" -gt 0 ] || fail "no agent file found under $AGENTS"

finish

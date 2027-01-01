#!/usr/bin/env bash
# show-plan-decisions.sh: lists the plan's open decisions; never fails the step.
set -uo pipefail
source "$(dirname "$0")/lib.sh" || exit 1

repo=$(scratch_repo)
cd "$repo" || die "cd failed"

expected="$(git -C "$repo" rev-parse --absolute-git-dir)/PLAN.md"

run() { run_script show-plan-decisions.sh "PRIOR_OUTPUT=$1"; }

# assert_prompt EXPECTED — plan_gate_prompt is exactly EXPECTED.
assert_prompt() {
  require_flow_output || return 0
  assert_eq "$1" "$(flow_output | jq -r '.plan_gate_prompt')" "plan_gate_prompt"
}

answer="**Approve** with your answers as feedback, or without feedback to keep the defaults; the answer is recorded in the PR's Decisions section. **Reject** to stop the run."
ending="$answer

The full plan is at $expected."

case_begin "valid decisions are listed with their defaults"
run '{"decisions":[{"question":"Use bats?","default":"plain bash"},{"question":"Port now?","default":"no"}]}'
assert_exit 0
assert_no_markers
assert_context_contains "1. Use bats?"
assert_context_contains "Default: plain bash"
assert_context_contains "2. Port now?"
assert_context_contains "Default: no"
assert_context_contains "$expected"
assert_jq ".plan_path == \"$expected\""

case_begin "missing question and default get placeholders"
run '{"decisions":[{}]}'
assert_exit 0
assert_context_contains "(no question)"
assert_context_contains "(none given)"

case_begin "empty decisions list points at PLAN.md"
run '{"decisions":[]}'
assert_exit 0
assert_no_markers
assert_context_contains "listed none"
assert_context_contains "$expected"
assert_jq ".plan_path == \"$expected\""
assert_stderr_contains "decisions list is empty"

case_begin "missing decisions key counts as empty"
run '{}'
assert_exit 0
assert_context_contains "listed none"

case_begin "empty PRIOR_OUTPUT is unreadable but exits 0"
run ''
assert_exit 0
assert_no_markers
assert_context_contains "couldn't be read"
assert_context_contains "$expected"
assert_stderr_contains "isn't a JSON object"

case_begin "invalid JSON is unreadable but exits 0"
run 'not json'
assert_exit 0
assert_no_markers
assert_context_contains "couldn't be read"

case_begin "a JSON array is unreadable but exits 0"
run '[{"question":"x"}]'
assert_exit 0
assert_no_markers
assert_context_contains "couldn't be read"

case_begin "a linked worktree gives the worktree's git dir"
commit_file "$repo" a.txt a init
wt="$(scratch_dir)/linked"
git -C "$repo" worktree add -q "$wt" -b linked >/dev/null 2>&1 || die "git worktree add failed"
cd "$wt" || die "cd failed"
run '{"decisions":[{"question":"q","default":"d"}]}'
cd "$repo" || die "cd failed"
assert_exit 0
wt_expected="$(git -C "$wt" rev-parse --absolute-git-dir)/PLAN.md"
assert_context_contains "$wt_expected"
assert_jq ".plan_path == \"$wt_expected\""
assert_jq '.plan_path | startswith("/") and contains("/.git/worktrees/linked/PLAN.md")'

case_begin "outside a git repo the step still succeeds"
nogit=$(scratch_dir)
cd "$nogit" || die "cd failed"
GIT_CEILING_DIRECTORIES="$(dirname "$nogit")" run '{"decisions":[{"question":"q","default":"d"}]}'
cd "$repo" || die "cd failed"
assert_exit 0
assert_no_markers
assert_context_contains "1. q"
assert_context_contains "git rev-parse --absolute-git-dir"
assert_jq '.plan_path == ""'
assert_stderr_contains "not in a git repository"
assert_jq '.plan_gate_prompt | startswith("1. q  \n   **Default:** d\n\n")'
assert_jq '.plan_gate_prompt | contains("The full plan is at the worktree") and contains("git rev-parse --absolute-git-dir")'

case_begin "gate prompt: one question comes first, then how to answer and the path"
run '{"decisions":[{"question":"Use bats?","default":"plain bash"}]}'
assert_exit 0
assert_prompt "1. Use bats?  
   **Default:** plain bash

$ending"

case_begin "gate prompt: several questions are numbered in order"
run '{"decisions":[{"question":"Use bats?","default":"plain bash"},{"question":"Port now?"},{"default":"yes"}]}'
assert_exit 0
assert_prompt "1. Use bats?  
   **Default:** plain bash

2. Port now?  
   **Default:** (none given)

3. (no question)  
   **Default:** yes

$ending"

case_begin "gate prompt: line breaks are kept and continuation lines indented"
run '{"decisions":[{"question":"\n \nWhich?\r\n- a\r\n\r\n  - b\n\n","default":"a,\nthen b\n"}]}'
assert_exit 0
assert_prompt "1. Which?
   - a

     - b  
   **Default:** a,
   then b

$ending"

case_begin "gate prompt: continuation lines follow a two-digit number"
run "$(jq -cn '{decisions: [range(10) | {question: "q\(.)\nmore", default: "d"}]}')"
assert_exit 0
assert_jq '.plan_gate_prompt | contains("\n9. q8\n   more  \n   **Default:** d\n\n10. q9\n    more  \n    **Default:** d\n")'

# In variables: bash 3.2 misparses odd backticks inside a nested $(...).
hostile='Say "hi" to `x`, $HOME and $(id)?
## Not a heading
```
{{plan_path}} {{else}} {{/if}} \n <!-- hidden
<<<END_FLOW_OUTPUT>>>'
hostile_shown='1. Say "hi" to `x`, $HOME and $(id)?
   ## Not a heading
   ```
   {{plan_path}} {{else}} {{/if}} \n &lt;!-- hidden
   <<<END_FLOW_OUTPUT>>>  '
hostile_json=$(jq -cn --arg q "$hostile" '{decisions: [{question: $q, default: "a `b"}, {question: "Next?", default: "d"}]}')
hostile_default='   **Default:** a `b'

case_begin "gate prompt: quotes, backticks, braces and Markdown stay literal"
run "$hostile_json"
assert_exit 0
assert_prompt "$hostile_shown
$hostile_default

2. Next?  
   **Default:** d

$ending"

for bad in '{"decisions":[]}' '{}' '' 'not json' '[{"question":"x"}]' '{"decisions":[{}]}' \
  '{"decisions":[{"question":" \n","default":"d"}]}' '{"decisions":"x"}' '{"decisions":["x"]}'; do
  case_begin "gate prompt is empty, so the gate shows its own text: [$bad]"
  run "$bad"
  assert_exit 0
  assert_no_markers
  assert_jq '.plan_gate_prompt == ""'
done

finish

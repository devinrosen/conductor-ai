#!/usr/bin/env bash
# show-plan-decisions.sh — list the plan's open decisions before the
# human_review gate after plan (#3128).
# Emits plan_gate_prompt, the gate's whole prompt (#3784): the numbered questions
# with their defaults, then how to answer and where PLAN.md is. It is "" when the
# decisions can't be read or hold no question; the gate then shows its own text.
# The context lists them too. Also emits plan_path, PLAN.md's absolute path
# (#3334): the file lives in the worktree's git dir, not the worktree.
# Env: PRIOR_OUTPUT — the plan step's structured output (task-plan schema).
# Never fails the step: the gate still runs, pointing at PLAN.md if needed.
set -uo pipefail

# emit CONTEXT [GATE_PROMPT]
emit() {
  jq -cn --arg ctx "$1" --arg p "${plan_path}" --arg g "${2:-}" \
    '{markers: [], context: $ctx, plan_path: $p, plan_gate_prompt: $g}' \
    | { printf '<<<FLOW_OUTPUT>>>\n'; cat; printf '<<<END_FLOW_OUTPUT>>>\n'; }
}

if plan_dir=$(git rev-parse --absolute-git-dir 2>/dev/null) && [ -n "$plan_dir" ]; then
  plan_path="${plan_dir}/PLAN.md"
  plan_where="${plan_path}"
else
  plan_dir=""
  plan_path=""
  echo "show-plan-decisions: not in a git repository, can't resolve PLAN.md's path" >&2
  plan_where="the worktree's git directory (run \`git rev-parse --absolute-git-dir\` in the worktree to find it)"
fi
see_plan="See \"Decisions for the user\" in ${plan_where}."

if ! jq_err=$(jq -e 'type == "object"' <<< "${PRIOR_OUTPUT:-}" 2>&1 >/dev/null); then
  echo "show-plan-decisions: the plan's output isn't a JSON object: ${jq_err:-empty PRIOR_OUTPUT}" >&2
  emit "The plan flagged decisions for you, but its output couldn't be read. ${see_plan}"
  exit 0
fi

decisions=$(jq -r '
  (.decisions // []) | to_entries
  | map("\(.key + 1). \(.value.question // "(no question)")\n   Default: \(.value.default // "(none given)")")
  | join("\n")' <<< "${PRIOR_OUTPUT}")

if [ -z "${decisions}" ]; then
  echo "show-plan-decisions: needs_decision was set but the plan's decisions list is empty" >&2
  emit "The plan flagged decisions for you but listed none in its output. ${see_plan}"
  exit 0
fi

# The text of a question keeps its line breaks. Continuation lines are indented to the
# list item's text, so a heading or a code fence in it stays inside the item. It isn't
# backslash-escaped: some hosts show the prompt as plain text. The engine substitutes the
# prompt in one pass, so a {{name}} in it stays literal.
gate_prompt=$(jq -r --arg where "${plan_where}" '
  def blank: test("\\S") | not;
  def text_lines:
    (. // "") | tostring | gsub("\r\n?"; "\n") | gsub("<!--"; "&lt;!--") | split("\n")
    | until(length == 0 or (.[0] | blank | not); .[1:])
    | until(length == 0 or (.[-1] | blank | not); .[:-1])
    | if length > 0 then .[0] |= sub("^\\s+"; "") | .[-1] |= sub("\\s+$"; "") else . end;
  def or_else($text): if length == 0 then [$text] else . end;
  def indent($pad): if blank then "" else $pad + . end;
  [ .decisions[] | { q: (.question | text_lines), d: (.default | text_lines) } ]
  | if any(.[]; .q | length > 0) then
      ( [ to_entries[]
          | "\(.key + 1). " as $marker
          | ($marker | gsub("."; " ")) as $pad
          | (.value.q | or_else("(no question)") | .[-1] += "  ") as $q
          | (.value.d | or_else("(none given)")) as $d
          | $marker + $q[0], ($q[1:][] | indent($pad)),
            $pad + "**Default:** " + $d[0], ($d[1:][] | indent($pad)),
            "" ]
        + [ "**Approve** with your answers as feedback, or without feedback to keep the defaults; "
            + "the answer is recorded in the PR\u0027s Decisions section. **Reject** to stop the run.",
            "",
            "The full plan is at \($where)." ]
      ) | join("\n")
    else "" end' <<< "${PRIOR_OUTPUT}") || gate_prompt=""

emit "The plan needs your decision before implementing:

${decisions}

The full plan is at ${plan_where}.

Approve the gate with your answers as feedback, or approve without feedback to keep the defaults. Reject to stop the run." "${gate_prompt}"

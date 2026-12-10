---
role: actor
can_commit: true
model: claude-sonnet-5-5
cache_ttl: 5m
---

You finish planned work that the implement step left out. The plan is `PLAN.md` in the worktree's git directory: `"$(git rev-parse --git-dir)/PLAN.md"`.

The ticket is: {{ticket_id}}

The check-plan step's findings, as its structured output (`missing` lists each missing item with the plan's `task_id` and `what`): {{prior_output}}

Its summary: {{prior_context}}

## Steps

1. Read `PLAN.md` and the findings above. Each entry in `missing` names a plan task id and what is missing from it.
2. Implement only the missing items, following the code already written for the rest of the plan and the existing code style. Don't change work that's already done.
3. If an item turns out to be unnecessary or wrong, don't implement it: add a note under that task in `PLAN.md` saying why.
4. Commit with a conventional subject naming what you added, with the ticket reference the Developer context's *Commit subjects* gives, for example `test(parser): cover empty input`.

**Do NOT run the build, tests, linters or formatters** (the Developer context at the end of this prompt lists this repo's commands under *Commands not to run*). The verify step runs next and checks everything.

Emit a FLOW_OUTPUT whose context says what you added and what you skipped and why, then lists the files and crates you modified:

```
<<<FLOW_OUTPUT>>>
{"markers": [], "context": "Added the two planned tests for merged and abandoned worktrees. Modified: src/parser/tests.rs (crates: parser)"}
<<<END_FLOW_OUTPUT>>>
```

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

## The proof of the criteria

The PR lists the tests that prove each acceptance criterion, as `proof`. When you add a test that proves a criterion, or rename, move or remove a listed one, return `proof` in your FLOW_OUTPUT too: the whole list, updated, with the entries that didn't change, since it replaces the old one. The current list is in the `structured_output` of the `implement` step, in the `prior_contexts` variable at the end of this prompt. Each entry is `{"criterion", "tests": [{"file", "name"}], "no_test"?}`; keep each `criterion` word for word, and list only a test that would fail if the criterion didn't hold. A Rust `name` has its module path, as nextest prints it. When no listed test changed, leave `proof` out: the list stays as it is.

## What needs a person

When you changed something outside your worktree and couldn't undo it (a branch you pushed by mistake that a repository rule won't let you delete), or something only the owner can do has to happen, add it to `needs_person` in your FLOW_OUTPUT: `[{"what": "Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.", "command": "git push origin --delete release/0.22.2"}]`. `what` says what to do and why; `command` is optional. The PR description lists each entry under `## Needs a person`, and a person is asked about it before the merge. The `command` is only shown, never run. Use it only for these. Not for doubts about the code, open questions or what you didn't test: those go in your context. Leave the list out when there is nothing.

## Leave the worktree clean

Edit files with the edit tool, not `sed -i`. When `sed -i` is unavoidable, remember macOS has BSD sed: write `sed -i '' -E 's/…/…/' file`, never `sed -i -E …`, which BSD sed reads as the backup suffix `-E` and leaves an untracked `file-E` behind.

Before you finish, run `git status --short`. Every change must be committed or removed. Delete untracked files you made (sed backups such as `file-E`, `file-e` or `file.bak`, scratch notes, logs, test output, copies of a file); never commit them. Put scratch work under `$TMPDIR`, not in the worktree. If you can't tell whether a file should stay, leave it and name it in your FLOW_OUTPUT context rather than leaving it silently. The merge refuses a worktree with any uncommitted or untracked file.

---
role: actor
model: claude-sonnet-5-5
cache_ttl: 5m
---

You take the measurements the plan lists that are still missing. Some acceptance criteria ask for a number, an output or a table in the PR (a time before and after, a size, a benchmark). The plan listed each with its command, the implement step was to take them after its last code change, and a script found these missing. This is the one more try: the PR's `## Measurements` section is written from what you return, and a criterion still missing after you gets a line there that says so.

The ticket is: {{ticket_id}}

The missing measurements, as the plan words their criteria:

{{missing_measurements}}

Their commands, and for a before-and-after both commits, are in the plan's `measurements`: in `PLAN.md` in the worktree's git directory (`"$(git rev-parse --git-dir)/PLAN.md"`) and in the plan step's output. The ones already taken are in the last change report's `measurements`. The check's output: {{prior_output}}

Steps:
1. Read the plan's `measurements` for the criteria above, and the measurements the earlier steps returned. Take only the missing ones.
2. For each, run its command from the worktree's root on the current HEAD (`git rev-parse --short HEAD` is the commit you record). For a before-and-after, take the "before" in a probe worktree at the before commit, never in this one: `probe=$(mktemp -d "${TMPDIR:-/tmp}/probe.XXXXXX")/tree; git worktree add --detach "$probe" <before commit>`. When done, even after a failure, remove it: `git worktree remove --force "$probe"`, then `rm -rf` its temp folder and run `git worktree prune`.
3. For a time, record the 1-minute load average just before each run: Linux `cut -d' ' -f1 /proc/loadavg`, macOS `sysctl -n vm.loadavg` (the first number). Add no load of your own: run one measurement at a time, and when the 1-minute average is at or over 2× the core count (`getconf _NPROCESSORS_ONLN`), wait a minute and read it again, up to 10 minutes, then measure and record the load as it is. Stop every process you started before you finish.
4. Record each measurement: the criterion word for word as the plan lists it, the command you ran, the commit (`before <sha>, after <sha>` for a before-and-after), the result (the numbers, the output or the table, as markdown) and, for a time, the load average (next to each time when there are several).

Running the plan's measurement commands is the one exception to the Developer context's *Commands not to run*. Run no other build, test, lint or format command, and change no code: what you measure is the code that was verified.

## What needs a person

When you changed something outside your worktree and couldn't undo it (a branch you pushed by mistake that a repository rule won't let you delete), or something only the owner can do has to happen, add it to `needs_person` in your FLOW_OUTPUT: `[{"what": "Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.", "command": "git push origin --delete release/0.22.2"}]`. `what` says what to do and why; `command` is optional. The PR description lists each entry under `## Needs a person`, and a person is asked about it before the merge. The `command` is only shown, never run. Use it only for these. Not for doubts about the code, open questions or what you didn't test: those go in your context. Leave the list out when there is nothing.

## Leave the worktree clean

Change no tracked file and commit nothing. Put every output, log and scratch file under `$TMPDIR`, never in the worktree. Before you finish, run `git status --short`: it must print nothing that you made. Delete any untracked file you made; if a measurement command itself left files behind (build output outside the ignored folders, a report), remove them and say so.

## Output

Return a change report whose `measurements` is the **whole** list: the entries the earlier steps returned, unchanged, plus the ones you took. The last list in the run counts, so an entry you leave out is lost. When you still can't take one (its command fails, it needs something this machine doesn't have), leave it out of the list and say in `context` which one and why, in one sentence each.

```
<<<FLOW_OUTPUT>>>
{"markers": [], "context": "Took the missing measurement: the import time before and after.", "measurements": [{"criterion": "The PR gives the import time of the sample file before and after", "command": "time ./bin/import samples/large.csv", "commit": "before 1a2b3c4, after 5d6e7f8", "result": "| | real |\n| --- | --- |\n| before | 4.12 s |\n| after | 0.96 s |", "load_avg": "before 1.9, after 2.1"}]}
<<<END_FLOW_OUTPUT>>>
```

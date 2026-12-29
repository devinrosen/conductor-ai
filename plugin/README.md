# conductor — Claude Code plugin

Reports interactive Claude Code sessions to conductor (RFC 021) by calling
`conductor session hook` on `SessionStart`, `UserPromptSubmit`, `PermissionRequest`,
`PostToolUse`, `PostToolUseFailure`, `Stop` and `SessionEnd`. Sessions started in a
conductor worktree, whether by conductor or by hand, then show up in the TUI and the iPhone app.
Sessions in a registered repo's main checkout are recorded too, so `conductor session open
<repo>` can focus or resume them, but have no view in either.

## Install

```bash
claude plugin marketplace add devinrosen/conductor-ai
claude plugin install conductor@conductor-ai
```

If you installed another plugin named `conductor` from a different marketplace, remove it first:

```bash
claude plugin uninstall conductor@<marketplace>
```

## Requirements

- `conductor` >= 0.17.0 on `PATH`. With an older binary the hooks are silent no-ops.
- Unix (macOS/Linux): the wrapper is POSIX `sh`.

## What is tracked

Only attended (interactive) sessions whose `cwd` is inside an **active** conductor worktree, or
that start exactly in a registered repo's main checkout (its `local_path`, not a subdirectory).
Everything else is a silent no-op: headless `claude -p` sessions (including conductor's own
workflow agents), unregistered projects, merged or abandoned worktrees.

The wrapper always exits 0 with no output. Set `CONDUCTOR_SESSION_HOOK_DEBUG=1` to keep stderr.

## Milestone queue tools

`conductor_queue_status` (the runner's state, and each item's state, run, PR, the blockers a waiting item waits on, in any repo, and in `waiting_gate` the gate where a run or merge waits for a person, with the `run_id` and `step_id` to answer it with, in `waiting_for_slot` the answered gate of a run that waits for a free slot, and in `waiting_for_merge` the approved or merging item with the same repo and base that a ready item waits for, or the merge that an answered one lets go first, and in `delayed_step` a step that takes longer than usual; leaves out finished (`merged`, `closed` and `cancelled`) items and returns their count in `finished_hidden`, and `all: true` returns every item; refreshes pending/ready through `gh`), `conductor_queue_show` (everything about one item, read only and without asking GitHub: the item as `conductor_queue_status` has it, what it waits for (the ready check's questions in full, or the gate's prompt, run ID, step ID and whether an agent may answer it), each run of a failure down to the failed step with its whole error, the step at work in each run, the newest review's blocking findings, and the commands that can come next), `conductor_queue_wait` (blocks until an item's run or merge waits at a gate, an item failed or needs a sign-off, nothing is left to run, a step is `stalled` (past its usual time with no progress) or `slow` (past its usual time), the runner is gone or the timeout passes, and returns the items behind it with their reason and run ID; `repo` limits it to those repos' items; `ignore` names items whose present gate, failure or hold doesn't end the wait, and which are returned with `ignored: true` while they still wait; `since` takes the `cursor` every result has, so what that result reported doesn't end the wait while it stays the same, and those items are returned with `seen: true`; writes only which slow and stalled steps it has reported), `conductor_queue_add` (a milestone's open tickets or a list of tickets, skipping those already queued or already merged into the base, and umbrella issues that other issues name in a `Part k/M of #U` header; a named umbrella needs `force: true`; with `before` or `after` the tickets go as one block directly before or after a queued ticket, with `first: true` ahead of every ticket not yet started (pending or ready), and with `last: true` at the end, the default; at most one of the four, and `placed` says where) `conductor_queue_remove`, `conductor_queue_move` (moves one or several tickets, as a block in the order given, directly before or after another queued ticket, `first: true` ahead of every ticket not yet started while started items keep their places, or `last: true` behind every item; exactly one of the four; order matters only for items not yet started), `conductor_queue_clear` (removes every pending, ready, failed or waiting item, optionally one `repo`'s, and keeps and lists the in-flight ones; `dry_run: true` only lists them), `conductor_queue_run` (starts the detached queue runner, one per machine, or reports the live one), `conductor_queue_stop` (the runner stops starting items and exits; started runs keep going), `conductor_queue_pause` (holds the queue while the runner stays up: runs in flight go on and are recorded, nothing new starts, and approved items wait unless `let_merges_finish`; `for` ends it by itself; stored, so it outlasts a runner restart) and `conductor_queue_resume` (ends the pause), `conductor_queue_pool_list` (the pools in which runs and items take turns, `agent`, `check`, one `merge:<repo>/<base>` per merge lane, `compute` (builds and test suites) and the repos' own: the size of each, whether it is from the config or set live, and who has or waits for a place, by ticket or workflow, and in `unpooled` the running steps in no pool), `conductor_queue_pool_set` (gives a pool or a pattern such as `merge:*` another `capacity` while the runner goes on, until a reset or the end of `for`; 0 holds it, holders keep their places, and a change of `agent` also returns the latest usage reading) and `conductor_queue_pool_reset` (back to the config's size), `conductor_queue_approve` (signs off on an item whose PR's review was a COMMENT, so the runner merges it; only for a repo with a pipeline base before 0.31.0, because a newer `verify-and-merge` asks at its `human_review` gate, which `conductor_approve_gate` answers) `conductor_queue_retry` (re-queues a failed item, optionally resuming its run from a step; the items waiting behind it go back to pending; with `after`, the retry waits for another queued ticket to merge, shown in `waiting_after`) `conductor_queue_recheck` (runs the ready check again on a ticket that hasn't started, also one that passed; the ticket keeps its place and doesn't start before the check ends) `conductor_queue_answer` (answers a ticket its ready check held: posts the text on its GitHub issue, syncs the issue with its "blocked by" links and their state, and checks it again, in one call; a text that names a private registered repo is refused and nothing is posted) `conductor_queue_fixing` (marks a failed item as being fixed, with a note, for a few hours, shown in `being_fixed`; `clear` removes the mark) and `conductor_queue_hold` (holds an unfinished item's merge until another queued ticket merges, shown in `waiting_after` with `hold: true`; its run goes on, and `clear` ends the hold). They share their logic with `conductor queue status|show|wait|add|remove|move|clear|run|stop|pause|resume|pool|approve|retry|recheck|answer|fixing|hold`. The status JSON has a `runner` object (pid, heartbeat, stop request, admission hold, last error, `pause`, the queue pause in force, and `pools_set_live`, the pools whose size was set live) and `in_flight` (true while an item is running or merging, or an approved one can still merge). The runner starts ready items while one of the `[queue] max_concurrent` (default 1) agent slots is free and moves each along as its run does. A run that fails marks its item failed (state `parked` in the JSON, with the failing step, a `queue.item_parked` notification and, in `retry`, what a retry can do), and every item that depends on it waits on it, while independent items keep starting; a usage-limit failure resumes after the reset instead. The runner also resumes runs whose engine died, for example in a reboot, queued or not. An approved item is merged next by verify-and-merge, one at a time per repo and base, and a merge that waits at a gate lets others pass (merging, merged, or failed or waiting for a sign-off with a reason and a `queue.item_parked` notification). `queue.empty` fires when nothing is left to run.

## Pipeline tools

`conductor_pipeline_drift` (`repo` required, `base` optional) compares a repo's `.conductor/` workflows, scripts, agents, prompts, schemas and tests with conductor-ai's and returns the same JSON as `conductor pipeline drift --json`: unchanged copies, overrides (lines added and removed), missing and repo-only files, and `drift`. The reference is the git ref `base` when given, else the base pinned in the repo's `.conductor/pipeline.toml` (downloaded into `~/.conductor/pipeline-base/` on first use; `conductor pipeline fetch` fills it ahead of time), else the installed version's tag. The first use without a registered conductor-ai checkout clones it over the network.

`conductor_pipeline_bump` (`repo` and `version` required; `ticket`, `from`, `dry_run` and `keep_stale` optional) moves a repo to a newer pipeline base and opens the PR, like `conductor pipeline bump <version> --repo <slug> --json`: a worktree `chore-pipeline-base-X-Y-Z`, the new pin, every repo file identical to the new base deleted, and every unchanged copy of the old base too unless `keep_stale` (a warning names each deleted path found under `.github/`), the remaining overrides listed (never deleted), `workflow validate --all` and the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr`, `quick-fix-pr` and `verify-and-merge`, then a commit of `.conductor/`, a push and a PR with the release notes of every version skipped. A failed check is a tool error naming it and the worktree path, with nothing committed or pushed. It takes a minute or more.

## Skills

- **`/conductor-postmortem`** (#3247): at the end of a session, reviews the session's conductor
  runs (`conductor_list_runs`, `conductor_run_stats`, `conductor_get_review` for a review's findings, `conductor_get_step_log` with `mode=timeline` for where an agent step's time went, `conductor_usage` for the latest usage-window reading and its estimate; `conductor usage --refresh` probes for a fresh one, and `[usage] probe` / `probe_after_secs` in config.toml control automatic probing; `conductor_run_workflow` and `conductor_resume_run` refuse a run that won't fit in the usage window, with the numbers and `resets_at`, unless `force: true`, and `conductor usage check <workflow> --repo <slug> --json` returns that decision; a run that failed on a usage limit shows its `resume_after`, `[usage] auto_resume = true` starts a detached waiter that resumes it after the reset, and `conductor_cancel_run` stops that waiter; `conductor_dismiss_run` marks an ended run dismissed, and `conductor_list_runs` with `exclude_dismissed=true` leaves it out) and the conversation for workflow-engine
  and pipeline bugs and improvements. It drafts issues with evidence, routes runkon engine
  findings to `runkon/runkon`, checks for duplicates, and files only the drafts you approve.
  It needs the conductor MCP server and an authenticated `gh`. It is not a general session retro;
  for that, use the `session` plugin's `/postmortem`.

- **`/conductor-queue-reset`** (#3878): stops, clears or unpauses the milestone queue with
  `conductor_queue_status`, `conductor_queue_stop`, `conductor_queue_clear`,
  `conductor_queue_remove` and `conductor_queue_run`, after a fresh `conductor usage --json`
  reading for an unpause. It never writes to the database or cancels an in-flight run unless
  asked, and reports what was removed, what is still in flight and the runner's state. It needs
  the conductor MCP server, or uses the CLI equivalents it lists.

- **`/conductor-queue-watch`** (#4175): watches the milestone queue while it works. It runs one
  `conductor queue wait --exit-on gate,parked,stalled,done,runner-gone --json` in the background
  (or `conductor_queue_wait` with `exit_on`), never a polling script, and handles what it returns:
  a review gate or a `human_review` sign-off (`conductor_get_review`, `conductor_approve_gate`,
  `conductor_reject_gate` with feedback a fix agent can act on), a failed or already-fixed item
  (`conductor_queue_retry` with an action from `retry.options`, `conductor_queue_fixing` while
  fixing), a ticket its ready check held (answers checked against the item's base branch, then
  `conductor_queue_answer`, or `conductor_queue_approve`), a stalled step (`conductor_get_step_log` with
  `mode=timeline`) and a runner that is gone (`conductor_queue_run`). For an item that stays with the
  owner it passes `--ignore`, so the wait goes on for the others, and on every wait after the first
  it passes the last result's `cursor` as `--since`, so the wait ends only for what is new. After each action it reports
  in one short message and waits again. Its "Watch modes" section lets it look after the queue
  unattended: what an agent may do comes from the machine's watch mode (set only by a person, with
  `conductor queue watch-mode`) and the repo's `[queue.agent]` policy, read from `queue status`'s
  `watch_mode`, with the mode's cost cap passed to the wait. The owner's CLAUDE.md and memory can only
  narrow that. A refused call leaves the item to the owner, and the report for when they're back
  starts from `conductor queue recap`.
  It needs the conductor MCP server, or uses the CLI equivalents it lists.

- **`/conductor-report-bug`** (#4599): files one bug report in `devinrosen/conductor-ai` from any
  account or machine, by the rules in `docs/reporting-bugs.md`. It collects the versions and the
  evidence, searches open and closed issues and offers a comment on one already filed, checks the
  title and body with `conductor github check-text` and rewords on a refusal, and posts only after
  a person's clear yes; with no person to ask, it leaves the files and says where. It files with the
  label `needs-triage`, or without it when the account can't set labels. It needs an authenticated
  `gh`.

## Scope

Session hooks and the `conductor-postmortem`, `conductor-queue-reset`, `conductor-queue-watch` and `conductor-report-bug` skills. The MCP server is still registered by
`conductor setup install`, and the workflow authoring skills (`conductor-workflow-create`,
`conductor-workflow-update`) stay project-scoped.

The plugin version tracks the conductor release; the release commit bumps both.

## Caveat for launchers

Do not also pass `--settings` with these same hooks to `claude` when the plugin is installed,
or every event fires twice (#3158).

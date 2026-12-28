---
name: conductor-queue-reset
description: Stop, clear or unpause conductor's milestone queue with supported commands, never a database write. Use when the user asks to stop, pause, clear, empty or reset the queue, to remove everything that is queued, to unpause it, or says the queue runner won't start anything (for example after a usage hold or a switch of Claude account).
---

# conductor-queue-reset

Stop, clear or unpause the milestone queue through conductor's own commands, and report what happened. Each section below stands alone: do only what the user asked for.

**Never write to `~/.conductor/conductor.db`.** No `sqlite3`, no `UPDATE` or `DELETE` on the `runkon_queue_*` and `runkon_pool_*` tables. Every step here has a command; if one seems missing, stop and say so instead of improvising a write.

**Never cancel a run** (`conductor_cancel_run`) to make a stop or a clear complete, unless the user asks for that run by name or explicitly says to cancel in-flight work.

## Start with the status

Call `conductor_queue_status` (`all: false`). Note:

- The `runner` object: `running`, `pid`, `heartbeat_at`, `stop_requested_at`, `admission_hold_until`, `admission_message`, `last_error`.
- The items **in flight**: state `running`, `gated`, `approved` or `merging`. A run, gate or merge is live for each; no command removes them. For a gated item, `waiting_gate` names the gate (`run_id`, `step_id`).
- The items that can be removed: `pending`, `ready` and `parked` (shown as failed, sign-off or waiting).

## Stop

1. Read the status (above) and name the in-flight items to the user.
2. Call `conductor_queue_stop`. The runner stops starting items and exits at its next poll.
3. Tell the user what a stop does not do:
   - Runs already started live in their own processes and keep going.
   - A gated item still waits for its gate to be answered.
   - An approved item is merged only when a runner runs again; nothing merges while it is stopped.
   - A run that needs a free slot, or whose process died, stays `waiting` or `running` until a runner runs again.
   - `conductor_queue_run` starts a runner again, which picks the in-flight items back up.
4. Call `conductor_queue_status` again with `brief: true` and confirm `stop_requested_at` is set, or that `running` is false.

## Clear

1. Read the status (above).
2. If the user didn't name tickets, preview first: `conductor_queue_clear` with `dry_run: true` (and `repo` when they named one repo). It lists `removed` (what would go) and `in_flight` (what stays) and removes nothing. Show the user the list when it holds anything they might not expect, such as failed items they may want to retry.
3. Remove:
   - Everything not in flight: `conductor_queue_clear` (optionally `repo`). Pending, ready, failed and waiting items go; in-flight items are kept and returned in `in_flight`; finished (merged, closed and cancelled) items are history and stay.
   - Only named tickets: `conductor_queue_remove` with `tickets`. It refuses the whole call if any named item is in flight; then remove the others and report the busy one.
4. Removing a failed item leaves its worktree (and any open PR) behind. Say so, and name the worktrees if the status showed them; don't delete them unless asked.
5. Call `conductor_queue_status` again with `brief: true` and confirm that only the in-flight items (if any) are left.

If the user also wants the queue stopped, do **Stop** first, so the runner doesn't start a ready item while you clear.

## Unpause after a usage hold

A hold shows as `runner.admission_hold_until` with `admission_message` in the status: the runner refused a ticket run on a usage reading and won't start a ticket run or ticket check, or a `--from-step` resume, before that time. Runs that were started go on. The hold can outlive its cause, for example after a switch to another Claude account or once the window has room again.

1. Take a fresh reading: `conductor usage --json`. Note `reading.five_hour.used_percentage`, `reading.five_hour.resets_at`, `reading.seven_day.used_percentage` and `age_seconds`. It probes when the last reading is older than 10 minutes.
2. Ask for the admission decision: `conductor usage check ticket-to-pr --repo <slug> --json` (the queue's workflow and the repo of the next ready item). Read `admitted`.
3. If it would be refused: leave the hold, report the reading and `resets_at`, and stop. Don't start anything else.
4. If it would be admitted: call `conductor_queue_run`. On a live runner it clears the hold (and cancels a pending stop); with no runner, the new runner clears the hold when it claims the queue. Clearing the hold forces nothing: the next launch is checked again as usual.
5. Call `conductor_queue_status` again with `brief: true`. Confirm `admission_hold_until` is `null`, and that the next ready item becomes `running` within a poll or two. If it doesn't, say why: a new hold from a fresh refusal, all `max_concurrent` agent slots taken, an approved or merging item on the same base, items still waiting on blockers, or `last_error`.

## What to report

- What was removed (each `<repo>#<n>`), or that nothing was.
- What is still in flight, with each item's state and its run ID, or its gate for a gated item.
- The runner's state: running (pid) or not, a pending stop, a hold (until when, and why), the last error.
- Worktrees left behind by removed failed items.

## Without the MCP server

The same steps work from the CLI:

| MCP | CLI |
|---|---|
| `conductor_queue_status` | `conductor queue status --json` |
| `conductor_queue_status` with `brief: true` | `conductor queue status --brief --json` |
| `conductor_queue_stop` | `conductor queue stop` |
| `conductor_queue_clear` with `dry_run: true` | `conductor queue clear --json` |
| `conductor_queue_clear` | `conductor queue clear --yes --json` |
| `conductor_queue_remove` | `conductor queue remove <ticket>...` |
| `conductor_queue_run` | `conductor queue run` |

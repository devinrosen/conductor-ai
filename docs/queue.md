# The milestone queue runner

Part of the milestone queue ([#3146](https://github.com/devinrosen/conductor-ai/issues/3146)).
`conductor queue add|status|remove|move` manage the queue (`queue_items`); this page covers the
runner (#3495) that works through it.

## Commands

- `conductor queue run` starts the runner: one detached process per machine. If one is already
  running it says so and cancels a pending stop. `--foreground` runs the loop in the current
  process (what the detached process execs; handy for debugging). Output goes to
  `~/.conductor/logs/queue-runner.log`.
- `conductor queue stop` asks the runner to stop starting items and exit at its next poll.
  Runs already started live in their own processes and keep going. `queue run` starts a new
  runner, which picks them up again.
- `conductor queue status` shows the runner (PID, heartbeat age, a pending stop, an admission
  hold, the last error) above the items. `--json` and `conductor_queue_status` carry the same in
  a `runner` object.
- MCP: `conductor_queue_run` and `conductor_queue_stop`.

## Config

```toml
[queue]
max_concurrent = 1   # items running at once; a run waiting at a human gate doesn't count
poll_secs = 10       # seconds between polls
```

## What the runner does each poll

1. Heartbeats on the `queue_runner` row. A runner whose process is gone, or whose heartbeat is
   older than 3 polls (at least 60 s), is replaced by the next `queue run`.
2. Watches `running` and `gated` items through the database, as `conductor workflow wait` does:

   | The run | The item becomes |
   |---|---|
   | live, a human gate waiting | `gated` (frees its slot) |
   | live again after the gate | `running` |
   | completed, its last `review-pr` run approved | `approved`, with the PR number |
   | completed without an approved review | `failed`, with the reason |
   | failed, or cancelled, or deleted | `failed`, with the reason |
   | failed on a usage limit with a resume pending (#3492) | stays `running`: it will be resumed |

   `failed` is where part 4 (#3497) takes over; until then nothing retries it.
3. Starts `ready` items in queue order while fewer than `max_concurrent` are `running`: the
   usage admission check (#3491), a worktree from the item's base branch, then the item's
   workflow through `workflow launch-detached`. A refusal leaves the item `ready` and holds
   starts until the window resets (15 minutes when the refusal names no reset time); the hold
   shows in `queue status`.

The item is marked `running` with its worktree before the run is launched. After a crash the
new runner matches an item that has no recorded run to the run started in its worktree, so
nothing starts twice. An item with neither a run nor a recent start goes back to `ready`.

## Running a build from a branch with a new migration

The runner opens `~/.conductor/conductor.db` like every binary does. Never run a branch's
build against the real home when the branch adds a migration (the older installed binaries are
then locked out); use a scratch `CONDUCTOR_HOME`.

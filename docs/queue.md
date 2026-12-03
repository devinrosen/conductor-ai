# The milestone queue runner

Part of the milestone queue ([#3146](https://github.com/devinrosen/conductor-ai/issues/3146)).
`conductor queue add|status|remove|move` manage the queue (`queue_items`); this page covers the
runner (#3495) that works through it, and the merge lane (#3496) that merges what it approves.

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
- `conductor queue approve <ticket>` signs off on an item parked because its PR's review was
  posted as a COMMENT (see [Merging](#merging)). `queue status` shows such an item as `sign-off`.
- MCP: `conductor_queue_run`, `conductor_queue_stop` and `conductor_queue_approve`.

## Config

```toml
[queue]
max_concurrent = 1   # items running at once; a run waiting at a human gate doesn't count
poll_secs = 10       # seconds between polls
```

## What the runner does each poll

1. Heartbeats on the `queue_runner` row. A runner whose process is gone, or whose heartbeat is
   older than 3 polls (at least 60 s), is replaced by the next `queue run`.
2. Watches `running`, `gated` and `merging` items through the database, as `conductor workflow wait` does:

   | The run | The item becomes |
   |---|---|
   | live, a human gate waiting | `gated` (frees its slot) |
   | live again after the gate | `running` |
   | completed, its last `review-pr` run approved | `approved`, with the PR number |
   | completed without an approved review | `failed`, with the reason |
   | failed, or cancelled, or deleted | `failed`, with the reason |
   | failed on a usage limit with a resume pending (#3492) | stays `running`: it will be resumed |

   `failed` is where part 4 (#3497) takes over; until then nothing retries it. A `merging`
   item is watched too: see [Merging](#merging).
3. Starts the next merge (see [Merging](#merging)), before any start, because a merged item
   unblocks its dependents.
4. Starts `ready` items in queue order while fewer than `max_concurrent` are `running`: the
   usage admission check (#3491), a worktree from the item's base branch, then the item's
   workflow through `workflow launch-detached`. A refusal leaves the item `ready` and holds
   starts until the window resets (15 minutes when the refusal names no reset time); the hold
   shows in `queue status`.

The item is marked `running` with its worktree before the run is launched. After a crash the
new runner matches an item that has no recorded run to the run started in its worktree, so
nothing starts twice. An item with neither a run nor a recent start goes back to `ready`.

## Merging

An `approved` item is merged by `verify-and-merge` ([docs](workflow/verify-and-merge.md)), so
nobody merges PRs by hand and the dependents that waited on the merge get going.

- **One at a time.** The runner starts the first `approved` item in queue order only when no
  item is `merging`, so each merge sees the base the previous one left. The lane is outside
  `max_concurrent`: a merge neither counts toward it nor waits for a free slot. A merge run
  waiting at a gate (an `iterate-pr` pushback after a base merge, say) keeps the lane.
- **Admission.** The merge launch goes through the same usage admission check as a start (the
  workflow runs agents). A refusal holds launches until the window resets, and the item stays
  `approved`.
- **Launch.** The item is marked `merging` before `verify-and-merge` starts in the item's
  worktree; its run is recorded as `merge_run_id` (the ticket run stays in `workflow_run_id`).
  An item with no recorded merge run is matched to the run started in its worktree, or goes
  back to `approved` after a minute.

| The `verify-and-merge` run | The item becomes |
|---|---|
| live (gated or not) | stays `merging` |
| completed (the PR is squash-merged) | `merged`; the same poll re-runs readiness, so its dependents become `ready` and start |
| failed on a usage limit with a resume pending | stays `merging` |
| failed with `a person must approve` in its refusal (the review was a COMMENT) | `parked` for sign-off, with a notification |
| failed otherwise (stale review, failing check, acceptance not met, ...) | `parked` with v&m's one-line refusal, with a notification |
| cancelled or deleted | `parked` with the reason, with a notification |

The refusal is the failed step's `result_text` (the `Script ... exited with code N` line
dropped), not the run's generic "Step failed" error. An approved item with no worktree is
parked too.

**Dependents start from the updated base.** `merged` is what the readiness rule waits for, and
a worktree is created by fetching `origin` and fast-forwarding the base branch before it is cut,
so a dependent that starts after a merge starts from a base that contains it.

**A parked item blocks its dependents** (they aren't `merged`), and they stay `pending`.
Parking them, and retrying a parked item, is part 4 (#3497).

### Sign-off

`verify-and-merge` refuses a COMMENT review (the pipeline's self-review when a PR changes the
review pipeline, #3297) unless a person approved the PR or passed `confirm=true`. The queue
doesn't pre-check this: it always runs v&m, so a PR a person approved on GitHub meanwhile
merges without further ado. When v&m does refuse for that reason the item is `parked` with
`sign_off` = `needed`, the notification says so, and its reason names the command:

```bash
conductor queue approve alpha#7    # or conductor_queue_approve
```

That records the sign-off (`sign_off` = `given`), moves the item back to `approved`, and the
runner reruns v&m with `sign_off=true`: `check-pr-ready` accepts the COMMENT review, with no
`human_review` gate (a person has just decided). Every other check still applies. `approve`
refuses an item that isn't parked for sign-off, and a repo whose `verify-and-merge` has no
`sign_off` input (a copy older than template 1.5.0): update it from the template.

### Notification

A park fires `queue.item_parked` ([notification hooks](notification-hooks.md)) with the repo,
ticket, PR number and URL, the reason, `sign_off_needed` and the merge run. It is deduped on the
item and its merge run, so a restarted runner doesn't announce it twice.

## Running a build from a branch with a new migration

The runner opens `~/.conductor/conductor.db` like every binary does. Never run a branch's
build against the real home when the branch adds a migration (the older installed binaries are
then locked out); use a scratch `CONDUCTOR_HOME`.

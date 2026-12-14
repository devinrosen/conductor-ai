# The milestone queue runner

Part of the milestone queue ([#3146](https://github.com/devinrosen/conductor-ai/issues/3146)).
`conductor queue add|status|remove|move` manage the queue (`queue_items`); this page covers the
runner (#3495) that works through it, the merge lane (#3496) that merges what it approves, and
parking and retry (#3497) for what fails.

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
  a `runner` object. For a `gated` or `merging` item whose run waits for a person, WAITS ON names
  the gate and the command that approves it, and the JSON has a `waiting_gate` object (`run_id`,
  `step_name`, `gate_type`, `prompt`, `waiting_since`; `null` otherwise). `run_id` is the run
  to answer, a child run's when the gate is in one. For a `gated` item whose answered run waits
  for a slot (see [Gates and slots](#gates-and-slots)), WAITS ON says
  `answered at gate <step>; waiting for a free slot`, and the JSON has a `waiting_for_slot`
  object (`run_id`, `step_name`, `answered_at`; `null` otherwise). For a `ready` item held by a merge into its
  base (see [Merging](#merging)), WAITS ON says `waiting for #298 to merge`, and the JSON has a
  `waiting_for_merge` object (`repo`, `ticket`, `base_branch`, `state`, `pr_number`; `null`
  otherwise). A `merging` item whose gate was answered while another PR merges has the same
  object, and WAITS ON says `answered at gate <step>; waiting for #298 to merge`.
  - **Finished items** (`merged` and `cancelled`) are hidden, and the last line counts them, for
    example `24 finished items hidden (use --all to show them)`. `--all` shows them.
    `conductor_queue_status` leaves them out too and returns their count in `finished_hidden`;
    its input `all: true` returns every item. `--json` always has every item.
  - **Color.** On a terminal the state is red when it needs a person to fix or sign off
    (`parked`, `sign-off`, `failed`), yellow at a gate (`gated`, and `merging` while its run
    waits at one), cyan in progress (`running`, `merging`), and dim when there is nothing to do
    for it now (`pending`, `waiting`, `merged`, `cancelled`). Piped output and `NO_COLOR` have no
    color. `--color always` or `--color never` overrides both (the default is `auto`). `--json`
    never has color.
- `GET /api/queue` in `conductor-web` returns the same fields for the iPhone app, without the
  finished items and from the database alone, so `waiting_on` and readiness can lag behind GitHub
  ([differences](user-guides/getting-started-web.md#the-milestone-queue)).
- `conductor queue wait` blocks until an item needs a person or nothing is left to run (see
  [Waiting for the queue](#waiting-for-the-queue)).
- `conductor queue approve <ticket>` signs off on an item parked because its PR's review was
  posted as a COMMENT (see [Merging](#merging)). `queue status` shows such an item as `sign-off`.
- `conductor queue retry <ticket> [--from-step <step>]` re-queues a parked item (see
  [Parking and retry](#parking-and-retry)).
- MCP: `conductor_queue_run`, `conductor_queue_stop`, `conductor_queue_wait`,
  `conductor_queue_approve` and `conductor_queue_retry`.

## Waiting for the queue

`conductor queue wait [--repo <slug>]... [--timeout <secs>] [--json]` blocks until something
happens that a person or session should know about. It only reads the database: no `gh` calls,
and no changes to the items.

| Exit | `outcome` | Returned when |
|---|---|---|
| 0 | `nothing_to_run` | no item is left to run (the `queue.empty` condition, also an empty queue) and none needs a person |
| 2 | `timeout` | `--timeout` seconds passed |
| 4 | `gate_waiting` | an item's run or merge waits at a gate for a person. Gates conductor decides itself (`pr_checks`, `quality_gate`) and gates already answered don't count |
| 5 | `parked` | an item is parked. A `dependency` park doesn't count: it follows its root |
| 6 | `runner_gone` | items are left to run, but no runner is running |

Codes 0, 2 and 4 mean what they do for `conductor workflow wait`. Any other code is an error,
such as an unknown repo.

- **Order.** When several apply, a gate goes first, then a parked item, then nothing to run, then
  the runner, then the timeout. `items` lists every gated and parked item either way, each with
  its own `cause`.
- **`--json`** prints `outcome`, `waited_secs`, `repos`, `remaining` (how many items are left to
  run), the `runner` object of `queue status`, and `items`. Each item has `cause` (`gate`,
  `parked`, `dependency` or `left_to_run`), `state`, `parked_reason`, `parked_from`, `sign_off`,
  `waiting_gate` and `run_id`, the run to look at or answer.
- **`--repo`** counts only that repo's items, for every condition, and can be given more than
  once. The runner is machine-wide, so it is reported as gone only when one of those repos has
  items left. An item parked behind another repo's item isn't left to run: the wait returns 0 and
  lists it with cause `dependency`. `--repo` only filters who is told: it doesn't stop a session
  from answering another repo's gate.
- **An item left parked makes the next wait return at once**, and so does an unanswered gate.
  Retry, approve or remove the item, or answer the gate, before waiting again.
- **A runner whose process is alive but whose heartbeat is old** is reported after another minute
  of awake time, because every heartbeat looks old right after the machine wakes from sleep.

The MCP tool `conductor_queue_wait` (`repo`, `timeout_secs`) returns the same JSON. Its timeout
default and caps are those of `conductor_wait_run`; a `note` says when a cap applied.

## Config

```toml
[queue]
max_concurrent = 1   # items running at once; a run waiting at a human gate doesn't count,
                     # and waits for a free slot once the gate is answered
poll_secs = 10       # seconds between polls
```

## What the runner does each poll

1. Heartbeats on the `queue_runner` row. A runner whose process is gone, or whose heartbeat is
   older than 3 polls (at least 60 s), is replaced by the next `queue run`.
2. Watches `running`, `gated` and `merging` items through the database, as `conductor workflow wait` does:

   | The run | The item becomes |
   |---|---|
   | live, a human gate waiting | `gated` (frees its slot) |
   | live, the gate answered, no slot yet | stays `gated` until step 4 gives it a slot |
   | live again after the gate | `running` |
   | completed, its last `review-pr` run approved | `approved`, with the PR number |
   | completed without an approved review | `parked`, with the reason, with a notification |
   | failed | `parked` with `failed at <step>: <its error>`, with a notification |
   | cancelled, or deleted | `parked` with the reason, with a notification |
   | failed on a usage limit with a resume pending (#3492) | stays `running`: it will be resumed |

   A `merging` item is watched too: see [Merging](#merging). A usage-limit failure is not a
   failure, see [Usage limits](#usage-limits).
3. Re-derives which queued items depend on a parked one and parks them too (see
   [Parking and retry](#parking-and-retry)). It reads only the database, so it also covers a
   retry, an approval or a removal done from the CLI while the runner sleeps, and a restart.
4. Gives free slots to the answered runs that wait for one, first answered first (see
   [Gates and slots](#gates-and-slots)).
5. Resumes the runs of its items whose engine died (see [After a restart](#after-a-restart)).
6. Starts the next merge (see [Merging](#merging)), before any start, because a merged item
   unblocks its dependents.
7. Starts `ready` items in queue order while fewer than `max_concurrent` are `running`: the
   usage admission check (#3491), a worktree from the item's base branch, then the item's
   workflow through `workflow launch-detached`. An item is skipped while another one with the
   same repo and base is `approved`, or `merging` and not waiting at a gate (see [Merging](#merging)). A refusal leaves the item `ready` and holds
   starts until the window resets (15 minutes when the refusal names no reset time); the hold
   shows in `queue status`. An item readied by `queue retry --from-step` resumes its run
   instead (see below), through the same checks. A start that fails before its run exists
   parks the item when the failure is permanent (a missing workflow or checkout, an invalid
   input, a deleted repo). A transient one (database busy, a `git`, `gh` or I/O error, a
   launch error) leaves it `ready` and parks it after 5 consecutive failures. Either way the
   runner moves on to the next ready item. The count is kept in memory and restarts with the
   runner.
8. When the queue goes from something to run to nothing, fires `queue.empty`.

The item is marked `running` with its worktree before the run is launched. After a crash the
new runner matches an item that has no recorded run to the run started in its worktree, so
nothing starts twice. An item with neither a run nor a recent start goes back to `ready`.

## Gates and slots

An unanswered gate doesn't block the queue: the item is `gated`, and its slot goes to the next
ready item. Once a person approves or rejects the gate the run needs a slot again (#3801):

- **The answer and its note are recorded straight away.** If a slot is free, the run continues
  at once. If not, it waits, and the reply to the answer (CLI, MCP, API and TUI) says so. It
  continues when another item finishes, parks or reaches a gate, before any other ready item
  starts. If several answered runs wait, the one answered first goes first.
- **Waiting for a slot is free of side effects.** The run's engine holds it: the gate's timeout
  isn't checked any more, and the lease keeps being renewed, so `workflow wait` doesn't report
  a stall and nothing reaps the run. Cancelling the run works as usual.
- **Without a runner the run continues straight away,** also when the runner is stopping or dies
  during the wait, because nothing else would give it a slot. If the runner's process is alive
  but its heartbeat is old, the run waits another minute of awake time first: every heartbeat
  looks old right after the machine wakes from sleep. Runs that went on this way can leave more
  than `max_concurrent` items running when a runner starts again.
- **A usage admission hold doesn't apply:** the run was admitted when it started.
- **It covers the item's own run and its child runs.** A gate in a run started outside the queue
  continues as soon as it is answered. So does a gate conductor decides itself, such as
  `pr_checks`. A merge run needs no slot, but waits for other merges (see
  [A merge that waits at a gate](#a-merge-that-waits-at-a-gate)).

A start takes its slot only once its worktree exists. If an answered run took the slot during
the setup, the item goes back to waiting as `ready` (its worktree is reused), and that doesn't
count as a failed start.

Nothing stores the wait: the item stays `gated`, and `queue status` derives it from the run.

## After a restart

A run whose engine died, in a reboot or a crash, is resumed by the queue runner when it belongs to
an item (#3855). Start the runner again after a reboot (`conductor queue run`): nothing else
resumes a run that died at a gate. The runner takes a run over when no engine holds its lease or a
child run's. Right after the machine wakes from sleep it waits a little, because every lease looks
old then.

- **A run that waited at a gate asks again,** at a new gate with its whole timeout (72 hours for
  `verify-and-merge`). The old gate is closed: it isn't listed any more, and an answer to it is
  refused. The item stays `gated` (or `merging`) and takes no slot meanwhile.
- **A gate whose time ran out while no engine was running isn't asked again.** The run is cancelled
  and the item parked.
- **An answer given while the engine was dead counts.** After an approval the resumed run skips the
  gate. It first waits for a free slot, or for a merge for its turn, like any answered run. A
  rejection is asked again, for a merge too.
- **A run that died at a step** continues there, at most `[general] auto_resume_limit` times. After
  that its item is parked. Restarts while a run waits for a person don't count.
- **A resume that doesn't start** is tried again after a minute, and parks the item after 5 tries.
- **Not taken over:** a run that failed, stopped or was cancelled, one that waits for a usage-limit
  reset (its waiter resumes it), one that `queue retry --from-step` is resuming, and any run that
  isn't a queue item's.

There is no new admission check: the run was admitted when it started.

## Merging

An `approved` item is merged by `verify-and-merge` ([docs](workflow/verify-and-merge.md)), so
nobody merges PRs by hand and the dependents that waited on the merge get going.

- **One at a time.** The runner starts the first `approved` item in queue order only when no
  other merge is running, so each merge sees the base the previous one left. The lane is outside
  `max_concurrent`: a merge neither counts toward it nor waits for a free slot. A merge that
  waits for a person lets others pass: see
  [A merge that waits at a gate](#a-merge-that-waits-at-a-gate).
- **Ready items for the same base wait.** A `ready` item doesn't start while another item with
  the same repo and base is `approved` or `merging`, wherever the two are in the queue: its
  worktree would be cut from a base that lacks that PR (#3806). It stays `ready`, and
  `queue status` names the merge it waits for. Items for another repo or base still start. The
  hold ends when the merge finishes or parks (for a sign-off too), and returns when a retry or
  `queue approve` makes the parked item `approved` again. It also ends while the merge waits for a
  person at a gate, and returns with the answer. A merge waiting for a usage-limit resume keeps
  holding. A `queue retry --from-step` resume
  waits like any start. Items already running are left alone.
- **Admission.** The merge launch goes through the same usage admission check as a start (the
  workflow runs agents). A refusal holds launches until the window resets, and the item stays
  `approved`.
- **Launch.** The item is marked `merging` before `verify-and-merge` starts in the item's
  worktree; its run is recorded as `merge_run_id` (the ticket run stays in `workflow_run_id`).
  An item with no recorded merge run is matched to the run started in its worktree, or goes
  back to `approved` after a minute.
- **A merge that can't start** parks its item by the same rule as a start: at once when the
  failure is permanent (the repo has no `verify-and-merge`, say), after 5 consecutive failures
  when it is transient. Otherwise it would hold its base forever.

| The `verify-and-merge` run | The item becomes |
|---|---|
| live (gated or not) | stays `merging` |
| completed (the PR is squash-merged) | `merged`; the same poll re-runs readiness, so its dependents become `ready` and start |
| failed on a usage limit with a resume pending | stays `merging` |
| failed with `a person must approve` in its refusal (the review was a COMMENT) | `parked` for sign-off, with a notification |
| stopped because a person rejected its gate | `parked` with the note in the reason, with a notification. `queue retry` runs `verify-and-merge` again |
| failed otherwise (stale review, failing check, acceptance not met, ...) | `parked` with v&m's one-line refusal, with a notification |
| cancelled or deleted | `parked` with the reason, with a notification |

The refusal is the failed step's `result_text` (the `Script ... exited with code N` line
dropped), not the run's generic "Step failed" error. An approved item with no worktree is
parked too.

### A merge that waits at a gate

A merge run stops at a gate when a criterion needs a person, or when `iterate-pr` stops at a
pushback or its review limit after a base merge. That can take days, so the other work goes on
(#3855):

- **Other approved items merge, and `ready` items for the same base start.** The waiting item stays
  `merging`, and `queue status` shows its gate.
- **The answer is recorded at once, and the merge waits for its turn.** If another merge is
  running, the reply to the answer says so (`waiting_for_merge` in the API), and the run continues
  when that merge ends. The merge answered first goes first, and answered merges go before new
  ones. This doesn't need a live runner.
- **Then it brings in the moved base** and merges:
  [When the base moved while the gate waited](workflow/verify-and-merge.md#when-the-base-moved-while-the-gate-waited).

A merge keeps the lane at its gate, as before, when its `verify-and-merge` has no `sync-base` step
(template older than 1.9.0, also a run that started before the upgrade): it would merge on a base it
never saw. So does one at a gate that conductor decides itself, such as `pr_approval`.

**Dependents start from the updated base.** `merged` is what the readiness rule waits for, and
a worktree is created by fetching `origin` and fast-forwarding the base branch before it is cut,
so a dependent that starts after a merge starts from a base that contains it.

**A parked item blocks its dependents** (they aren't `merged`), and they are parked behind it:
see [Parking and retry](#parking-and-retry).

**Criteria that need a person.** When `verify-acceptance` finds a criterion only a person can
check before the merge, the run asks at its `human_review` gate, with what to check in the
prompt ([docs](workflow/verify-and-merge.md#criteria-that-need-a-person), #3778). The
`gate.waiting` notification is sent by the TUI and `conductor-web`, not by the queue runner, so
one of them must be running for it to arrive.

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
`human_review` gate for it (a person has just decided). A criterion that needs a person still
opens the gate. Every other check still applies. `approve`
refuses an item that isn't parked for sign-off, and a repo whose `verify-and-merge` has no
`sign_off` input (a copy older than template 1.5.0): update it from the template.

## Parking and retry

An item that needs a person is *parked* with a reason, and the lane that parked it
(`parked_from` in `queue status --json`):

| Lane | Parked when |
|---|---|
| `run` | the ticket run failed (`failed at <step>: <error>`), was cancelled, was deleted, or completed without an approved review, or couldn't start (`couldn't start: <error>`) |
| `merge` | `verify-and-merge` refused, a sign-off is needed, the item has no worktree, or the merge couldn't start (`couldn't start the merge: <error>`; a transient error parks after 5 attempts) |
| `dependency` | an item it waits on is parked (`waiting on parked <repo>#<n>`) |

**Dependents.** Every queued item downstream of a parked item (a `blocks` edge, transitively,
across repos, through tickets that aren't queued too) is parked as a `dependency` park, with
`parked_on` naming the root: the parked item that actually needs a person, even for a
dependent of a dependent. Only `pending` and `ready` items are parked this way; one that
already started had its blockers merged. The set is recomputed from the database on every
poll, so it also follows a second parked root, a runner restart, and a root that is retried,
approved or removed: its dependents go back to `pending`. Independent items keep starting.

**Notification.** The root's park fires `queue.item_parked` ([notification
hooks](notification-hooks.md)) with the repo, ticket, PR number and URL, the reason, the
failing `run_id` and `failed_step`, `sign_off_needed`, and the `dependents` parked with it.
Dependents get none of their own, so one failure doesn't page five times. It is deduped on the
item, the run and the park time, so a restarted runner doesn't announce it twice. A COMMENT
review that needs a sign-off fires the same event with `sign_off_needed` true.
`queue.empty` fires once when no item is left to run (every item merged, parked or cancelled),
with the counts and the parked tickets.

**Retry.** `conductor queue retry <ticket>` (or `conductor_queue_retry`):

- A parked ticket run starts over: the item goes to `pending` (the readiness check makes it
  `ready` at its next poll) and a new run starts in the same worktree.
- `--from-step <step>` resumes the parked run from that step instead (`conductor workflow
  resume --from-step`). The item goes to `ready` with `resume_from_step` set, and the runner
  resumes it through the usage admission check and `max_concurrent`, like any start. A resume
  that doesn't take effect within a minute, or can't launch, parks the item again with the
  reason.
- An item parked by `verify-and-merge` runs it again (`approved`). `--from-step` doesn't apply
  to it.
- Retrying a `dependency` park is refused (retry the item it waits on, which the message
  names), and so is a park waiting for a sign-off (`queue approve`).

The retried item's dependents go back to `pending` and become `ready` once it merges.

## Usage limits

A run that failed on a Claude usage limit isn't a failure: the #3492 waiter resumes it after the
reset, and the item stays `running` (or `merging`) and keeps its slot. Two short windows used to
look like failures and are closed in `classify_run`: the seconds between the engine marking the
run failed and recording the reset time (a failure with a usage-limit message and a known reset
that ended less than 30 seconds ago still counts as pending), and the moment the waiter hands
the run to the resume (the waiter's pid stays on the run until the resume marks it `running`
again).

## Running a build from a branch with a new migration

The runner opens `~/.conductor/conductor.db` like every binary does. Never run a branch's
build against the real home when the branch adds a migration (the older installed binaries are
then locked out); use a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset
([why](architecture.md#schema-compatibility)).

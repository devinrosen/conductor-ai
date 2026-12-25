---
name: conductor-queue-watch
description: Watch conductor's milestone queue while it works and handle what needs a person (gates, failed items, tickets held as not ready, stalled steps, a runner that is gone), with one `conductor queue wait` at a time and never a polling script. Use when the user asks to watch, babysit, stay with or keep an eye on the queue or a milestone, or right after starting the queue runner for them.
---

# conductor-queue-watch

The loop a session runs while the milestone queue works: start one wait, act on what it returns, tell the owner in one short message, and start the wait again. The queue runner does the work; this loop only answers what needs a person.

## Rules

- **One wait at a time, and only `conductor queue wait`** (or its MCP tool, `conductor_queue_wait`). Never write a polling loop of your own: no `sleep` + `queue status` script, no cron, no `/loop`, no repeated `conductor_queue_status` calls to see whether something changed. The wait already knows when something needs a person.
- **Never write to `~/.conductor/conductor.db`.** Every step here has a command; if one seems missing, stop and say so.
- **Don't merge a queued item's PR by hand**, and don't cancel a run (`conductor_cancel_run`) unless the owner asks for it.
- **The owner's own rules decide the judgment calls.** When to accept a suggested answer to a ticket's questions, how much time or cost to spend on a fix, and what the owner keeps for themselves (checks on a device, risky or design decisions, releases, closing issues) come from the owner's instructions: the user's `~/.claude/CLAUDE.md`, the repo's `CLAUDE.md`, and memory. This skill sets no thresholds of its own. Where those instructions say nothing about a case, ask the owner instead of guessing.

## Before the first wait

1. Call `conductor_queue_status` once. Note the `runner` object (`running`, `pid`, `admission_hold_until`, `pause`, `last_error`) and the items in flight.
2. Take one usage reading: `conductor usage --json` (`reading.five_hour.used_percentage`, `reading.five_hour.resets_at`, `reading.seven_day.used_percentage`, `age_seconds`). It probes when the last reading is older than 10 minutes.
3. If no runner is running and items are queued, start it with `conductor_queue_run`.
4. If items already need a person (a gate, a failed item, a not-ready ticket), handle them first (see below): each one would make the first wait return at once. Pass `--ignore` for the ones that stay with the owner.

## Starting the wait

In a session that can run a background command (Claude Code can), run this as **one background command**:

```bash
conductor queue wait --exit-on gate,parked,stalled,done,runner-gone --json
```

Add `--repo <slug>` (once per repo) when watching only some repos' milestones, and `--ignore <repo>#<n>` (once per item) for each item that waits for the owner (see [What stays with the owner](#what-stays-with-the-owner)). The session is told when the command ends and stays free meanwhile.

Without a background shell, call `conductor_queue_wait` with `exit_on: ["gate","parked","stalled","done","runner-gone"]` (and `repo` and `ignore` when needed). It blocks the turn, and it is capped like `conductor_wait_run`: when the cap runs out it returns `timeout` with a `note` that says so. A `timeout` only means: wait again.

- **`slow` is left out on purpose.** A slow step goes on running, and nothing needs doing; leaving it out doesn't use up its report. Add `slow` when the owner wants to hear about slow steps.
- **An unhandled item makes the next wait return at once.** A failed or unsigned item, a held ticket and an unanswered gate each end the wait again until someone answers it. So before waiting again, answer each gate, and retry, approve, remove or (a failed item only) mark with `queue fixing` each parked item. Retrying with `after` also stops it ending the wait. When only the owner can answer, pass `--ignore` for the item, as under [What stays with the owner](#what-stays-with-the-owner). `queue fixing` is only for an item someone is fixing.
- **An item being fixed counts as left to run**, so the wait doesn't return `nothing_to_run` while a `queue fixing` mark lasts. When the mark runs out the item is failed again and the wait returns `parked`.
- **A merge held for a person** (`parked_reason` starting `held for a person to merge: `) has `needs_person` false and doesn't end the wait. It isn't stuck: the runner sees the PR merge on its own. Leave it.

## Reading the result

The exit code and `outcome` say what ended the wait; `items` lists every item behind it. Read:

- `outcome`: `gate_waiting` (4), `parked` (5), `stalled` (3), `slow` (7), `over_cost` (8, only with `--cost-cap`: an item in flight cost more than the cap; its `cost_usd` and the `cost_cap` are in the JSON), `usage_hold` (9: the runner holds new starts until `usage_hold.resets_at`; nothing to do, report it and wait again), `disk_hold` (10: the runner starts nothing new because `disk_hold.path` has only `disk_hold.free_gb` GB free; runs in flight go on, so report it, with the path and the free space, and wait again; a person frees space), `nothing_to_run` (0), `runner_gone` (6) or `timeout` (2). Any other exit code is an error (an unknown repo, say): report it and stop, don't loop on it.
- `remaining`: how many items are left to run. `runner`: as in `queue status`.
- `items[]`, each with `cause`: act on `gate`, `parked`, `not_ready`, `stalled` and `slow`. `dependency`, `left_to_run`, `paused` and `run_paused` are context only (see [A paused run](#a-paused-run-run_paused)). Each item also has `state`, `parked_reason`, `parked_from` (`run` or `merge`), `sign_off`, `waiting_gate` (`run_id`, `step_id`, `step_name`, `prompt`), `retry` (`options`, the recommended one first), `check` (with `questions`, for `not_ready`), `delayed_step`, `run_id`, `run_status`, `being_fixed` and `waiting_after`. One with `ignored: true` didn't end the wait: it still waits for the owner.
- `nothing_to_ignore`: the items passed to `--ignore` that needed nobody when the wait started.

Several items can need a person at once (a gate goes first in `outcome`, but `items` lists the failed ones too). Handle each before waiting again.

## Handling each event

### `gate_waiting`: a review gate

An iterate-pr review stop, or a pushback on a finding, waits for a person.

1. Read the findings: `conductor_get_review` with the item's `run_id` (it resolves to the latest review). Read `waiting_gate.prompt`.
2. Read the PR diff: `gh pr diff <n> --repo <owner>/<repo>`, and the code the findings name on the PR's branch.
3. Check each blocking finding against the code. Then answer the gate with `waiting_gate.run_id` and `waiting_gate.step_id`:
   - **Approve** with `conductor_approve_gate` when the findings are wrong, already handled or not worth another round.
   - **Reject** with `conductor_reject_gate` and `feedback` a fix agent can act on: the file, what is wrong, what to change. Not "please fix the findings". On iterate-pr's review stop (`on_reject = continue`) the rejection runs another round with the feedback; on another gate it fails the run.

### `gate_waiting`: a sign-off at verify-and-merge (`human_review`)

The merge asks a person: the review posted as a COMMENT and needs a sign-off, or a criterion only a person can check.

1. Read `waiting_gate.prompt` and the PR diff.
2. If the criterion is one the owner keeps (a check on a device, say), it stays with the owner (see below).
3. Otherwise, approve with `conductor_approve_gate` and tell the owner what you signed off on and why. Reject (`conductor_reject_gate` with a reason) only when the PR shouldn't merge: it fails the item.

### `parked`: a failed item

`parked_reason` says why; `parked_from` says whether the run (`run`) or the merge (`merge`) failed.

1. Read the reason, and the failing step's log: `conductor_get_step_log` with the `run_id` and the step (`mode: "tail"`, or `"result"`).
2. Choose from `retry.options` and call `conductor_queue_retry` with `ticket` and that `action`:
   - `merge_again`: the merge failed, for example on a conflict with the base or a check that failed once. Runs verify-and-merge again.
   - `resume` with `from_step` (the recommended step, or another): the run can go on from where it stopped.
   - `start_over`: a new run.
   - Pass `after: <ticket>` when it has to wait for another queued ticket to merge first.
3. If it needs a fix first (a bug in the pipeline, a broken base, a test to repair), mark it with `conductor_queue_fixing` (`ticket`, `note` saying what is being done, `hours` if more than the default 4) while you work, then retry it. A retry ends the mark. How long or how much to spend on the fix comes from the owner's instructions.

### `parked`: already fixed

The run found the ticket already fixed (the text says `already fixed:`; `retry.options` starts with `close_as_fixed`).

1. Check the evidence against the item's base branch, not the main checkout: `git fetch`, then `git show origin/<base>:<path>` or `git grep <pattern> origin/<base>`.
2. If it holds, `conductor_queue_retry` with `action: "close_as_fixed"` (closes the issue with a link to the evidence). If it doesn't, `action: "start_over"`. If the owner keeps closing issues for themselves, ask them (see [What stays with the owner](#what-stays-with-the-owner)).

### `parked`: a sign-off on an older pipeline base

`sign_off` is `needed`: the repo's verify-and-merge predates pipeline base 0.31.0 and can't ask at its gate. Read the PR diff, sign off with `conductor_queue_approve`, and tell the owner. A sign-off the owner keeps for themselves stays with them (see [What stays with the owner](#what-stays-with-the-owner)).

### `parked` with cause `not_ready`: a ticket its ready check held

`check.questions` lists what the check found unclear.

1. Check each question's claim against the item's **base branch** (`git show origin/<base>:<path>`, `git grep … origin/<base>`), not the main checkout, which may be on another branch.
2. If the owner's instructions let you answer: post the answer on the ticket (`gh issue comment <n> --repo <owner>/<repo> --body …`), or edit the ticket, after passing the text through `conductor github check-text --repo <owner>/<repo>` (on stdin). Exit 1 means the text names a private registered repo (its slug, `owner/name`, a link to it, its owner or one of its ticket keys, listed on `match:` lines): reword it generically, for example "a downstream iOS repo, run `01…`", check again, and never post the matched names. Run IDs are fine. See `docs/private-names.md`. Then run `conductor_queue_recheck` to check it again at once. Without it, the runner sees the change and checks again by itself after the edits settle. A ticket that passed isn't checked again after an edit: run `conductor_queue_recheck` on it too, while it hasn't started.
3. If the ticket is fine as it is and the check is wrong, `conductor_queue_approve` starts it anyway, without checking again. Do that only when the owner's rules allow it.
4. When the answer is a scope or design call, ask the owner (see [What stays with the owner](#what-stays-with-the-owner)). Remove the ticket (`conductor_queue_remove`) only if the owner says so.

### `stalled`

A step is past its usual time and makes no progress: an agent, or a script that reported progress and then went silent. Nothing was stopped.

1. Read `delayed_step` (`run_id`, `step_name`, `elapsed_secs`, `limit_secs`, `last_change_secs`, `description`).
2. Look at the step's log timeline before doing anything: `conductor_get_step_log` with `run_id`, `step_name` and `mode: "timeline"`. It shows the agent's text updates and the commands between them, with their durations: a long build or test is not a hang. For a script, leave `mode` out to read its log; the item's `running_step` in `conductor_queue_status` usually has the last progress it reported.
3. Usually leave it. A stalled step is reported again every `[queue] stall_repeat_minutes` (default 30), or after it made progress. Tell the owner what it is doing. Cancel it only with the owner's say.

### A paused run (`run_paused`)

Someone paused the item's run (`conductor workflow pause`, or `conductor queue pause --in-flight`). It ends no wait and needs nothing from you.

- **It is not a failure.** Don't retry it, cancel it or remove it. A gate it waits at asks nobody until the run is resumed.
- **Leave it to whoever paused it:** `by` in its `wait` (`queue status`), with the reason and since when. `queue pause` as `by` means the queue pause paused it.
- **Resume only when told to:** `conductor workflow resume <run>` for a run a person paused, `conductor queue resume` for the runs the queue pause paused. The owner, or whoever paused it, says when.
- Mention it in the next message to the owner, once, and in the final report.

### `slow` (only when asked for with `--exit-on`)

A step takes longer than usual for its repo. Note it to the owner with `delayed_step.description`; there is usually nothing to do.

### `runner_gone`

Items are left to run, but no runner is running. Call `conductor_queue_status` and read `runner.last_error`, then start it with `conductor_queue_run`. If it fails again with the same error, report it instead of restarting it in a loop.

### `nothing_to_run`

Nothing is left to run, and nothing needs a person but the items with `ignored: true`. Give the final report: what merged, each ignored item and what it still waits for from the owner, what is still parked or held for a person to merge, what is being fixed, and items left with cause `dependency`, `paused` or `run_paused` (with who paused the run). Take one more usage reading (`conductor usage --json`) and end the loop.

### `timeout`

The wait's own cap or `--timeout` ran out. Start the wait again.

## What stays with the owner

Anything the owner's instructions reserve for them: a check on a device, a risky decision, a scope or design question, a fix past their limit on time or cost.

This goes for a gate, a failed item, a held (`not_ready`) ticket, an already-fixed item and a sign-off alike:

1. Leave the item as it is, and tell the owner what it waits for.
2. Pass `--ignore <repo>#<n>` (`ignore` over MCP) on each wait until they have answered, with the full `--exit-on` list. The wait then goes on past what the item waits for now, and still returns for every other item, and for this one when it opens another gate or fails after it ran again. The item keeps asking the owner in every client.
3. After each return, look at the ignored items before waiting again, because each wait ignores what the item needs when that wait starts:
   - Drop `--ignore` for an item the owner has answered: it is in `nothing_to_ignore`, or it isn't in `items` any more. One listed with cause `stalled` or `slow` still waits at its `waiting_gate`: keep ignoring it.
   - When an ignored item's `cause`, `parked_reason` or `waiting_gate.step_id` isn't what you told the owner about, it needs something new: handle it as a new event.

Don't mark such an item with `conductor_queue_fixing`. That mark is only for a failed item someone is fixing: it says that no person is needed, so clients stop asking the owner for exactly what waits for them.

## Reporting

After each action, one short message to the owner: what needed a person (`<repo>#<n>` and the event), what you did, and why. For example: "my-repo#41's review gate: rejected; the null check the reviewer flagged is missing in `parse.rs`, feedback names the fix." Then start the wait again.

## Without the MCP server

The same steps work from the CLI:

| MCP | CLI |
|---|---|
| `conductor_queue_wait` (`exit_on`, `repo`, `ignore`) | `conductor queue wait --exit-on <events> [--repo <slug>] [--ignore <ticket>] --json` |
| `conductor_queue_status` | `conductor queue status --json` |
| `conductor_queue_run` | `conductor queue run` |
| `conductor_queue_retry` | `conductor queue retry <ticket>` (`merge_again`, `start_over`) |
| `conductor_queue_retry` with `from_step` | `conductor queue retry <ticket> --from-step <step>` |
| `conductor_queue_retry` with `action: "close_as_fixed"` | `conductor queue retry <ticket> --close-as-fixed` |
| `conductor_queue_retry` with `action: "start_over"` | `conductor queue retry <ticket> --start-over` |
| `conductor_queue_retry` with `after` | `conductor queue retry <ticket> --after <other>` |
| `conductor_queue_fixing` | `conductor queue fixing <ticket> --note <text> [--for <hours>]` |
| `conductor_queue_recheck` | `conductor queue recheck <ticket>` |
| `conductor_queue_approve` | `conductor queue approve <ticket>` |
| `conductor_queue_remove` | `conductor queue remove <ticket>...` |
| `conductor_approve_gate` | `conductor workflow gate-approve <run_id> --step-id <step_id>` |
| `conductor_reject_gate` | `conductor workflow gate-reject <run_id> --step-id <step_id> --feedback <text>` |
| `conductor_get_review` | `conductor workflow review-show <run_id>` |
| `conductor_get_step_log` | `conductor workflow step-log <run_id> <step_name> --mode <result\|tail\|timeline>` |
| `conductor_resume_run` (only when told) | `conductor workflow resume <run_id>` |
| `conductor_queue_resume` (only when told) | `conductor queue resume` |

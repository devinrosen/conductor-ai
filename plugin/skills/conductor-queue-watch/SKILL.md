---
name: conductor-queue-watch
description: Watch conductor's milestone queue while it works and handle what needs a person (gates, failed items, tickets held as not ready, stalled steps, a runner that is gone), with one `conductor queue wait` at a time and never a polling script. What it may do on its own comes from the machine's watch mode and the repo's queue policy, which conductor enforces. Use when the user asks to watch, babysit, stay with or keep an eye on the queue or a milestone, to look after the queue overnight or watch the queue while I'm away, or right after starting the queue runner for them.
---

# conductor-queue-watch

The loop a session runs while the milestone queue works: start one wait, act on what it returns, tell the owner in one short message, and start the wait again. The queue runner does the work; this loop only answers what needs a person.

## Rules

- **One wait at a time, and only `conductor queue wait`** (or its MCP tool, `conductor_queue_wait`). Never write a polling loop of your own: no `sleep` + `queue status` script, no cron, no `/loop`, no repeated `conductor_queue_status` calls to see whether something changed. The wait already knows when something needs a person.
- **Never write to `~/.conductor/conductor.db`.** Every step here has a command; if one seems missing, stop and say so.
- **Don't merge a queued item's PR by hand**, and don't cancel a run (`conductor_cancel_run`) unless the owner asks for it.
- **Conductor sets the most that is allowed; the owner's own rules can only narrow it.** What an agent may do comes from the machine's watch mode and the repo's queue policy, read and followed as [Watch modes](#watch-modes) says. When to accept a suggested answer to a ticket's questions, how much time or cost to spend on a fix, and what the owner keeps for themselves (checks on a device, risky or design decisions, releases, closing issues) can be narrowed further by the owner's instructions: the user's `~/.claude/CLAUDE.md`, the repo's `CLAUDE.md`, and memory. Where they are stricter, they win. This skill sets no thresholds of its own. Where neither covers a case, it waits for the owner instead of a guess.

## Watch modes

What an agent may do with queue items comes from the machine's **watch mode** (`off`, `day`, `night` or one of the owner's own) and the repo's queue policy. Everything else in this skill still holds, except that an action the mode or the policy doesn't allow waits for the owner.

### Limits come from conductor

- **Read the mode at the start and after every wait returns:** `watch_mode` in `conductor_queue_status` (or `conductor queue status --json`), with `mode`, `until` and `limits`. The mode can change or run out while you watch; once `until` has passed it is `off`, and `off` allows nothing. This skill names no mode's values: use what `limits` says now.
- **Each action needs its limit:**

  | Action | Needs |
  |---|---|
  | `queue answer` and `queue recheck` (answering a held ticket) | `answer_holds` |
  | A gate answer (approve or reject), `queue approve` of a sign-off | the gate's kind in `answer_gates` (`plan`, `review_stop`, `pipeline`, `removed_tests`) |
  | Any `queue retry`, also `--after` and `--close-as-fixed` | `retry` |
  | A `queue fixing` mark | an attempt of `fixes` left for the item; the mark lasts at most its `longest` |
  | `queue approve` of a ticket held as not ready (start it anyway) | always a person |

- **The repo's policy** (`[queue.agent]`) can only narrow the mode, and a repo without one allows nothing.
- **Read `agent_may` first.** Each gate, sign-off, held check and failed item in `queue status` and `queue wait` (and their MCP tools) has `agent_may`: `allowed`, `kinds` and `reason`, on the item and on its `waiting_gate`. It comes from the same check that refuses a call, under the mode in force and the repo's policy. Read it before you act on the item or read any diff or log for it. When `allowed` is false, do nothing with it: tell the owner the `reason` and pass `--ignore` for it. In the text, such a request ends in `(a person's)`.
- **The cost cap** for the wait is `limits.cost_cap_usd`: pass it as `--cost-cap` (`cost_cap` over MCP). When it is null, leave the flag out.
- **A refused call is final.** The CLI exits 74 and an MCP tool's error starts with `agent_not_allowed:`; the message names the mode, the key and what refused it. Change nothing else: report it to the owner with the key it names, and pass `--ignore` for the item from then on. Never work around it: no `--actor person`, no unsetting or changing `CLAUDECODE`, not through the TUI or the API server's routes, and don't ask another session to do it.

### The session never changes the mode

Only a person sets the mode. When the owner says they are leaving, or asks you to look after the queue overnight, and the mode is `off`, give them the command to run themselves:

```bash
conductor queue watch-mode night --for 10h
```

Once they have set one, read `watch_mode` again and say in one message what the mode allows (from `limits`), until when, and what will wait for them.

### When in doubt, leave it

The owner's own instructions win where they are stricter than the rules below. An action the rules below don't cover, or a recommendation you disagree with, waits for the owner, with `--ignore` for that ticket. That includes a `plan` gate: no row below covers it.

### Rules for each outcome

A row applies only when the item's `agent_may.allowed` is true. Otherwise the item waits for the owner. "Leave it" means: tell the owner, and pass `--ignore` for it, as under [What stays with the owner](#what-stays-with-the-owner).

| Outcome | Needs | Do | Leave it when |
|---|---|---|---|
| Not ready (`not_ready`) | `answer_holds` | Post the check's suggested answers with `conductor_queue_answer` (`queue answer <ticket> --body-file <file>`), which posts, syncs and checks again in one call, when you agree with all of them and they stay inside the ticket's scope. | An answer would change the scope, is a design choice, or you would answer differently |
| Failed run or merge (`parked`) | `retry`; to fix, `fixes` (its `attempts` and `longest`) | A cause outside the ticket (a flaky check, a full disk that has space again): retry from the failed step, `conductor_queue_retry` with `resume` and `from_step` (`queue retry <ticket> --from-step <step>`), or `merge_again` for a merge (`queue retry <ticket>`). Else, with a fix attempt left: mark it with `conductor_queue_fixing` (`queue fixing <ticket> --note <text> --for <hours>`, at most the `longest` of `fixes`), fix within the ticket's scope in the item's worktree, run the repo's build and lint, then retry from the failed step. A retry ends the mark. | The time of the attempt has passed (the mark ran out and the item is `parked` again) or the `attempts` of `fixes` are used up: clear the mark (`conductor_queue_fixing` with `clear: true`, `queue fixing <ticket> --clear`) and leave it |
| Review stop at a gate (`gate_waiting`) | `review_stop` | Check each finding against the code on the PR's branch. Approve (`conductor_approve_gate`) when it is wrong, handled or not worth a round. Reject once (`conductor_reject_gate` with `feedback`) when it is clearly real. | It comes back after that one rejection |
| Pipeline-change sign-off (a `pipeline` gate, or `sign_off: needed`) | `pipeline` | First check that `agent_may.allowed` is true: a gate that also has a criterion only a person can check is the owner's. Then read the whole diff (`gh pr diff`). Approve when there is no problem: `conductor_approve_gate`, or `conductor_queue_approve` (`queue approve <ticket>`) for `sign_off: needed`. | Any doubt about what it changes for other repos |
| Removed or changed tests (a `removed_tests` gate) | `removed_tests` | Approve (`conductor_approve_gate`) when the ticket asks for the behaviour change, or another test covers the same thing. | Neither is clearly true |
| Already fixed (`already fixed:`) | `retry` | Check the evidence against the item's base branch (`origin/<base>`), then `conductor_queue_retry` with `close_as_fixed` (`queue retry <ticket> --close-as-fixed`), else `start_over` (`--start-over`). | The evidence covers only some criteria |
| A criterion only a person can check | a person | Nothing. | At once |
| A script waits for a person (`script_waiting`) | a person | Nothing. Tell the owner the script's message (`script_wait.message`). Never cancel, retry or start the step again because of it: the script goes on once the owner has done it. | At once |
| Stalled (`stalled`) | nothing | Read the step log (`conductor_get_step_log`, `mode: "timeline"`). A step that waits for something that can still come goes on. Never cancel it. | It is stalled a second time without progress since the last report |
| Over cost (`over_cost`) | nothing | Nothing: the runner stops it when a cap applies. An item parked for its cost is this row, not a failed run. | At once |
| Usage hold, disk hold (`usage_hold`, `disk_hold`) | nothing | Nothing. Report it and wait again. | |
| Runner gone (`runner_gone`) | nothing | Start it with `conductor_queue_run` (`queue run`). | It ends again within ten minutes: report it and don't restart it |
| Release ready (`release_ready`) | nothing | Tell the owner the release is ready, with `releases[].waiting`, the tickets that wait for it. Never start it without their yes. Wait again. | At once |
| Nothing to run (`nothing_to_run`) | nothing | Report. Start no release, `queue add` nothing and start no new milestone. | At once |

**Every gate answer's note** (`feedback`) says that an agent answered for the owner, in which watch mode, and why. Without the MCP server, approve with a note through `conductor workflow gate-feedback <run_id> <note> --step-id <step_id>`, not `gate-approve`, which takes none; a rejection takes `--feedback`. `queue approve` takes no note: say why in your message to the owner.

### Never, in any mode

- Merge a queued PR by hand.
- Approve or start a release.
- Change another repo's pipeline pin.
- Force-push.
- Move tickets between milestones.

A follow-up is filed as an issue without a milestone and isn't queued. Its text goes through `conductor github check-text` first.

### The report when the owner is back

When the owner is back, start from `conductor queue recap --since <start> --json` (`conductor_queue_recap` with `since`), with the time the watch started (see [Before the first wait](#before-the-first-wait)): its `merged`, `waiting` and `agent_actions` with their notes. Then say:

- what merged
- what was answered or approved for them, and why
- what waits for them, with your view of each
- failures and what was tried
- follow-ups filed

## Before the first wait

1. Call `conductor_queue_status` once with `brief: true` (and `repo` when you watch only some repos): one short object per unfinished item, with the runner and the watch mode. Note the `runner` object (`running`, `pid`, `admission_hold_until`, `pause`, `last_error`), the items in flight and `watch_mode` (`mode`, `until`, `limits`; see [Watch modes](#watch-modes)). Note the time now in RFC 3339, for the report when the owner is back.
   - When the owner is leaving and the mode is `off`, follow [The session never changes the mode](#the-session-never-changes-the-mode).
2. Take one usage reading: `conductor usage --json` (`reading.five_hour.used_percentage`, `reading.five_hour.resets_at`, `reading.seven_day.used_percentage`, `age_seconds`). It probes when the last reading is older than 10 minutes.
3. If no runner is running and items are queued, start it with `conductor_queue_run`.
4. If items already need a person (a gate, a failed item, a not-ready ticket), handle them first (see below): each one would make the first wait return at once. Pass `--ignore` for the ones that stay with the owner.

## Starting the wait

In a session that can run a background command (Claude Code can), run this as **one background command**:

```bash
conductor queue wait --exit-on gate,parked,script-wait,stalled,done,runner-gone,release-ready --json
```

When `watch_mode.limits.cost_cap_usd` is set, add `--cost-cap <cost_cap_usd>` and `over-cost` to `--exit-on`; without a cap, leave out both. Add `--repo <slug>` (once per repo) when watching only some repos' milestones, and `--ignore <repo>#<n>` (once per item) for each item that waits for the owner (see [What stays with the owner](#what-stays-with-the-owner)). The session is told when the command ends and stays free meanwhile.

**Pass the cursor on.** Every result has a `cursor`. On every wait after the first, add `--since <cursor>` with the `cursor` of the result before it (`since` over MCP), passed back unread. What that result reported (the same gate, failure, held ticket, item over the cap or held base branch) then doesn't end the new wait, while anything new does, also something that happened while you were reporting: such a wait returns at once. So you don't keep a list of what you already reported. Keep `--ignore` only for the items that stay with the owner.

Without a background shell, call `conductor_queue_wait` with `exit_on: ["gate","parked","script-wait","stalled","done","runner-gone","release-ready"]` (and `since`, and `repo` and `ignore` when needed; with a cap, `cost_cap` and `"over-cost"` in `exit_on`). It blocks the turn, and it is capped like `conductor_wait_run`: when the cap runs out it returns `timeout` with a `note` that says so. A `timeout` only means: wait again.

- **`slow` is left out on purpose.** A slow step goes on running, and nothing needs doing; leaving it out doesn't use up its report. Add `slow` when the owner wants to hear about slow steps.
- **An unhandled item makes the next wait return at once, unless the cursor has seen it.** A failed or unsigned item, a held ticket and an unanswered gate each end a wait without `--since` again until someone answers it. With the cursor of the result that reported it, it doesn't, but it stays in your hands: `--since` doesn't tell the owner. So before waiting again, answer each gate, and retry, approve, remove or (a failed item only) mark with `queue fixing` each parked item. Retrying with `after` also stops it ending the wait. When only the owner can answer, pass `--ignore` for the item, as under [What stays with the owner](#what-stays-with-the-owner). `queue fixing` is only for an item someone is fixing.
- **An item being fixed counts as left to run**, so the wait doesn't return `nothing_to_run` while a `queue fixing` mark lasts. When the mark runs out the item is failed again and the wait returns `parked`.
- **A merge held for a person** (`parked_reason` starting `held for a person to merge: `) has `needs_person` false and doesn't end the wait. It isn't stuck: the runner sees the PR merge on its own. Leave it.

## Reading the result

The exit code and `outcome` say what ended the wait; `items` lists every item behind it. Read:

- `outcome`: `gate_waiting` (4), `parked` (5), `stalled` (3), `slow` (7), `over_cost` (8, only with `--cost-cap`: an item in flight cost more than the cap; its `cost_usd` and the `cost_cap` are in the JSON), `usage_hold` (9: the runner holds new starts until `usage_hold.resets_at`; nothing to do, report it and wait again), `disk_hold` (10: the runner starts nothing new because `disk_hold.path` has only `disk_hold.free_gb` GB free; runs in flight go on, so report it, with the path and the free space, and wait again; a person frees space), `nothing_to_run` (0), `runner_gone` (6), `release_ready` (13: every issue of a release is closed and it hasn't shipped, while the next release's tickets may wait for it; see [`release_ready`](#release_ready)), `script_waiting` (14: a script step waits for a person; see [`script_waiting`](#script_waiting)) or `timeout` (2). Any other exit code is an error (an unknown repo, say): report it and stop, don't loop on it.
- `remaining`: how many items are left to run. `runner`: as in `queue status`.
- `items[]`, each with `cause`: act on `gate`, `parked`, `not_ready`, `script_wait`, `stalled` and `slow`. `dependency`, `left_to_run`, `paused` and `run_paused` are context only (see [A paused run](#a-paused-run-run_paused)). Each item also has `state`, `parked_reason`, `parked_from` (`run` or `merge`), `sign_off`, `waiting_gate` (`run_id`, `step_id`, `step_name`, `prompt`), `retry` (`options`, the recommended one first), `check` (with `questions`, for `not_ready`), `delayed_step`, `script_wait` (`message`, `step_name`, `step_id`, `run_id`, `since_at`, for `script_wait`), `run_id`, `run_status`, `being_fixed` and `waiting_after`. One with `ignored: true` didn't end the wait: it still waits for the owner. One with `seen: true` didn't end it either: an earlier result reported it, and it still waits for the same thing. The seen items come after the new ones and before the ignored ones; act only on the new ones.
- `releases`: the releases of the wait's repos that are ready to ship and haven't shipped, each as in `runner.releases` of `queue status` (`repo`, `version`, `state`, `open_issues`, `not_queued`, `waiting`). It is set on every outcome, `nothing_to_run` too, and empty when there is none.
- `nothing_to_ignore`: the items passed to `--ignore` that needed nobody when the wait started.
- `cursor`: pass it as `--since` (`since`) to the next wait. When a wait refuses the cursor as unreadable, start that one wait without `--since`: it returns at once for everything that waits for a person, so report only what you hadn't reported, and pass its cursor on.

Several items can need a person at once (a gate goes first in `outcome`, but `items` lists the failed ones too). Handle each before waiting again.

## Handling each event

**Start with `conductor_queue_show`** for a gate, a failed item and a held ticket: one call with the `ticket` (`queue show <ticket> --json`) gives everything about the item, with nothing cut. `waits` has the ready check's questions in full, or the gate's `prompt`, `run_id`, `step_id`, `agent_may` and the `path` of runs down to it. `failure` has each run from the one that failed down to the failed step (`chain`) and that step's whole `error`. `running` has the step at work in each run, `review` the newest finished review's verdict, `commit` and `blocking` findings, and `next` the commands that can come next with the IDs filled in. Use it instead of putting the item together from `conductor_queue_status`, `conductor_get_run` and `conductor_get_review`. It only reads the database: it asks GitHub nothing (blockers are as the runner last stored them) and changes nothing.

### `gate_waiting`: a review gate

An iterate-pr review stop, or a pushback on a finding, waits for a person.

1. Read `waiting_gate.agent_may`. When `allowed` is false, leave it to the owner with its `reason`, and pass `--ignore` for it; read nothing more.
2. Read the gate and the findings: `conductor_queue_show` with the ticket gives `waits.prompt` and the newest review's `review.blocking` (each finding's file, line and text). For the whole review, `conductor_get_review` with the item's `run_id` (it resolves to the latest review).
3. Read the PR diff: `gh pr diff <n> --repo <owner>/<repo>`, and the code the findings name on the PR's branch.
4. Check each blocking finding against the code. Then answer the gate with `waiting_gate.run_id` and `waiting_gate.step_id`:
   - **Approve** with `conductor_approve_gate` when the findings are wrong, already handled or not worth another round.
   - **Reject** with `conductor_reject_gate` and `feedback` a fix agent can act on: the file, what is wrong, what to change. Not "please fix the findings". On iterate-pr's review stop (`on_reject = continue`) the rejection runs another round with the feedback; on another gate it fails the run.

### `gate_waiting`: a sign-off at verify-and-merge (`human_review`)

The merge asks a person: the review posted as a COMMENT and needs a sign-off, or a criterion only a person can check.

1. Read `waiting_gate.agent_may` first. When `allowed` is false (a criterion only a person can check makes it so), leave it to the owner with its `reason` and pass `--ignore` for it, without reading the diff.
2. Read the gate's prompt in full (`waits.prompt` of `conductor_queue_show`) and the PR diff.
3. If the criterion is one the owner keeps (a check on a device, say), it stays with the owner (see below).
4. Otherwise, approve with `conductor_approve_gate` and tell the owner what you signed off on and why. Reject (`conductor_reject_gate` with a reason) only when the PR shouldn't merge: it fails the item.

### `parked`: a failed item

`parked_reason` says why; `parked_from` says whether the run (`run`) or the merge (`merge`) failed.

1. Read why: `conductor_queue_show` with the ticket gives each run of the failure (`failure.chain`, the failed step in the last one) and that step's whole `error`. For more, the failing step's log: `conductor_get_step_log` with that level's `run_id` and step (`mode: "tail"`, or `"result"`).
2. Choose from `retry.options` and call `conductor_queue_retry` with `ticket` and that `action`:
   - `merge_again`: the merge failed, for example on a conflict with the base or a check that failed once. Runs verify-and-merge again.
   - `resume` with `from_step` (the recommended step, or another): the run can go on from where it stopped.
   - `start_over`: a new run.
   - Pass `after: <ticket>` when it has to wait for another queued ticket to merge first.
3. If it needs a fix first (a bug in the pipeline, a broken base, a test to repair), mark it with `conductor_queue_fixing` (`ticket`, `note` saying what is being done, `hours` if more than the default 4) while you work, then retry it. A retry ends the mark. The mark lasts at most the `longest` of the mode's `fixes`, and the owner's instructions may set less.

### `parked`: already fixed

The run found the ticket already fixed (the text says `already fixed:`; `retry.options` starts with `close_as_fixed`).

1. Check the evidence against the item's base branch, not the main checkout: `git fetch`, then `git show origin/<base>:<path>` or `git grep <pattern> origin/<base>`.
2. If it holds, `conductor_queue_retry` with `action: "close_as_fixed"` (closes the issue with a link to the evidence). If it doesn't, `action: "start_over"`. If the owner keeps closing issues for themselves, ask them (see [What stays with the owner](#what-stays-with-the-owner)).

### `parked`: a sign-off on an older pipeline base

`sign_off` is `needed`: the repo's verify-and-merge predates pipeline base 0.31.0 and can't ask at its gate. Read the PR diff, sign off with `conductor_queue_approve`, and tell the owner. A sign-off the owner keeps for themselves stays with them (see [What stays with the owner](#what-stays-with-the-owner)).

### `parked` with cause `not_ready`: a ticket its ready check held

`check.questions` lists what the check found unclear; `conductor_queue_show` with the ticket gives them in full (`waits.questions`), with the commands to answer, recheck or start it in `next`.

1. Check each question's claim against the item's **base branch** (`git show origin/<base>:<path>`, `git grep … origin/<base>`), not the main checkout, which may be on another branch.
2. If the owner's instructions let you answer: run `conductor_queue_answer` with the ticket and the answer as `body` (`conductor queue answer <ticket> --body-file <file>`). In one call it refuses a text that names a private registered repo, posts the comment with the `gh` account in use, syncs the issue with its "blocked by" links and their state, and checks the ticket again at once. Don't post with `gh issue comment` and recheck by hand.
   - **Refused for a private name** (exit 29; the matched names are in the error): nothing was posted. Reword it generically, for example "a downstream iOS repo, run `01…`", and call again; never post the matched names. Run IDs are fine. See `docs/private-names.md`.
   - **Refused otherwise** (exit 75 or a `queue recheck` refusal): nothing was posted; the error says why. A ticket that isn't a GitHub issue is answered in its tracker, then `conductor_queue_recheck`.
   - **Posted, then the sync or the check failed** (exit 76): the comment is on the issue. Don't post it again; run the command the error names (`conductor tickets sync <repo>`, then `conductor queue recheck <ticket>`).
   - **To edit the ticket instead** of commenting, pass the text through `conductor github check-text --repo <owner>/<repo>` (on stdin; exit 1 is a private name, as above), edit it, then run `conductor_queue_recheck`. Without it, the runner sees the change and checks again by itself after the edits settle. A ticket that passed isn't checked again after an edit: run `conductor_queue_recheck` on it too, while it hasn't started.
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

### `script_waiting`

A script step of the item's run says that it waits for a person to do something conductor can't see, such as allowing access in a dialog on the Mac (`event wait person`). It is always the owner's, in every watch mode, and no agent can answer it.

- Tell the owner `script_wait.message`, with the item and `script_wait.step_name`, once.
- Don't cancel, retry, resume or start the step again, and don't answer anything for it: the script goes on by itself once the owner has done it, and clears the wait.
- Pass `--ignore <repo>#<n>` on each wait from then on, as under [What stays with the owner](#what-stays-with-the-owner). A new message from the script ends the wait again: tell the owner that one too.

### `slow` (only when asked for with `--exit-on`)

A step takes longer than usual for its repo. Note it to the owner with `delayed_step.description`; there is usually nothing to do.

### `runner_gone`

Items are left to run, but no runner is running. Call `conductor_queue_status` with `brief: true` and read `runner.last_error`, then start it with `conductor_queue_run`. If it fails again with the same error, report it instead of restarting it in a loop.

### `release_ready`

Every issue of a release in `releases` is closed and the release hasn't shipped. Its next release's tickets (`waiting`) can't start before it ships, so nothing in the queue may move until a person starts it. Tell the owner that the release is ready, with its `repo`, `version` and the tickets that wait, and the command the text names to start it. Never start the release without their yes, in any mode. Then wait again: each release is returned once per set of issues, whoever waits, so the next wait doesn't return for it again.

### `nothing_to_run`

Nothing is left to run, and nothing needs a person but the items with `ignored: true` or `seen: true`. Give the final report: what merged, each release in `releases` that is ready to ship (the owner starts it), each ignored item and what it still waits for from the owner, what is still parked or held for a person to merge, what is being fixed, and items left with cause `dependency`, `paused` or `run_paused` (with who paused the run). Take one more usage reading (`conductor usage --json`) and end the loop.

### `timeout`

The wait's own cap or `--timeout` ran out. Start the wait again.

## What stays with the owner

Anything the owner's instructions reserve for them: a check on a device, a risky decision, a scope or design question, a fix past their limit on time or cost. Also an action the watch mode or the repo's policy doesn't allow, and a refused call (see [Watch modes](#watch-modes)).

This goes for a gate, a failed item, a held (`not_ready`) ticket, an already-fixed item, a sign-off and a script that waits for a person alike:

1. Leave the item as it is, and tell the owner what it waits for.
2. Pass `--ignore <repo>#<n>` (`ignore` over MCP) on each wait until they have answered, with the full `--exit-on` list. The wait then goes on past what the item waits for now, and still returns for every other item, and for this one when it opens another gate or fails after it ran again. The item keeps asking the owner in every client.

   **`--ignore` is what tells the owner.** Conductor records each wait, and while yours covers an item that the mode lets an agent act on, the item counts as in your hands and the owner isn't notified of it. Naming it in `--ignore` gives it back: the owner is told at once (`needs_you.waiting`, with `left_by_agent`). An item you leave without `--ignore` is told of only after `[queue] agent_minutes` (15 by default) from when it began to wait, or once your wait has returned that long ago, so leave nothing for the owner without it. A `queue fixing` mark keeps an item in your hands while it lasts; use it only for an item someone is fixing, as below.
3. After each return, look at the ignored items before waiting again, because each wait ignores what the item needs when that wait starts:
   - Drop `--ignore` for an item the owner has answered: it is in `nothing_to_ignore`, or it isn't in `items` any more. One listed with cause `stalled` or `slow` still waits at its `waiting_gate`: keep ignoring it.
   - When an ignored item's `cause`, `parked_reason` or `waiting_gate.step_id` isn't what you told the owner about, it needs something new: handle it as a new event.

   The cursor isn't a way to leave an item to the owner: an item that `--since` passes over is still in your hands, and the owner isn't told of it. For what you handle yourself, the cursor is all you keep between waits.

Don't mark such an item with `conductor_queue_fixing`. That mark is only for a failed item someone is fixing: it says that no person is needed, so clients stop asking the owner for exactly what waits for them.

## Reporting

After each action, one short message to the owner: what needed a person (`<repo>#<n>` and the event), what you did, and why. For example: "my-repo#41's review gate: rejected; the null check the reviewer flagged is missing in `parse.rs`, feedback names the fix." Then start the wait again. When the owner is back, give the report in [Watch modes](#the-report-when-the-owner-is-back).

## Without the MCP server

The same steps work from the CLI:

| MCP | CLI |
|---|---|
| `conductor_queue_wait` (`exit_on`, `repo`, `ignore`, `since`, `cost_cap`) | `conductor queue wait --exit-on <events> [--repo <slug>] [--ignore <ticket>] [--since <cursor>] [--cost-cap <usd>] --json` |
| `conductor_queue_status` (`brief`, `repo`, `base`) | `conductor queue status --json [--brief] [--repo <slug>] [--base <branch>]` |
| `conductor_queue_show` (`ticket`) | `conductor queue show <ticket> --json` |
| `conductor_queue_status`'s `watch_mode` | `conductor queue watch-mode` (read only: no mode argument) |
| `conductor_queue_run` | `conductor queue run` |
| `conductor_queue_retry` | `conductor queue retry <ticket>` (`merge_again`, `start_over`) |
| `conductor_queue_retry` with `from_step` | `conductor queue retry <ticket> --from-step <step>` |
| `conductor_queue_retry` with `action: "close_as_fixed"` | `conductor queue retry <ticket> --close-as-fixed` |
| `conductor_queue_retry` with `action: "start_over"` | `conductor queue retry <ticket> --start-over` |
| `conductor_queue_retry` with `after` | `conductor queue retry <ticket> --after <other>` |
| `conductor_queue_fixing` | `conductor queue fixing <ticket> --note <text> [--for <hours>]` |
| `conductor_queue_fixing` with `clear: true` | `conductor queue fixing <ticket> --clear` |
| `conductor_queue_answer` (`ticket`, `body`) | `conductor queue answer <ticket> --body-file <file>` (or `--body <text>`) |
| `conductor_queue_recheck` | `conductor queue recheck <ticket>` |
| `conductor_queue_approve` | `conductor queue approve <ticket>` |
| `conductor_queue_remove` | `conductor queue remove <ticket>...` |
| `conductor_approve_gate` | `conductor workflow gate-approve <run_id> --step-id <step_id>` |
| `conductor_approve_gate` with `feedback` | `conductor workflow gate-feedback <run_id> <feedback> --step-id <step_id>` |
| `conductor_reject_gate` | `conductor workflow gate-reject <run_id> --step-id <step_id> --feedback <text>` |
| `conductor_get_review` | `conductor workflow review-show <run_id>` |
| `conductor_get_step_log` | `conductor workflow step-log <run_id> <step_name> --mode <result\|tail\|timeline>` |
| `conductor_resume_run` (only when told) | `conductor workflow resume <run_id>` |
| `conductor_queue_resume` (only when told) | `conductor queue resume` |
| `conductor_queue_recap` (`since`) | `conductor queue recap --since <time> --json` |

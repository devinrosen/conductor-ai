# Getting Started with the Conductor API Server

This guide covers running `conductor server run`, the API server behind the iPhone app. It is part of the `conductor` binary. It serves the `/api` routes and live events (`/api/events`), and runs background jobs such as gate and feedback alerts. It has no web pages: any path outside its routes returns a 404.

## Prerequisites

- Everything listed in [Getting Started with the CLI](getting-started-cli.md)

## Build & Run

```bash
# From a checkout
cargo run --bin conductor -- server run

# Or install conductor into ~/.cargo/bin and run it from anywhere
./install-cli.sh
conductor server run
```

The server starts at **http://localhost:3000**. Check it with `curl http://localhost:3000/health`. The API reference is at http://localhost:3000/api/docs, and the OpenAPI document at `/api/openapi.json`.

Started like this, the server stops when its terminal closes. On a Mac, [run it as a service](#run-it-as-a-service) instead.

## Run it as a service

On macOS, conductor can run the server as a launchd user agent named `com.devinrosen.conductor-server`:

```bash
conductor server install
```

This starts the server and waits until it answers. From then on launchd starts it when you log in, and again whenever it exits.

| Command | What it does |
|---|---|
| `conductor server install` | Installs the agent and starts it. Run again, it replaces the installed one |
| `conductor server status` | Shows whether it is installed and running, its PID, address, build and log, and whether the build is older than the installed `conductor`. `--json` for scripts |
| `conductor server restart` | Restarts it and waits until the new process answers `/health`. After 30 seconds without an answer it fails with the end of the log |
| `conductor server uninstall` | Stops it and removes the agent. The log and the token stay |

**It runs only while you are logged in.** The server needs your keychain (for `gh`), your home folder and Tailscale, so it is an agent of your login session, not a system daemon. After a reboot it starts when someone logs in to your account on the Mac, not before.

**The address** is `127.0.0.1:3000` unless you pass `--host`, `--port` or `--allow-plain-http` to `install`. The agent stores them, so pass them again when you install again: without them the address goes back to the defaults. `CONDUCTOR_HOST` and `CONDUCTOR_PORT` in your shell don't reach it.

**What else is stored.** launchd doesn't read your shell's setup, so `install` stores two variables in `~/Library/LaunchAgents/com.devinrosen.conductor-server.plist`, and nothing else from your environment:

- `PATH`, the folders in which the server looks for `gh`, `git`, `claude` and `tmux` ([below](#the-stored-path)).
- `CONDUCTOR_HOME`, when it is set.

The token is never stored there, since the file is a plain one. The service uses the token file ([below](#moving-from-the-token)), also when `CONDUCTOR_SERVER_TOKEN` is set in your shell.

<a id="the-stored-path"></a>

**The stored `PATH`** doesn't depend on the shell or session that runs `install`:

- **A replaced agent keeps its `PATH`,** with the folder of `conductor` added at the end when it is missing.
- **A new agent gets a fixed list:** the folder of `conductor`, `~/.local/bin`, `~/.cargo/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`, `/usr/sbin` and `/sbin`.
- **For a tool in none of those folders,** `install` looks in your own `PATH` and adds the folder it finds at the end. It warns about each tool it can't find. After installing or moving one of them, run `conductor server install` again.
- **`--path <PATH>` stores exactly the `PATH` you give,** for a new and for a replaced agent, and warns about each tool it doesn't have. The next `install` without it keeps that `PATH`, as for any replaced agent.

An agent installed by 0.43 or 0.44 may have folders of the session that installed it, such as `~/.claude/rm-guard/<id>`. They stay when you install again. To get rid of them, pass `--path`, or run `conductor server uninstall` and then `install`.

**The log** is `~/.conductor/logs/conductor-server.log`. When the server starts and the log is over 10 MB, it moves to `conductor-server.log.1`, replacing the one before.

**When the database is gone.** Every 30 seconds the server looks whether its database file is still the one it opened, by its device and inode. When the file was deleted, or another file (a restored backup, say) replaced it, at two looks in a row, the server writes one line in its log and on stderr and exits at once with code 77. Open requests and event streams are cut off: no request can be answered from a database that is gone. launchd starts the installed server again, on the database that is there now; one you run yourself you start again with `conductor server run`. The line:

```
the database /Users/me/.conductor/conductor.db was replaced by another file: server (pid 4712) ends. Start it again with `conductor server run`
```

The queue runner does the same at each poll ([When the database is gone](../queue.md#when-the-database-is-gone)).

**Another server in the way.** `install` and `restart` refuse while another conductor server runs, and name its PID and where it runs. Stop that one first.

**An agent you set up by hand** under the same name is replaced, whatever it runs. Its file is kept beside the new one, as `com.devinrosen.conductor-server.plist.bak`. If it held an old server token and there is no token file yet, the token moves to the token file, and the server stores it as the key `server-token` at its start, so paired phones stay signed in.

**Its other variables are left out,** since anyone who can read the file can read them. `install` prints their names, never their values, and the backup file that still has them. To set one again:

1. Add it to `EnvironmentVariables` in `~/Library/LaunchAgents/com.devinrosen.conductor-server.plist`.
2. Load the file again. `conductor server restart` doesn't reload an edited file.

   ```bash
   launchctl bootout gui/$(id -u)/com.devinrosen.conductor-server
   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.devinrosen.conductor-server.plist
   ```

   If `bootstrap` fails with `Input/output error`, launchd hasn't let go of the old agent yet: run it again.

The next `conductor server install` leaves the variable out again.

On other systems these commands fail. Run `conductor server run` under your own service manager there.

## Routes

The server has only the routes for the iPhone app, plus `/health` and the API reference. Two files in git describe them, both generated from the code:

- [Route table](../api/routes.md): each route on one line, with what it does, whether it changes something, the [role](#roles) it needs, and who a server without a key answers it to.
- [OpenAPI document](../api/openapi.json): parameters, bodies, responses and errors. A running server has the same document at `/api/openapi.json`, with conductor's version.

Until the server has a [server key](#server-keys), it takes no changes, and answers reads only from its own machine ([Without a key](#without-a-key)). With keys, each key's [role](#roles) decides what it may call.

For anything else, such as registering repos, creating worktrees or starting runs, use the CLI, the TUI or the MCP server. Tickets can be synced now with `POST /api/tickets/sync` ([ticket sync](#ticket-sync)).

### Filtering the run list

`GET /api/workflows/runs` takes three optional filters. They combine with `status`, `repo`, `worktree` and `include_inactive`, and apply before `limit` and `offset`.

- **`top_level_only=true`** leaves out child runs, those with a parent run.
- **`ticket=<text>`** finds runs by ticket, whether the ticket is linked to the run or to its worktree:
  - Digits, with an optional `#` (`41`, or `%2341` in a URL), match a whole number: the ticket's number, the number of a Jira key, or a number in the title. `41` doesn't find 410.
  - Other text (`TKT-327`, `web api`) matches any part of the key or title. It ignores case for the letters A to Z only.
  - Blank text doesn't filter.
- **`min_percentile=<0-100>`** finds outliers: finished runs that cost or took more than usual for their workflow. `min_percentile=90` lists the runs whose `cost_percentile` or `duration_percentile` is at least 90. Without a `status`, it lists completed, failed and stopped runs.

By default, active runs on merged and abandoned worktrees are hidden, also from a ticket search. Add `include_inactive=true` to find them.

When a filter is applied, the response has an `X-Conductor-Filters` header that names it, for example `top_level_only` or `top_level_only, ticket, min_percentile`. An older server ignores a parameter it doesn't know, so when the header doesn't name a filter the client asked for, the list isn't filtered by it.

### A run's cost and working time

`GET /api/workflows/runs` and `GET /api/workflows/runs/{id}` give four figures for a finished run. They are computed when the run ends, and are `null` while it is in progress or when they aren't known.

| Field | Meaning |
|---|---|
| `total_cost_usd` | The recorded cost, child runs included, as `conductor workflow run-stats` shows it |
| `active_duration_ms` | The time from start to end, less the waits for a person at a gate, for a place in a pool (such as a free queue slot), for an outside source and for a usage limit to reset, and less the time between a failure or stop and the resume |
| `cost_percentile` | The share of comparison runs that cost less, 0 to 100 in whole percent. A run that cost the same counts half |
| `duration_percentile` | The share of comparison runs with a shorter `active_duration_ms`, by the same rule |

A run is compared with the completed, failed and stopped runs of the same workflow that started in the 30 days before it. Child runs and top-level runs are compared separately, and dry runs don't count. The percentiles are `null` with fewer than 20 such runs, and for cancelled runs and dry runs.

**Percentiles of runs that ended before 0.42.0** keep the older rule: the share isn't rounded, and a tie counts as not lower.

**Runs from before 0.35.0:** the upgrade fills in the figures for finished runs of the last 30 days. Waits for a slot or a usage limit weren't recorded then, so `active_duration_ms` of those runs still includes them. Only the time at gates is left out.

**Runs resumed before 0.42.0:** the time between a failure or stop and the resume wasn't recorded then, so `active_duration_ms` still includes it, unless a usage limit caused the failure.

**While a run is in progress,** the same routes give two other fields, so a client can show the time it has worked so far. They count the same waits as `active_duration_ms`, child runs included, and are `null` once the run has ended.

| Field | Meaning |
|---|---|
| `waited_ms` | How long the run has waited, up to `waiting_since`, or up to now when it isn't waiting. Overlapping waits count once |
| `waiting_since` | When the wait it is in now started, or `null` when it isn't waiting. With several open waits, the earliest start |

The working time so far is `(waiting_since ?? now) - started_at - waited_ms`. It ticks without another request and stands still while the run waits. When the run ends, use `active_duration_ms`.

### An agent step's timeline

`GET /api/agent/runs/{id}/timeline` shows where an agent step's time goes, with the same numbers as the MCP server. The ID is the step's `child_run_id`. For a step that calls another workflow, `child_run_id` is a workflow run, so this route answers 404.

- **Times:** `total_ms` is the sum of `commands_ms`, `model_ms` and `idle_ms`. A command is any tool call. Commands can overlap, and overlapping time counts once. Idle time is the time between two sessions, or spent waiting for a person. While the run is active, the times go up to the moment of the answer.
- **`sections`:** one for each text update of the agent, with its `heading`, when it started, how long it took and how much of that went to commands.
- **`latest_update` and `current`:** the agent's latest text update, and the command running now. `current` is `null` when no command runs.

The answer never has command output or a list of commands. `log` says whether there is a timeline:

| `log` | Meaning |
|---|---|
| `found` | The log exists. If `started_at` is `null` and `sections` is empty, the agent hasn't written anything yet. |
| `starting` | The run started less than a minute ago and has no log yet. Ask again. |
| `missing` | There is no log, so there is no timeline. Asking again won't help. |

A client can ask every few seconds while `status` is `running`, because a repeated request reads only the end of the log. Stop when the run has ended.

### The milestone queue

`GET /api/queue` returns the [milestone queue](../queue.md). It changes nothing. An empty queue and a stopped runner are normal answers (200).

| Field | What it is |
|---|---|
| `items` | The items in queue order. Each has runkon's own fields (`id`, `position`, `label`, `link`, `phase`, `park`, `claim`, `wait` and others) and a `detail` |
| `items[].detail` | Conductor's fields of the item: those of an item in `conductor queue status --json`. `null` when the item's stored data can't be read |
| `runner_status` | The runner as conductor sees it: the `runner` of `conductor queue status --json` |
| `in_flight` | Whether something of the queue is going. A paused queue has drained once it is `false` |
| `runner`, `busy`, `pause` | runkon's record of the runner (`null` when none ever started), whether a run of the queue is working, and the pause while it holds |

An item has two waits. `detail.wait` is the one conductor shows, so read that one. `wait` is runkon's, in its own terms. For up to one lease after the runner was killed, `wait` and `runner.live` still count the runner as there; `detail.wait` and `runner_status.running` check its process.

- **`?items=all`** also lists the finished items. The default is `open`; any other value is a 422 `invalid_query`.
- **`GET /api/queue/{item_id}`** returns one item as the list has it, open or finished. An ID no item has is a 404 `item_not_found`, and one that isn't an item's ID a 422 `invalid_item_id`.
- **Errors** of both, and of the changes below, have the body of the pool routes: `code`, `message` and `ids`. A queue that can't be read is a 500 `failed`, never a shorter list.

The fields named below are in `detail`. It differs from `conductor queue status --json` in three ways:

- **Finished items are left out** unless you ask for them: the list has no `merged` or `closed` items.
- **It never asks GitHub.** It reads the database, so it is quick and can be called often. For a blocker that is a synced ticket, `waiting_on[].reason` is therefore always `not_merged`, never `lookup_failed: …`, and one that only GitHub knows is done can still be listed. A blocker that isn't a synced ticket has a `null` `ticket_id`, and its `reason` says what the last sync found, such as `o/r#1 is open; that repo isn't registered` ([When a blocker counts as done](../queue.md#when-a-blocker-counts-as-done)).
- **Readiness can be out of date.** It is what the queue runner, `conductor queue status` or the MCP tool last stored. A running runner normally refreshes it about once a minute. With the runner stopped, the next `conductor queue status` or `conductor queue run` corrects it.

When an item or the runner's state changes, `/api/events` sends `queue_changed` within a few seconds. It has no details (`{"event":"queue_changed","data":{}}`): fetch `/api/queue` again. The runner's heartbeat alone doesn't send it. Events aren't replayed, so also fetch after connecting and after a `lagged` event.

An item with the state `parked` failed, needs a sign-off (`sign_off` is `needed`) or waits behind another one (`parked_from` is `dependency`). Show it to people in those words.

To decide whether an item needs a person, read its `needs_person` boolean rather than working it out from `state` and the other fields. It is true for a gate a person has to answer, a failed item and a sign-off, and false otherwise. A `gated` item whose gate was answered and which waits for a free slot keeps the state `gated` with `needs_person` false: show it as ready, as `conductor queue status` does. A failed item that a person marked as being fixed (`conductor queue fixing`) keeps the state `parked` with `needs_person` false and a `being_fixed` object (`note`, `since`, `until`): show it as waiting, with the note. A `pending` item with a `waiting_after` object (`repo`, `ticket`, `state`, `action`, `from_step`) waits for that item to merge, then the runner retries it (`conductor queue retry --after`, or the route `after` below). The API can't mark an item as being fixed. Both are `null` otherwise.

Each `running`, `merging` and `gated` item also has a `run_status`, the status of its own run (its `verify-and-merge` run while `merging`); it is `null` for other states. Only the queue runner changes `state`, so with the runner stopped an item can stay `running` or `merging` after its run ended. A terminal `run_status` (`completed`, `failed`, `cancelled`, `stopped`) on such an item, or `running` on a `gated` one, means the runner hasn't recorded it yet: show that, and check `runner_status.running`.

An item's `running_step` is the step at work in its run or a run below it, or `null` when none is. For a script that [reports progress](../workflow/language.md#script) it has `progress` (`doing`, and maybe `done` and `total`) and `last_output_at`. The steps of `/api/workflows/runs/{id}/steps` have the same two fields. When a running script reports other progress, `/api/events` sends `workflow_step_progress`:

```json
{"event":"workflow_step_progress","data":{"run_id":"01KKFYDVE7F0X5KPR9Q7CX6SJ3","step_id":"01KKFYE0B2M7T4W8ZC5N9HQJRD","step_name":"verify","progress":{"doing":"UI tests","done":43,"total":74},"last_output_at":"2026-12-23T12:00:00Z"}}
```

A step sends at most one every 2 seconds, with the newest progress, so the last one before the step ends may be missing. New output without new progress sends none, and progress alone doesn't send `queue_changed`: update the shown step from the event.

#### Retrying a failed item

Each failed item has a `retry` object whose `options` say what a retry can do, the recommended one first. `description` is the sentence to show before a person presses Retry:

```json
{"options": [
  {"action": "resume", "from_step": "verify", "description": "Resumes the run from step verify. Earlier finished steps are kept.",
   "option": {"option": "resume_from", "run_id": "01K...", "step": "verify"}},
  {"action": "start_over", "from_step": null, "description": "Starts the ticket over with a new run in the same worktree.",
   "option": {"option": "run_phase_again"}}
]}
```

`POST /api/queue/{item_id}/retry` retries the item. Send the `option` of the entry the person confirmed:

```json
{"option": {"option": "resume_from", "run_id": "01K...", "step": "verify"}}
```

- **`{}`** takes the recommended option, as `conductor queue retry <ticket>` does: a failed ticket run resumes from the recommended step. A failed ticket run that can't be resumed is refused (409 `queue_retry_unavailable`, with the reason), and nothing changes: send the `start_over` entry's `option` to start it over.
- **An entry whose `option` is `null`** has a route of its own, which takes no body:
  - **`close_as_fixed`: `POST /api/queue/{item_id}/close-as-fixed`.** It is offered, first, for an item whose run found its ticket already fixed on the base (`state` `parked` with an `already_fixed` object; `needs_person` is true). It closes the GitHub issue as completed with a link to the evidence comment and makes the item `closed` at once, so the items waiting on it become ready. `start_over` is the other option, for a person who disagrees. If the issue can't be closed, nothing changes and the answer is a 502.
  - **`fix_from_note`: `POST /api/queue/{item_id}/fix-from-note`.** It is offered, first, for an item whose merge stopped at the `human_review` gate a person rejected with a note (`parked_from` `merge`, the `parked_reason` has `rejected at human_review: <note>`). The merge runs again and first has an agent make the change the note asks for, then builds, tests, pushes and reviews it; the person is asked at the gate again if a criterion still needs them. `merge_again` is the other option. A rejection without a note doesn't offer it, and sending it then is a 409 `queue_retry_unavailable` ("the rejection has no note to fix from").
- **The answer of `retry`** has the `item` as the queue has it now, `runner_live` and, since 0.45.0, `message`: a sentence for a person that says what the retry does and when the ticket starts, also when no queue runner is running. The route only records the retry: with no queue runner nothing starts until `conductor queue run` on the Mac.
  - **`use_finished_run`: `POST /api/queue/{item_id}/use-finished-run`.** It is offered, first, for an item parked in its ticket run (`parked_from` `run`) whose own run completed after the park, for example after a resume outside the queue, while its PR is open. The item goes back to `running` on that run and the queue runner reads its result: with an approved or accepted review it goes on to preparing the merge, with any other it is parked again and isn't merged. No new run starts. `start_over` is the other option. A plain `POST …/retry` without an `option` is refused for it (409 `queue_retry_unavailable`), as for any run that can't be resumed, and names this route. Where it isn't offered, sending it is a 409 `queue_retry_unavailable`.
- **The answer of the other three** has `status` (`retrying`), `item_id`, `action`, `issue_closed` (`close-as-fixed` closed the GitHub issue), `unparked` (the items that go back to pending), `runner_running` and `message`, a sentence for a person.

A refused retry changes nothing. `retry` answers with `code`, `message` and `ids`:

| Status | `code` | Why |
|---|---|---|
| 404 | `item_not_found` | no queue item has this ID |
| 409 | `item_not_parked` | the item didn't fail, was already retried, or waits behind another item |
| 409 | `option_not_offered` | the option doesn't apply now, or the item needs `conductor queue approve` |
| 409 | `not_allowed` | conductor refuses it, such as a resume from a step the run doesn't have, or `close_as_done` on `retry`; `message` says why |
| 409 | `changed_meanwhile` | another process kept writing the item: fetch the queue again |
| 422 | `invalid_item_id`, `invalid_body` | the ID or the body can't be read |

`close-as-fixed`, `fix-from-note` and `use-finished-run` answer with a `code`, the sentence to show in `message`, and an empty `ids`. `error` repeats `message` and is deprecated:

| Status | `code` | Why |
|---|---|---|
| 404 | `queue_item_not_found` | no queue item has this ID |
| 409 | `queue_item_not_failed` | the item is in another state, for example because it was already retried |
| 409 | `queue_item_waiting` | it waits behind another item, which `message` names |
| 409 | `queue_item_needs_sign_off` | it needs `conductor queue approve` |
| 409 | `queue_retry_unavailable` | the action doesn't apply, such as `close-as-fixed` for an item that wasn't found already fixed |
| 409 | `queue_item_changed` | it changed during the retry: fetch the queue again. After `close-as-fixed` the issue may already be closed, which `message` says |
| 502 | (none) | `close-as-fixed` couldn't close the GitHub issue; nothing changed |

#### Changing the queue

Since 0.43.0 (`api` 4 in `GET /health`) the API makes the same changes as `conductor queue`:

| Route | Body | What it does |
|---|---|---|
| `POST /api/queue` | `{"items": [{"repo": "alpha", "ticket": "12"}], "place": "last"}` | Adds tickets as one block. Each item can have `base`, `workflow`, `milestone`, `force`, `force_base` and `check`; `place` can be left out. When one is refused, none is added. A ticket the server doesn't know yet syncs its repo first ([ticket sync](#ticket-sync)) |
| `POST /api/queue/move` | `{"items": ["<item_id>"], "place": "last"}` | Moves items as one block |
| `POST /api/queue/remove` | `{"items": ["<item_id>"]}` | Removes items, all or none |
| `POST /api/queue/{item_id}/retry` | `{"option": ...}` | Retries a failed item ([above](#retrying-a-failed-item)) |
| `POST /api/queue/{item_id}/recheck` | none | Runs the ready check again on a ticket that hasn't started ([below](#checking-a-ticket-again)) |
| `POST /api/queue/{item_id}/after` | `{"other": "<item_id>", "option": ...}` | Retries a failed item once another one merged |
| `DELETE /api/queue/{item_id}/fixing` | none | Ends the mark that a failed item is being fixed |
| `PUT /api/queue/pause` | `{"reason": "release", "until": "2026-12-20T18:00:00Z", "allow": "started_runs"}` | Pauses the queue |
| `DELETE /api/queue/pause` | none | Ends the pause |
| `POST /api/queue/runner/stop`, `/cancel-stop`, `/drop-holds` | none | Stops the runner, withdraws that, or makes it ask for the usage again |

- **`place`** is `"first"`, `"last"`, `{"before": "<item_id>"}`, `{"after": "<item_id>"}` or `{"before_unstarted": {"preparatory": ["check"]}}`. The last one is what `conductor queue move --first` does: `"first"` goes ahead of the items that started too.
- **A pause** needs a `reason`, of at most 200 characters. `until` is at most 30 days ahead, and can be left out. `allow` is `nothing` when left out, which also keeps a run whose gate was answered from going on. `conductor queue pause` sends `started_runs`, and `started_runs_and_finish_phases` with `--let-merges-finish`.
- **`POST /api/queue/{item_id}/fixing` and `DELETE /api/queue/{item_id}/after`** are always refused with `not_allowed`: mark an item with `conductor queue fixing`, and hold a merge with `conductor queue hold`.
- **Who may change the queue:** on a server that never had a [server key](#server-keys), only this machine. Once it has one, whoever sends a key in use, from any machine under a [name the server has](#host-names). A refused caller gets a 403, or a 401 for a missing, unknown or revoked key.
- **The answer** has what changed and `runner_live`, not the whole queue. That of a retry also has a `message` for a person. A body needs `Content-Type: application/json`.

#### Checking a ticket again

`POST /api/queue/{item_id}/recheck` (since 0.45.0) runs the [ready check](../queue.md#checking-tickets-before-they-start) again on a ticket that hasn't started, also on one that passed. It takes no body, and follows the same rule on who may change the queue. The answer has `status`, `item_id`, `runner_running` and a `message` to show. `status` is `due` when the ticket is checked again, and `already_due` or `checking` when nothing had to change.

`/recheck` answers a refusal with `code`, the sentence to show in `message`, and an empty `ids`; `error` repeats `message` and is deprecated. Nothing was changed:

| Status | `code` | Meaning |
|---|---|---|
| 404 | `queue_item_not_found` | No queue item has this ID |
| 409 | `queue_item_started` | The ticket started, failed after it did, or has a worktree or a PR from an earlier start |
| 409 | `queue_item_finished` | The item is merged, closed or cancelled |
| 409 | `queue_item_not_checked` | The ticket was added without the check (`--no-check`) |
| 409 | `queue_check_off` | The repo has `queue_check = false` |
| 409 | `queue_check_skipped` | The check was skipped, because the ticket had a worktree or a PR already |
| 409 | `queue_item_changed` | The item changed meanwhile: fetch the queue again |

#### Changes since 0.42

The routes of 0.42 are gone:

| Until 0.42 | Now |
|---|---|
| `POST /api/queue/{item_id}/retry` with `{"action", "from_step"}` | the same path with `{"option"}`, `close-as-fixed` or `fix-from-note` |
| `POST /api/queue/{item_id}/move` with `{"before"}`, `{"after"}`, `{"first"}` or `{"last"}` | `POST /api/queue/move` with `{"items", "place"}` |
| `POST /api/queue/pause` with `{"reason", "for", "let_merges_finish"}` | `PUT /api/queue/pause` with `{"reason", "until", "allow"}` |
| `POST /api/queue/resume` | `DELETE /api/queue/pause` |

### The pools

`GET /api/pools` lists the queue's [pools](../queue.md#changing-a-pools-size-live) with their sizes, holders and waiters, the same JSON as `conductor queue pool list --json`. Beside `pools` it has `unpooled`: the running steps in no pool, so that a view by pool can show every running ticket ([Every running step's pool](../queue.md#every-running-steps-pool)). `GET /api/pools/{pool}` has one of them. `{pool}` is its `id`: `merge:alpha/main` has the id `merge:alpha~2Fmain`.

- **`PUT /api/pools/{pool}/capacity`** sets a size live, with the body `{"capacity": 2, "until": "2026-12-20T18:00:00Z"}`. Without `until` it lasts until it is reset. `DELETE` on the same path gives the pool its size from the config back. A server without a key refuses both, with the 401 `server_has_no_key`; with keys, a `person` key may call them from any machine.
- **Errors** have `code`, `message` and `ids`, as those of every route: decide by `code`, show `message`.
- **`GET /api/pool-assignments`** lists [which workflows use which pool](../queue.md#which-workflows-use-which-pool). `PUT` sets an assignment live, with the body `{"workflow": "review-pr", "pool": "agent"}` and maybe `repo`, `runs`, `capacity` and `for`. `DELETE /api/pool-assignments?workflow=review-pr` removes one, with `repo` and `runs` as further parameters. A server without a key refuses both; with keys, a `person` key may call them from any machine. They answer with what changed and a `message` to show. The errors of this path are those of conductor's other routes, which also have `error`, the same as `message` and deprecated.
- **`/api/events` sends `pools_changed`** within a few seconds of a change by any process, of a pool or an assignment, and when a step in no pool starts or ends. Like `queue_changed` it has no details: fetch `/api/pools` and `/api/pool-assignments` again.
- **Servers with these routes** have an `api` of 2 or more in `GET /health`.
- **The `external` pool** ([The external pool](../queue.md#the-external-pool)) holds the steps that wait on GitHub's CI or another outside source. It has `external: true`, `unlimited: true` and `capacity: null`, and its size can't be set: `PUT` and `DELETE` on its capacity answer 422 with the code `pool_unlimited`. `capacity` can be `null` since `api` 3.
- **The host name counts.** These routes, like every other, answer only under a name of this machine, so that a web page can't reach them by pointing its own domain here. This machine's Tailscale names are accepted automatically; behind another proxy, [list the proxy's name](#host-names).

### Milestones

`GET /api/milestones` lists the open milestones of every registered repo whose tickets come from GitHub, so that a client can show what is planned and what holds it up. Each repo has its `milestones`, each milestone its `tickets` (open and closed), and each ticket its `blockers`. `GET /api/milestones/ticket?repo=<slug>&number=<n>` has one ticket with its `body`.

- **It never waits for GitHub.** The answer is what is stored. A request starts a sync in the background for each repo whose data is older than 5 minutes, and the queue asks for one after it merged a ticket of the repo. The first request after an upgrade therefore gets repos with `synced_at: null` and no milestones.
- **`/api/events` sends `milestones_changed`** when a sync found something new, when a repo's sync error changed, and after a repo's first sync. Like `queue_changed` it has no details: fetch `/api/milestones` again.
- **A failed sync** keeps the data from before and sets the repo's `error`. The next one starts a minute later at the earliest.
- **A ticket's `state`** is `open`, `done` (closed as completed) or `not_planned` (closed for another reason). `umbrella` is true when another issue names it in a `Part k/M of #U` header, or it has the `umbrella` label.
- **A blocker's `repo`** is the slug, or `owner/name` for a repo that isn't registered. One that this account can't read is listed too, with the state `unknown` and the reason in `error`. When nothing says which issue it is, `repo` and `number` are `null` and `reference` says what is known, such as `part 2`.
- **The queue's own state** is in `/api/queue`: join it by `ticket_id`, which is `null` for an issue that the ticket sync hasn't seen. What the queue waits for comes from the [ticket sync](../queue.md#when-a-blocker-counts-as-done), not from here.
- **Servers with these routes** have an `api` of 5 or more in `GET /health`.

### Idle

`GET /api/idle` says whether conductor is idle, and why, so that a client that stays connected (a desktop app) can tell a person when no work is being done, without a notification for each event. It reads the database only.

```json
{"idle":true,"since":"2026-12-26T18:02:11.204+00:00","reason":"needs_you","title":"Idle · needs you","body":"example-repo#42 failed: failed at verify: 2 tests fail. 3 more tickets wait on it.","url":"https://github.com/example-org/example-repo/issues/42","details":{"request_kind":"failed","subject":"example-repo#42","ticket_url":"https://github.com/example-org/example-repo/issues/42","asks":"The work failed: retry it, or decide what to do.","waiting":"3","run_id":"01KKFYDVE7F0X5KPR9Q7CX6SJ3","request":"item|01KKFYCQ2M8E5ZK0TQW3R7N1BV|failed"}}
```

- **Idle** means no workflow run does work, root or child, from the queue or started by hand, and no queue item starts one. A run that waits at a gate or for a usage reset does no work.
- **A spell.** Idle counts once it has lasted `[notifications] idle_after_secs` in `config.toml` (default 180). Before that, and while anything runs, the answer is `{"idle":false}`.
- **`since`** is when the spell began. It stays the same for as long as the spell lasts, also after the server restarts: a client that has told about that `since` already doesn't tell again.
- **`reason`** is the first that applies: `needs_you`, `queue_done`, `usage_limit`, `runner_stopped` or `nothing_to_do`. It can change inside a spell. `title`, `body`, `url` and `details` are those of the `conductor.idle` hook event ([Notification hooks](../notification-hooks.md#conductoridle-and-conductorbusy)); each value in `details` is a string.
- **`/api/events` sends `idle_changed`** within a few seconds when a spell begins and when it ends, whichever process saw it (the server or the TUI). Like `queue_changed` it has no details: fetch `/api/idle` again. A change of reason inside a spell sends none. Events aren't replayed, so also fetch after connecting and after a `lagged` event, and compare `since` with the spell you know.

### Apple push

The server can send Apple push to the iPhone app itself, over APNs, so a locked phone hears of an idle spell and of what needs you without a hook such as ntfy (#4045). It connects out to Apple only; nothing is sent while the Mac sleeps. Without `[notifications.apns]` nothing is sent, and the device routes answer `501`, so the app keeps its local notifications.

```toml
[notifications.apns]
key_path = "/Users/me/.conductor/AuthKey_ABC123DEFG.p8"   # the token key from the Apple developer account; never in a repo
key_id = "ABC123DEFG"
team_id = "TEAM123456"
bundle_id = "com.example.conductor"                       # the app's bundle ID, the topic of every push
```

The key is read from `key_path` to sign a token, and is never logged; an error names the path only.

- **`POST /api/push/devices`** registers a device: `{"token": "<hex>", "environment": "production", "kinds": ["needs_you", "idle"], "server_ref": "home"}`. `environment` is `development` for a development build, whose pushes go to the APNs sandbox. `kinds` defaults to both; an empty list takes none, and an unknown kind is a `422` that names it. `server_ref`, at most 64 characters, is the app's own name for this server: every push to the device repeats it, so an app with several servers can say which one a push is from. Registering the same token again replaces its whole entry, which is how the app changes its kinds. It answers `200` with the device.
- **`DELETE /api/push/devices/{token}`** removes it, with `204`, also for a token that isn't registered. A token APNs answers `410` or `BadDeviceToken` for is removed by the server.

What is sent, each once, whichever process (the server or the TUI) saw it first. A push says what is, with no actions: deciding means reading the plan or the PR first.

| Kind | When | Push | Custom data |
|---|---|---|---|
| `idle` | An idle spell begins | Alert with the `conductor.idle` title and body; `thread-id` and `apns-collapse-id` `conductor-idle`, so a new spell replaces the old notification; the normal interruption level | `{"kind": "idle", "reason", "url"}` |
| `idle` | The spell ends | Background (`content-available`) | `{"kind": "busy"}` |
| `needs_you` | A `needs_you.waiting` | Alert with its title and body; `thread-id` `<repo>#<ticket>`; a collapse ID made from the request's key | `{"kind": "needs_you", "request", "request_kind", "url"}` |
| `needs_you` | Its `needs_you.done` | Background | `{"kind": "needs_you_done", "request"}` |

Every push also has `server_ref` when the device registered one. `request` is the request's `key`, the same in both of its pushes and in `details.request` of an idle spell with the reason `needs_you`. A device that takes `needs_you` and got that request's alert gets no idle alert for it; one that takes only `idle` still does. As the request's notice can be written a few seconds after the spell begins, that idle alert waits up to 30 seconds for it.

`url` is the app's own target:

- `conductor://queue/items/<id>`: a queue item;
- `conductor://runs/<run_id>/gates/<step_id>`: a gate;
- `conductor://runs/<run_id>`: another request of a run;
- `conductor://agent-runs/<id>`: an agent's question;
- `conductor://queue`: anything else, and an idle spell for any reason but `needs_you`.

### Compressed answers

An answer of 1 KB or more is sent gzip-compressed, with `Content-Encoding: gzip`, when the client's `Accept-Encoding` allows gzip. A smaller answer, or any answer to a client that doesn't ask, is sent as it is. The `/api/events` stream is never compressed, so a live event goes out at once. There is no setting for it.

### Request timings

The server measures every request: its route template (`/api/workflows/runs/{id}`, not the path with the ID), method and status, the time until its answer was sent, the answer's bytes and the SQLite statements it ran. `GET /api/debug/timings`, answered only to this machine on a server without a key and to any machine with a key in use, reports them since the server started:

- **Per route and method:** `count`, `statuses`, `median_ms`, `p95_ms` (the slowest 5% take this long or longer), `max_ms`, `median_bytes`, `max_bytes`, `median_statements` and `max_statements`. The bytes are the answer's size before compression. A request no route matched counts under `unmatched`. Medians and `p95_ms` are read from bounded histograms, at most 10% off; counts and largest values are exact. Statements that runkon-http runs on threads of its own aren't seen, so for the pool and queue routes it answers alone, the statements are a lower bound.
- **`live_events`:** the `/api/events` streams `open` now, `connections_total`, `events_sent` (keep-alives left out) and `bytes`. The streams aren't in `routes`.
- **`clients`:** requests and requests per minute per client, page and route. The client is the first product of `User-Agent` (`ConductorMac/1.4`, `curl/8.5.0`), `unknown` without one. The page is the first part of a `Referer` of `conductor://<page>/…`, such as `now` for `conductor://now/run/01…`; any other `Referer`, or none, is no page (`null`). A value is cut to 64 characters, and any character other than an ASCII letter, digit, `-`, `.`, `_` or `/` becomes `_`. Past 50 clients or 100 pages, a new one counts as `other`.
- **`repeats`:** per client and route, the requests that asked for the same path (with its query) as an earlier one of the client within 5 seconds, with up to 5 of those paths.
- **`load_average_1m`:** this machine's load over the last minute, to read the times against; `null` where the system has none.

A request that takes 500 ms or more is logged at `warn` with those fields. Set another threshold in `~/.conductor/config.toml`; the server reads it when it starts, and refuses 0:

```toml
[server]
slow_request_ms = 1000
```

`scripts/replay-api.sh` replays the apps' requests against a copy of a database and prints the report; the baseline it measured is in [docs/perf/api-baseline.md](../perf/api-baseline.md).

## Ticket sync

The server syncs the tickets of every registered repo from its issue sources, as `conductor tickets sync` does: new tickets, edits, "blocked by" links and closed tickets. Nobody has to open the TUI for it.

- **When.** The first round runs 10 seconds after the server starts, then one every `sync_interval_minutes` under `[general]` in `~/.conductor/config.toml`. The default is 15. The value is read when the server starts.
- **`sync_interval_minutes = 0`** turns the timer off, in the server and in the TUI. `conductor tickets sync` and the TUI's `s` key still sync.
- **One round at a time.** A round that takes longer than the interval delays the next one; two never run side by side.
- **A failing repo stops nothing.** The other repos are synced, and the error is logged with the repo. The same error of the same repo is logged at WARN once, and again only when it changes or after the repo has synced.
- **Live event.** A repo whose sync added or closed a ticket is followed by `milestones_changed` on `/api/events`, since `/api/milestones` is the response built from the tickets. There is no ticket event of its own.
- **The TUI stands down.** While a server runs on this conductor home, the TUI's timer syncs nothing; without one, it syncs on the same interval. Its `s` key works either way.
- **Sync now.** `POST /api/tickets/sync` syncs every repo, and `POST /api/tickets/sync?repo=<slug>` one, without waiting for the timer. It takes no body and answers when the sync is done: `{"repos": [{"repo": "alpha", "repo_id": "01…", "synced": 12, "added": 1, "closed": 2, "error": null}]}`, one entry per repo in the order of `GET /api/repos`. `synced`, `added` and `closed` count the tickets of the sources that succeeded; `error` is `null`, or the errors of the sources that failed, each after its source type (`github: …`). A failing repo doesn't stop the others. It may be called as `POST /api/queue` may: from this machine, or with a key in use once the server has had one.
- **One sync per repo at a time.** The timer, `POST /api/tickets/sync` and `POST /api/queue` share it: a sync asked for while one of the repo runs waits for that one and gets its result. A sync goes on when the client stops waiting. Send the same request again to wait for it again; once it has ended, a new one starts. A sync that added or closed a ticket emits `milestones_changed`, once per repo.
- **Queueing a ticket filed a moment ago.** `POST /api/queue` with a ticket the server doesn't know yet syncs its repo first, once for all such tickets of the repo, then adds them. A ticket still unknown then is refused with a 422 `invalid_request` whose message says the repo was synced and has no such open ticket, and nothing is added.

## Moving from conductor-web

Until 0.42 the server was a binary of its own, `conductor-web`. Since 0.43.0 it is part of `conductor`, under a new name:

| Until 0.42 | Now |
|---|---|
| `conductor-web` | `conductor server run` |
| `conductor web token` | `conductor server key create <name>` (`conductor server token` is gone too) |
| `[web]` in `~/.conductor/config.toml` | `[server]` |
| `~/.conductor/web-token` | `~/.conductor/server-token` |
| `CONDUCTOR_WEB_TOKEN` | `CONDUCTOR_SERVER_TOKEN` |
| `install-web.sh`, `install-cli.sh --web`, `conductor dev reinstall --web` | `./install-cli.sh` or `conductor dev reinstall`: the CLI install covers the server |
| `web_launchd_label` for `upgrade-remote.sh` | `server_launchd_label` |
| kind `web` in `conductor dev processes` | `server` |

`CONDUCTOR_HOST`, `CONDUCTOR_PORT` and the `/api` routes are the same, but for those that [change the queue](#changing-the-queue).

- **The token moves by itself.** The first `conductor server run` renames the file, so paired phones stay signed in. If both files exist, `server-token` is used and a warning names the other, which you can delete.
- **The config section you rename yourself.** With a setting in `[web]`, every command that reads the config stops with an error that names the file and the line. An empty `[web]`, which older versions wrote when they saved the config, still loads with a warning; delete it.
- **Other old names fail** with an error that names the new one.
- **The install removes the old binary.** A `conductor-web` that is still running keeps running, and `conductor dev processes` lists it as stale with its PID. Stop it and start `conductor server run`, or [install the service](#run-it-as-a-service). `conductor server install` also replaces a launchd job named `com.devinrosen.conductor-server` that still runs `conductor-web`; pass it the job's `--host` and `--port`. For a launchd job with another name, run `scripts/release/move-server.sh plist <label>` from a checkout ([details](../releasing.md#moving-a-launchd-job-from-conductor-web)).

## Upgrading to 0.30.0

- **Install iPhone app 1.1.0 or later first.** Older builds call routes that conductor 0.30.0 removed.
- **Browser push is gone.** A `[web.push]` section in `~/.conductor/config.toml` is ignored; you can delete it. For alerts, use [notification hooks](../notification-hooks.md).

## Custom Bind Address

By default, the server binds to `127.0.0.1:3000` (localhost only). You can override the host and port with the flags of `conductor server run`, or with environment variables. A flag wins:

| Variable | Default | Description |
|---|---|---|
| `CONDUCTOR_HOST` | `127.0.0.1` | IP address to bind to |
| `CONDUCTOR_PORT` | `3000` | Port to listen on |
| `CONDUCTOR_SERVER_TOKEN` | (unset) | The old server token. Overrides `~/.conductor/server-token`. The server stores it as the key `server-token` when it starts. See [Moving from the token](#moving-from-the-token) |

| Flag | Description |
|---|---|
| `--host <IP>` | IP address to bind to |
| `--port <PORT>` | Port to listen on |
| `--allow-plain-http` | Start with a server key or token on a non-loopback address even though the server speaks plain HTTP. See [below](#plain-http-is-refused-with-a-key) |

To allow access from other devices on your network without a proxy (prefer the setups in [Reaching the server from another network](#reaching-the-server-from-another-network)):

```bash
CONDUCTOR_HOST=0.0.0.0 conductor server run
```

To change the port:

```bash
CONDUCTOR_PORT=8080 conductor server run
```

## Remote Access via Tailscale

If you want to reach the server from your phone or another device on your [Tailscale](https://tailscale.com/) network, use `tailscale serve` to proxy traffic to the local server:

```bash
tailscale serve --bg 3000
```

This forwards your Tailscale hostname to `localhost:3000` with automatic HTTPS.

> **macOS note:** The Tailscale CLI isn't on your PATH by default. Either use the full path or create an alias:
> ```bash
> # Full path
> /Applications/Tailscale.app/Contents/MacOS/Tailscale serve --bg 3000
>
> # Or add an alias to ~/.zshrc
> alias tailscale="/Applications/Tailscale.app/Contents/MacOS/Tailscale"
> ```

### Host names

<a id="host-names-for-the-pool-routes"></a>
<a id="allow-the-tailscale-name-for-the-pool-routes"></a>

Every route, `/health` included, answers only under names it knows: `localhost`, `127.0.0.1`, `[::1]`, the address it binds (`--host` or `CONDUCTOR_HOST`), this machine's Tailscale names and the names in `[server] hosts`. Under another name it answers 403 with the code `foreign_host`, and a `message` that names the host to add. This applies whether or not the server has a key, so that a web page can't read the API by pointing its own domain at this machine (DNS rebinding).

**Tailscale names are added for you.** When the server starts, it runs `tailscale status --json` and accepts this machine's MagicDNS name (such as `mac.example.ts.net`) and its tailnet IPs, so `tailscale serve` and devices that use the tailnet name or address need no config. On macOS it uses `/Applications/Tailscale.app/Contents/MacOS/Tailscale` when `tailscale` isn't on `PATH`. It sets `TAILSCALE_BE_CLI=1` for that command, because the app's program otherwise acts as the app when no terminal started it, as under launchd. The names are read only at the start: after renaming the machine in Tailscale, restart the server.

**When the names aren't found,** the server starts anyway and answers requests under them with 403 `foreign_host`. To find out why:

1. Look in the log of the last start ([the service's log](#run-it-as-a-service) is `~/.conductor/logs/conductor-server.log`). `Accepted host names` lists every name the server answers under. `No Tailscale host names` says what went wrong: a warning with the start of the output when `tailscale` printed something that isn't a status, or an info line when it is missing, fails or takes longer than 5 seconds.
2. Run `tailscale status --json` yourself. It has to print a status with this machine under `Self`.
3. Once that works, restart the server (`conductor server restart` for the service). If it can't work, list the name in `[server] hosts`, as below.

**The start log lists every accepted name** in one line, `Accepted host names: …`. Check a 403 against it.

**Other names go in `[server] hosts`.** For a proxy that passes on a name of its own, such as Caddy, or a custom name, add it to `~/.conductor/config.toml`, without `https://`, and restart the server:

```toml
[server]
hosts = ["proxy.example.com"]
```

An entry that can't be a host name stops the server at its start. When it binds `0.0.0.0`, list any other names and addresses your devices use.

**To turn the Tailscale lookup off,** set `tailscale_hosts = false` and restart the server:

```toml
[server]
tailscale_hosts = false
```

To stop serving:

```bash
tailscale serve --bg 3000 off
```

## Reaching the server from another network

The server speaks plain HTTP and, until you make a [server key](#server-keys), takes no changes and answers reads only from its own machine ([Without a key](#without-a-key)). So make a key for each device first. How to expose the server depends on who else is on the network.

### Your own tailnet

When only your devices are on the network, the network is the lock. Keep the server on `127.0.0.1` (the default) and let `tailscale serve` add HTTPS, as in [Remote Access via Tailscale](#remote-access-via-tailscale). A key per device is still needed: without one, the server refuses what `tailscale serve` forwards.

### A shared network or work VPN

When other people can reach the machine, make a [server key](#server-keys) for each device. From the first key on, every route but `/health` needs one:

```bash
curl -H "Authorization: Bearer cdk_4f1c…e09a" https://<host>/api/repos
```

A missing, unknown or revoked key gets `401` with an empty body. `/api/events` takes the same header.

### A TLS terminator is required

A key sent over plain HTTP can be read off the wire. The server has no TLS of its own, so keep it on `127.0.0.1` and put a TLS terminator on the same machine in front of it:

- **`tailscale serve`** (tailnet devices, automatic certificates):

  ```bash
  tailscale serve --bg 3000
  ```

- **Caddy** (any network; Caddy gets or makes the certificate). A minimal `Caddyfile`:

  ```
  conductor.example.internal {
      reverse_proxy 127.0.0.1:3000
  }
  ```

The proxy connects from localhost, but a server without a key still refuses the requests it forwards: it adds `X-Forwarded-For`, and names the proxy's host ([Without a key](#without-a-key)). Make a key before you put a proxy in front.

### Plain HTTP is refused with a key

The server refuses to start when it has a server key (a revoked one counts) or a token, and the address it binds is not a loopback address, because the key would cross the network in clear text. `conductor server install` refuses the same. The error names the fix: bind `127.0.0.1` and use a TLS terminator. If something else already encrypts the path (an encrypted VPN tunnel you trust end to end, for example), start it anyway with:

```bash
CONDUCTOR_HOST=0.0.0.0 conductor server run --allow-plain-http
```

It then logs a warning that keys travel in plain text. A non-loopback bind without a key or token still starts, with a warning that it takes no changes and answers only this machine, and that names `conductor server key create <name>`.

### Server keys

A server key is for one device or machine, named for it, and can be revoked alone. Once the server has had a key, every route but `/health` needs one in use, from this machine too.

**Pairing a device.** Make a key for it, and paste the key into the app's Token field:

```text
$ conductor server key create "iPhone"
This is the first key. From now on the server refuses every caller without one.
Make it? [y/N] y
cdk_4f1c…e09a
Made the person key "iPhone". It isn't shown again.
```

The question comes only before the first key, when no token is set up either: until then the server takes no changes, and answers reads only from this machine. It goes to stderr, so stdout has only the key. Anything but `y` or `yes` makes no key. Without a terminal (a script), `create` makes no first key unless you pass `--yes`.

| Command | What it does |
|---|---|
| `conductor server key create <name> [--role person\|machine] [--yes]` | Makes a key and prints it once. The key alone goes to stdout and the words to stderr, so `conductor server key create iPhone \| pbcopy` keeps it off the screen. The role is `person` unless given: a `person` key may do everything, a `machine` key only read. `--yes` makes the first key without asking |
| `conductor server key list [--json]` | Lists every key, the revoked ones too, with its id, name, role, when it was made, last used and revoked. It never shows a key or a digest. `--json` prints `{ "keys": [...] }`, with `last_used_at` null for a key never used and `revoked_at` null for a key in use |
| `conductor server key revoke <name>` | Revokes the key in use with that name. Its row stays, with the time it was revoked |

- **A key counts at once.** The server looks the key up on each request, so a key you make or revoke counts at the next request, without a restart.
- **After the last key is revoked, every caller is refused**, also after a restart, until you make a new key. `create` works on the database, so it can't lock you out.
- **The last use is written at most once an hour**, so `last used` can be an hour old.
- **Without any key**, the server logs a warning at its start that it takes no changes, and answers reads only from this machine, and that names `conductor server key create <name>`. `conductor server status` says so in its `Keys` line.
- **Only the key's SHA-256 digest is stored**, in `conductor.db`. A lost key can't be shown again: revoke it and make a new one.
- **A name is unique among the keys in use.** A revoked key's name can be used for a new key, and `list` tells the two apart by their `id`.
- **The first key in use must be a `person` key**, so a machine key alone can't lock the apps out.
- **`create` and `revoke` are a person's.** In an agent's shell (`CLAUDECODE=1`) they are refused with exit 74, as `conductor queue watch-mode <mode>` is. `list` works there. No MCP tool or route makes or revokes a key.
- **Another conductor reads this one** with a `machine` key and `conductor server remote add`: see [Reading another machine's queue](two-machines.md).

### Roles

Each key has a role, which `conductor server key create --role` sets:

| Role | May call | For |
|---|---|---|
| `person` | every route | a person's device, such as the iPhone app. Keep it out of files and environment variables that a script or an agent reads |
| `machine` | `GET` (and `HEAD`) only | another computer, a script or an agent that only reads: a dashboard, a monitor, a build machine |

A `machine` key on a route that changes something gets a 403, and nothing changes:

```json
{
  "code": "role_not_allowed",
  "message": "The key \"Build PC\" can only read. Use a person key for this.",
  "ids": [],
  "error": "The key \"Build PC\" can only read. Use a person key for this."
}
```

`error` is deprecated, the same as `message`, as on conductor's other errors. The rule holds for every route, the pools' and the queue's too. The route table and `x-role` in the OpenAPI document name the role each route needs: `machine` for one either kind of key may call, `person` for one only a person key may.

### Without a key

A server that has never had a key, and has no old token, takes no change from anyone, also from this machine, and answers a read only from its own machine. `/health` answers everyone. A read is from this machine when all three hold:

- the connection comes from a loopback address,
- the `Host` is `localhost` or a loopback address,
- there is no `Forwarded`, `X-Forwarded-For` or `X-Forwarded-Host` header.

So a read through `tailscale serve` or another proxy on this machine is from elsewhere, though the proxy connects from localhost. These only ever refuse a caller: no header lets one in.

| Server | Caller | Read | Change |
|---|---|---|---|
| without a key | its own machine | 200 | 401 `server_has_no_key` |
| without a key | elsewhere, or through a proxy | 401 `server_has_no_key` | 401 `server_has_no_key` |
| with keys | no key, unknown or revoked | 401, empty | 401, empty |
| with keys | a `machine` key | 200 | 403 `role_not_allowed` |

The refusal has `WWW-Authenticate: Bearer`, which the apps show as a refused key, and this body:

```json
{
  "code": "server_has_no_key",
  "message": "This server has no key yet, so it takes no changes, and answers only its own machine. Run `conductor server key create <name>` there and use that key.",
  "ids": [],
  "error": "This server has no key yet, so it takes no changes, and answers only its own machine. Run `conductor server key create <name>` there and use that key."
}
```

The rule holds for every route, the pools', the queue's and `/api/events` too. The CLI, the MCP server and the queue runner work on the database, and need no key. Once the server has a key, a request that brings a key in use may call every route from any machine, under a [name the server has](#host-names), and the role decides the rest.

**Who is calling.** `GET /api/caller` says which key the request brings, for either role:

```json
{ "kind": "key", "id": "01MB0A7Q2M", "name": "iPhone", "role": "person" }
```

On a server that never had a key it answers `{ "kind": "open_server" }`, only to this machine. The `id` is the one in `conductor server key list`. An app tells keys apart by it, since a revoked key's name can be used again; the name is only for showing.

### Moving from the token

Before keys, one server token (`~/.conductor/server-token`, made by the old `conductor server token`, or `CONDUCTOR_SERVER_TOKEN`) guarded the server. Nothing has to be done after the upgrade:

- **The token becomes a key.** At its next start the server stores the token as the `person` key `server-token`, so an app that sends it goes on working. `conductor server key list` shows it. `CONDUCTOR_SERVER_TOKEN` wins over the file when both are set, and the server refuses to start if the file can be read by group or other users (fix it with `chmod 600 ~/.conductor/server-token`).
- **Then move device by device.** Make a key for each device and paste it into the app in place of the token. `last used` in `conductor server key list` shows when `server-token` is no longer used.
- **Revoke `server-token`** when nothing uses it: `conductor server key revoke server-token` deletes the token file too. A token whose key was revoked is never stored again, so a `CONDUCTOR_SERVER_TOKEN` that is still set doesn't bring it back; unset it when you can.
- **`conductor server token` is gone.** With or without `--rotate` it fails with exit 27 and names `conductor server key create <name>`, and writes no file. To sign a device out, revoke its key; to replace the token, revoke `server-token` and make a key for each device. A token file changed by hand still replaces the `server-token` key at the next start of the server, and the old token is refused.
- **A server without a key or a token refuses changes since 0.56.0.** Make a key for each device **before** the update: `conductor server key create <name>`.

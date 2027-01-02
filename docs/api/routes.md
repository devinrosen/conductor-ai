# API routes

<!-- Generated from the route code: don't edit. Run `cargo run --bin gen-api-docs` instead. -->

The routes of `conductor server run`. Parameters, bodies and errors are in [openapi.json](openapi.json). Both files are generated with `cargo run --bin gen-api-docs`.

- **No login until the first key:** anyone who can reach the server's port can call the API while the server has never had a server key. By default the server listens on 127.0.0.1 only.
- **A key:** once the server has had one (`conductor server key create <name>`), every route but `/health` needs a key in use (`Authorization: Bearer <key>`).
- **Role:** a `person` key may call every route. A `machine` key may only read (`GET`), and gets a 403 with the code `role_not_allowed` on any other method. `GET /api/caller` says which key a caller holds.
- **Without a key:** who may call the route while the server has never had a key. **Localhost only** refuses a request whose connection comes from another machine; a proxy on the same machine, such as `tailscale serve`, connects from localhost, so the requests it forwards are accepted. With a key, a request that brings a key in use may come from any machine.

| Method | Path | What it does | Effect | Role | Without a key |
|---|---|---|---|---|---|
| GET | `/api/agent/runs` | List the agent runs of all repos, newest first: 50 by default and at most 500. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/agent/runs/{id}` | Get one agent run. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/agent/runs/{id}/feedback` | List the questions an agent run has asked, with their answers. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/agent/runs/{id}/timeline` | Show where an agent run's time goes. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/caller` | Say which key the caller holds, and its role. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/debug/timings` | What the requests since the server started cost, per route, and who asked. | reads | `machine` or `person` | **localhost only** |
| GET | `/api/events` | Stream live events, as server-sent events. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/github/owners` | Show the GitHub account `gh` uses on the server's machine, and its organisations. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/github/repos` | List an owner's GitHub repos, each with the registered repo it is, if any. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/idle` | Say whether conductor is idle now, and why. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/milestones` | List the open milestones of every repo, with their tickets and what blocks those. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/milestones/ticket` | Show one ticket of an open milestone, with its body. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/needs-you` | List what a person is asked to answer, oldest first. | reads | `machine` or `person` | anyone who can reach the server |
| DELETE | `/api/pool-assignments` | Remove a live assignment, so that the config's or the built-in one counts again. | **changes** | `person` | **localhost only** |
| GET | `/api/pool-assignments` | List which workflows take their places in which pool. | reads | `machine` or `person` | anyone who can reach the server |
| PUT | `/api/pool-assignments` | Choose the pool in which a workflow's runs take their places. | **changes** | `person` | **localhost only** |
| GET | `/api/pools` | Every pool in use, and every configured key and pattern | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/pools/{pool}` | One pool or pattern | reads | `machine` or `person` | anyone who can reach the server |
| DELETE | `/api/pools/{pool}/capacity` | Clear the size set on a pool or pattern, so its default applies again | **changes** | `person` | **localhost only** |
| PUT | `/api/pools/{pool}/capacity` | Set the size of a pool or pattern, for good or until a time | **changes** | `person` | **localhost only** |
| POST | `/api/push/devices` | Register a device for Apple push. | **changes** | `person` | anyone who can reach the server |
| DELETE | `/api/push/devices/{token}` | Remove a device: it gets no more pushes. A token that isn't registered is no error. | **changes** | `person` | anyone who can reach the server |
| GET | `/api/queue` | The runner, and the queue's items with what each waits for | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/queue` | Add items, made by the host from its own requests, as one block | **changes** | `person` | **localhost only** |
| GET | `/api/queue/milestone-report` | Show how long a milestone took and where the time went. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/queue/move` | Move items as one block, in the order given | **changes** | `person` | **localhost only** |
| DELETE | `/api/queue/pause` | Clear the pause | **changes** | `person` | **localhost only** |
| PUT | `/api/queue/pause` | Pause the runner: nothing new starts but what the pause allows | **changes** | `person` | **localhost only** |
| GET | `/api/queue/recap` | Show what happened in the queue since a time. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/queue/remove` | Remove items, all or none; not one whose run hasn't ended | **changes** | `person` | **localhost only** |
| GET | `/api/queue/report` | Show a milestone's report under its old path. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/queue/runner/cancel-stop` | Withdraw a stop the runner wasn't told of yet | **changes** | `person` | **localhost only** |
| POST | `/api/queue/runner/drop-holds` | Ask the live runner to drop its holds on pools and ask the host again | **changes** | `person` | **localhost only** |
| POST | `/api/queue/runner/stop` | Ask the live runner to stop at its next poll; runs go on | **changes** | `person` | **localhost only** |
| GET | `/api/queue/trends` | Compare the finished milestones: cost, where each ticket's time went, steps and failures. | reads | `machine` or `person` | anyone who can reach the server |
| PUT | `/api/queue/watch-mode` | Set the watch mode. | **changes** | `person` | **localhost only** |
| GET | `/api/queue/{item_id}` | One queue item, open or done, with what it waits for | reads | `machine` or `person` | anyone who can reach the server |
| DELETE | `/api/queue/{item_id}/after` | Release an item from its hold on another now | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/after` | Hold an item until another is done; a parked one is retried then | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/close-as-fixed` | Close an item whose run found its ticket already fixed, and the ticket's GitHub issue. | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/fix-from-note` | Fix a PR from the note a person rejected its gate with, then run its merge again. | **changes** | `person` | **localhost only** |
| DELETE | `/api/queue/{item_id}/fixing` | Clear a parked item's being-fixed mark | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/fixing` | Mark a parked item as being fixed by the caller, until a time | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/recheck` | Check a ticket that hasn't started again. | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/retry` | Retry a parked item, with an option its park offers or the recommended one | **changes** | `person` | **localhost only** |
| POST | `/api/queue/{item_id}/use-finished-run` | Take a parked item on from its own ticket run, which completed after the item was parked. | **changes** | `person` | **localhost only** |
| GET | `/api/repos` | List the registered repos. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/repos` | Add a repo. | **changes** | `person` | **localhost only** |
| GET | `/api/repos/adding` | List the repos being added, and the adds that failed. | reads | `machine` or `person` | anyone who can reach the server |
| DELETE | `/api/repos/{id}` | Remove a repo, with its tickets, worktree records, and workflow and agent runs. | **changes** | `person` | **localhost only** |
| GET | `/api/repos/{id}/removal` | Show what removing a repo would delete, and what is in the way. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/repos/{id}/worktrees` | List a repo's worktrees, without the merged and abandoned ones unless asked for. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/tickets/flow` | How fast GitHub tickets are filed and closed, and how many days of work are open. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/tickets/sync` | Sync the tickets of every repo, or of one, now. | **changes** | `person` | **localhost only** |
| GET | `/api/workflows/runs` | List workflow runs, newest first, with their active steps and time estimates. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}` | Get one workflow run, with the gates waiting in it. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/cancel` | Cancel a workflow run. | **changes** | `person` | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/dismiss` | Dismiss an ended workflow run, or undo the dismissal. | **changes** | `person` | **localhost only** |
| POST | `/api/workflows/runs/{id}/gate/approve` | Approve the gate a workflow run is waiting at. | **changes** | `person` | **localhost only** |
| GET | `/api/workflows/runs/{id}/gate/plan` | Read the plan that a run's waiting gate asks to review. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/gate/reject` | Reject the gate a workflow run is waiting at. | **changes** | `person` | **localhost only** |
| POST | `/api/workflows/runs/{id}/pause` | Pause a workflow run at its next step. | **changes** | `person` | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/resume` | Resume a failed or stopped workflow run, or restart it. | **changes** | `person` | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}/steps` | List a workflow run's steps, with their attempt numbers. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}/steps/{step_name}/log` | Read the log of a workflow run's step. | reads | `machine` or `person` | anyone who can reach the server |
| GET | `/api/worktrees/{id}` | Get one worktree. | reads | `machine` or `person` | anyone who can reach the server |
| POST | `/api/worktrees/{id}/agent/feedback/{feedback_id}/respond` | Answer an agent's pending question, which resumes the agent. | **changes** | `person` | anyone who can reach the server |
| GET | `/health` | Check that the server is up, and which build it is. | reads | no key | anyone who can reach the server |

## Error codes

Every error with a body has `code`, `message` and `ids`; conductor's own routes also have `error`, the same as `message`, which is deprecated. A refusal has a code of its own, listed under its operation in [openapi.json](openapi.json). Every other error has the code of its status:

| Status | `code` | When |
|---|---|---|
| 400 | `invalid_request` | Bad Request, without a code of its own |
| 403 | `forbidden` | Forbidden, without a code of its own |
| 404 | `not_found` | Not Found, without a code of its own |
| 405 | `method_not_allowed` | Method Not Allowed, without a code of its own |
| 409 | `conflict` | Conflict, without a code of its own |
| 413 | `invalid_request` | Payload Too Large, without a code of its own |
| 415 | `invalid_request` | Unsupported Media Type, without a code of its own |
| 422 | `invalid_request` | Unprocessable Entity, without a code of its own |
| 500 | `internal_error` | Internal Server Error, without a code of its own |
| 501 | `not_configured` | Not Implemented, without a code of its own |
| 502 | `upstream_failed` | Bad Gateway, without a code of its own |
| 404 | `no_such_route` | A path under `/api` that no route has |

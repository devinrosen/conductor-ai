# API routes

<!-- Generated from the route code: don't edit. Run `cargo run --bin gen-api-docs` instead. -->

The routes of `conductor server run`. Parameters, bodies and errors are in [openapi.json](openapi.json). Both files are generated with `cargo run --bin gen-api-docs`.

- **No login:** anyone who can reach the server's port can call the API while the server has never had a server key. Once it has had one, every route but `/health` needs a key in use (`Authorization: Bearer <key>`). By default the server listens on 127.0.0.1 only.
- **Localhost only:** the route refuses a request whose connection comes from another machine. A proxy on the same machine, such as `tailscale serve`, connects from localhost, so the requests it forwards are accepted.
- **Localhost only without a key:** the same while the server has never had a key. Once it has one (`conductor server key create <name>`), a request that brings a key in use may come from any machine.

| Method | Path | What it does | Effect | Who may call it |
|---|---|---|---|---|
| GET | `/api/agent/runs` | List the newest agent runs of all repos, up to 500. | reads | anyone who can reach the server |
| GET | `/api/agent/runs/{id}` | Get one agent run. | reads | anyone who can reach the server |
| GET | `/api/agent/runs/{id}/feedback` | List the questions an agent run has asked, with their answers. | reads | anyone who can reach the server |
| GET | `/api/agent/runs/{id}/timeline` | Show where an agent run's time goes. | reads | anyone who can reach the server |
| GET | `/api/debug/timings` | What the requests since the server started cost, per route, and who asked. | reads | **localhost only** |
| GET | `/api/events` | Stream live events, as server-sent events. | reads | anyone who can reach the server |
| GET | `/api/idle` | Say whether conductor is idle now, and why. | reads | anyone who can reach the server |
| GET | `/api/milestones` | List the open milestones of every repo, with their tickets and what blocks those. | reads | anyone who can reach the server |
| GET | `/api/milestones/ticket` | Show one ticket of an open milestone, with its body. | reads | anyone who can reach the server |
| GET | `/api/needs-you` | List what a person is asked to answer, oldest first. | reads | anyone who can reach the server |
| DELETE | `/api/pool-assignments` | Remove a live assignment, so that the config's or the built-in one counts again. | **changes** | **localhost only** |
| GET | `/api/pool-assignments` | List which workflows take their places in which pool. | reads | anyone who can reach the server |
| PUT | `/api/pool-assignments` | Choose the pool in which a workflow's runs take their places. | **changes** | **localhost only** |
| GET | `/api/pools` | Every pool in use, and every configured key and pattern | reads | anyone who can reach the server |
| GET | `/api/pools/{pool}` | One pool or pattern | reads | anyone who can reach the server |
| DELETE | `/api/pools/{pool}/capacity` | Clear the size set on a pool or pattern, so its default applies again | **changes** | **localhost only** |
| PUT | `/api/pools/{pool}/capacity` | Set the size of a pool or pattern, for good or until a time | **changes** | **localhost only** |
| POST | `/api/push/devices` | Register a device for Apple push. | **changes** | anyone who can reach the server |
| DELETE | `/api/push/devices/{token}` | Remove a device: it gets no more pushes. A token that isn't registered is no error. | **changes** | anyone who can reach the server |
| GET | `/api/queue` | The runner, and the queue's items with what each waits for | reads | anyone who can reach the server |
| POST | `/api/queue` | Add items, made by the host from its own requests, as one block | **changes** | **localhost only** without a key |
| GET | `/api/queue/milestone-report` | Show how long a milestone took and where the time went. | reads | anyone who can reach the server |
| POST | `/api/queue/move` | Move items as one block, in the order given | **changes** | **localhost only** without a key |
| DELETE | `/api/queue/pause` | Clear the pause | **changes** | **localhost only** without a key |
| PUT | `/api/queue/pause` | Pause the runner: nothing new starts but what the pause allows | **changes** | **localhost only** without a key |
| GET | `/api/queue/recap` | Show what happened in the queue since a time. | reads | anyone who can reach the server |
| POST | `/api/queue/remove` | Remove items, all or none; not one whose run hasn't ended | **changes** | **localhost only** without a key |
| GET | `/api/queue/report` | Show a milestone's report under its old path. | reads | anyone who can reach the server |
| POST | `/api/queue/runner/cancel-stop` | Withdraw a stop the runner wasn't told of yet | **changes** | **localhost only** without a key |
| POST | `/api/queue/runner/drop-holds` | Ask the live runner to drop its holds on pools and ask the host again | **changes** | **localhost only** without a key |
| POST | `/api/queue/runner/stop` | Ask the live runner to stop at its next poll; runs go on | **changes** | **localhost only** without a key |
| GET | `/api/queue/trends` | Compare the finished milestones: cost, where each ticket's time went, steps and failures. | reads | anyone who can reach the server |
| PUT | `/api/queue/watch-mode` | Set the watch mode. | **changes** | **localhost only** without a key |
| GET | `/api/queue/{item_id}` | One queue item, open or done, with what it waits for | reads | anyone who can reach the server |
| DELETE | `/api/queue/{item_id}/after` | Release an item from its hold on another now | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/after` | Hold an item until another is done; a parked one is retried then | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/close-as-fixed` | Close an item whose run found its ticket already fixed, and the ticket's GitHub issue. | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/fix-from-note` | Fix a PR from the note a person rejected its gate with, then run its merge again. | **changes** | **localhost only** without a key |
| DELETE | `/api/queue/{item_id}/fixing` | Clear a parked item's being-fixed mark | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/fixing` | Mark a parked item as being fixed by the caller, until a time | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/recheck` | Check a ticket that hasn't started again. | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/retry` | Retry a parked item, with an option its park offers or the recommended one | **changes** | **localhost only** without a key |
| POST | `/api/queue/{item_id}/use-finished-run` | Take a parked item on from its own ticket run, which completed after the item was parked. | **changes** | **localhost only** without a key |
| GET | `/api/repos` | List the registered repos. | reads | anyone who can reach the server |
| GET | `/api/repos/{id}/worktrees` | List a repo's worktrees, without the merged and abandoned ones unless asked for. | reads | anyone who can reach the server |
| POST | `/api/tickets/sync` | Sync the tickets of every repo, or of one, now. | **changes** | **localhost only** without a key |
| GET | `/api/workflows/runs` | List workflow runs, newest first, with their active steps and time estimates. | reads | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}` | Get one workflow run, with the gates waiting in it. | reads | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/cancel` | Cancel a workflow run. | **changes** | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/dismiss` | Dismiss an ended workflow run, or undo the dismissal. | **changes** | **localhost only** |
| POST | `/api/workflows/runs/{id}/gate/approve` | Approve the gate a workflow run is waiting at. | **changes** | **localhost only** |
| GET | `/api/workflows/runs/{id}/gate/plan` | Read the plan that a run's waiting gate asks to review. | reads | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/gate/reject` | Reject the gate a workflow run is waiting at. | **changes** | **localhost only** |
| POST | `/api/workflows/runs/{id}/pause` | Pause a workflow run at its next step. | **changes** | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/resume` | Resume a failed or stopped workflow run, or restart it. | **changes** | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}/steps` | List a workflow run's steps, with their attempt numbers. | reads | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}/steps/{step_name}/log` | Read the log of a workflow run's step. | reads | anyone who can reach the server |
| GET | `/api/worktrees/{id}` | Get one worktree. | reads | anyone who can reach the server |
| POST | `/api/worktrees/{id}/agent/feedback/{feedback_id}/respond` | Answer an agent's pending question, which resumes the agent. | **changes** | anyone who can reach the server |
| GET | `/health` | Check that the server is up, and which build it is. | reads | anyone who can reach the server |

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

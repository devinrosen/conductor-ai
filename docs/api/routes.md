# API routes

<!-- Generated from the route code: don't edit. Run `cargo run --bin gen-api-docs` instead. -->

The routes of `conductor server run`. Parameters, bodies and errors are in [openapi.json](openapi.json). Both files are generated with `cargo run --bin gen-api-docs`.

- **No login:** anyone who can reach the server's port can call the API. By default the server listens on 127.0.0.1 only.
- **Localhost only:** the route refuses a request whose connection comes from another machine. A proxy on the same machine, such as `tailscale serve`, connects from localhost, so the requests it forwards are accepted.

| Method | Path | What it does | Effect | Who may call it |
|---|---|---|---|---|
| GET | `/api/agent/runs` | List the newest agent runs of all repos, up to 500. | reads | anyone who can reach the server |
| GET | `/api/agent/runs/{id}` | Get one agent run. | reads | anyone who can reach the server |
| GET | `/api/agent/runs/{id}/feedback` | List the questions an agent run has asked, with their answers. | reads | anyone who can reach the server |
| GET | `/api/agent/runs/{id}/timeline` | Show where an agent run's time goes. | reads | anyone who can reach the server |
| GET | `/api/events` | Stream live events, as server-sent events. | reads | anyone who can reach the server |
| GET | `/api/needs-you` | List what a person is asked to answer, oldest first. | reads | anyone who can reach the server |
| DELETE | `/api/pool-assignments` | Remove a live assignment, so that the config's or the built-in one counts again. | **changes** | **localhost only** |
| GET | `/api/pool-assignments` | List which workflows take their places in which pool. | reads | anyone who can reach the server |
| PUT | `/api/pool-assignments` | Choose the pool in which a workflow's runs take their places. | **changes** | **localhost only** |
| GET | `/api/pools` | Every pool in use, and every configured key and pattern | reads | anyone who can reach the server |
| GET | `/api/pools/{pool}` | One pool or pattern | reads | anyone who can reach the server |
| DELETE | `/api/pools/{pool}/capacity` | Clear the size set on a pool or pattern, so its default applies again | **changes** | **localhost only** |
| PUT | `/api/pools/{pool}/capacity` | Set the size of a pool or pattern, for good or until a time | **changes** | **localhost only** |
| GET | `/api/queue` | The runner, and the queue's items with what each waits for | reads | anyone who can reach the server |
| POST | `/api/queue/pause` | Pause the milestone queue without stopping its runner. | **changes** | **localhost only** |
| GET | `/api/queue/report` | Show how long a milestone took and where the time went. | reads | anyone who can reach the server |
| POST | `/api/queue/resume` | End the milestone queue's pause: the runner's next poll starts the next item. | **changes** | **localhost only** |
| GET | `/api/queue/{item_id}` | One queue item, open or done, with what it waits for | reads | anyone who can reach the server |
| POST | `/api/queue/{item_id}/move` | Move a milestone queue item before or after another, first or last, and renumber the queue. | **changes** | **localhost only** |
| POST | `/api/queue/{item_id}/retry` | Retry a failed item of the milestone queue, or close one its run found already fixed. | **changes** | **localhost only** |
| GET | `/api/repos` | List the registered repos. | reads | anyone who can reach the server |
| POST | `/api/repos/{id}/sessions` | Open, resume or find the Claude session of a repo's main checkout or one of its worktrees. | **changes** | **localhost only** |
| GET | `/api/repos/{id}/worktrees` | List a repo's worktrees, without the merged and abandoned ones unless asked for. | reads | anyone who can reach the server |
| GET | `/api/sessions/{handle}` | Get a session's Remote Control link, and whether the session is still running. | reads | **localhost only** |
| GET | `/api/workflows/runs` | List workflow runs, newest first, with their active steps and time estimates. | reads | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}` | Get one workflow run, with the gates waiting in it. | reads | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/cancel` | Cancel a workflow run. | **changes** | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/dismiss` | Dismiss an ended workflow run, or undo the dismissal. | **changes** | **localhost only** |
| POST | `/api/workflows/runs/{id}/gate/approve` | Approve the gate a workflow run is waiting at. | **changes** | **localhost only** |
| GET | `/api/workflows/runs/{id}/gate/plan` | Read the plan that a run's waiting gate asks to review. | reads | anyone who can reach the server |
| POST | `/api/workflows/runs/{id}/gate/reject` | Reject the gate a workflow run is waiting at. | **changes** | **localhost only** |
| POST | `/api/workflows/runs/{id}/resume` | Resume a failed or stopped workflow run, or restart it. | **changes** | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}/steps` | List a workflow run's steps, with their attempt numbers. | reads | anyone who can reach the server |
| GET | `/api/workflows/runs/{id}/steps/{step_name}/log` | Read the log of a workflow run's step. | reads | anyone who can reach the server |
| GET | `/api/worktrees/{id}` | Get one worktree. | reads | anyone who can reach the server |
| POST | `/api/worktrees/{id}/agent/feedback/{feedback_id}/respond` | Answer an agent's pending question, which resumes the agent. | **changes** | anyone who can reach the server |
| GET | `/health` | Check that the server is up, and which build it is. | reads | anyone who can reach the server |

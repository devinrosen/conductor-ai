# Getting Started with the Conductor API Server

This guide covers running `conductor-web`, the API server behind the [iPhone app](https://github.com/devinrosen/conductor-mobile-ios). It serves the `/api` routes and live events (`/api/events`), and runs background jobs such as gate and feedback alerts. It has no web pages: any path outside its routes returns a 404.

## Prerequisites

- Everything listed in [Getting Started with the CLI](getting-started-cli.md)

## Build & Run

```bash
# From a checkout
cargo run --bin conductor-web

# Or install it into ~/.cargo/bin and run it from anywhere
./install-web.sh
conductor-web
```

The server starts at **http://localhost:3000**. Check it with `curl http://localhost:3000/health`. The API reference is at http://localhost:3000/api/docs, and the OpenAPI document at `/api/openapi.json`.

## Routes

The server has only the routes for the iPhone app, plus `/health` and the API reference:

| Method | Path |
|---|---|
| GET | `/api/events` (live events, as server-sent events) |
| GET | `/api/repos` |
| GET | `/api/repos/{id}/worktrees` |
| GET | `/api/worktrees/{id}` |
| POST | `/api/repos/{id}/sessions` (same machine only) |
| GET | `/api/sessions/{handle}` (same machine only) |
| GET | `/api/queue` |
| GET | `/api/workflows/runs` |
| GET | `/api/workflows/runs/{id}` |
| GET | `/api/workflows/runs/{id}/steps` |
| GET | `/api/workflows/runs/{id}/steps/{step_name}/log` |
| POST | `/api/workflows/runs/{id}/cancel` |
| POST | `/api/workflows/runs/{id}/resume` |
| GET | `/api/workflows/runs/{id}/gate/plan` |
| POST | `/api/workflows/runs/{id}/gate/approve` |
| POST | `/api/workflows/runs/{id}/gate/reject` |
| GET | `/api/agent/runs` |
| GET | `/api/agent/runs/{id}` |
| GET | `/api/agent/runs/{id}/feedback` |
| POST | `/api/worktrees/{id}/agent/feedback/{feedback_id}/respond` |

For anything else, such as registering repos, creating worktrees, syncing tickets or starting runs, use the CLI, the TUI or the MCP server.

### Filtering the run list

`GET /api/workflows/runs` takes two optional filters. Both combine with `status`, `repo`, `worktree` and `include_inactive`, and apply before `limit` and `offset`.

- **`top_level_only=true`** leaves out child runs, those with a parent run.
- **`ticket=<text>`** finds runs by ticket, whether the ticket is linked to the run or to its worktree:
  - Digits, with an optional `#` (`41`, or `%2341` in a URL), match a whole number: the ticket's number, the number of a Jira key, or a number in the title. `41` doesn't find 410.
  - Other text (`MOB-327`, `web api`) matches any part of the key or title. It ignores case for the letters A to Z only.
  - Blank text doesn't filter.

By default, active runs on merged and abandoned worktrees are hidden, also from a ticket search. Add `include_inactive=true` to find them.

When a filter is applied, the response has an `X-Conductor-Filters` header that names it: `top_level_only`, `ticket`, or `top_level_only, ticket`. An older server ignores both parameters and sends no header, so a client that asked for a filter and gets no header has an unfiltered list.

### The milestone queue

`GET /api/queue` returns the [milestone queue](../queue.md): `runner` and `items`, with the fields of `conductor queue status --json`. It is read-only and takes no parameters. An empty queue and a stopped runner are normal answers (200).

It differs from `conductor queue status --json` in three ways:

- **Finished items are left out.** It has no `merged` or `cancelled` items.
- **It never asks GitHub.** It reads the database, so it is quick and can be called often. `waiting_on[].reason` is therefore always `not_merged`, never `lookup_failed: …`, and a blocker that only GitHub knows is done can still be listed.
- **Readiness can be out of date.** It is what the queue runner, `conductor queue status` or the MCP tool last stored. A running runner normally refreshes it about once a minute, but not while its slots are full or an admission hold is on. With the runner stopped, the next `conductor queue status` or `conductor queue run` corrects it.

When an item or the runner's state changes, `/api/events` sends `queue_changed` within a few seconds. It has no details (`{"event":"queue_changed","data":{}}`): fetch `/api/queue` again. The runner's heartbeat alone doesn't send it. Events aren't replayed, so also fetch after connecting and after a `lagged` event.

## Upgrading to 0.30.0

- **Install iPhone app 1.1.0 or later first.** Older builds call routes that conductor 0.30.0 removed.
- **Browser push is gone.** A `[web.push]` section in `~/.conductor/config.toml` is ignored; you can delete it. For alerts, use [notification hooks](../notification-hooks.md).

## Custom Bind Address

By default, the server binds to `127.0.0.1:3000` (localhost only). You can override the host and port with environment variables:

| Variable | Default | Description |
|---|---|---|
| `CONDUCTOR_HOST` | `127.0.0.1` | IP address to bind to |
| `CONDUCTOR_PORT` | `3000` | Port to listen on |

To allow access from other devices on your network (e.g. over Tailscale):

```bash
CONDUCTOR_HOST=0.0.0.0 cargo run --bin conductor-web
```

To change the port:

```bash
CONDUCTOR_PORT=8080 cargo run --bin conductor-web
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

To stop serving:

```bash
tailscale serve --bg 3000 off
```

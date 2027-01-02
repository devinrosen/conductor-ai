# Named keys with roles for the API server

Design for [#4528](https://github.com/devinrosen/conductor-ai/issues/4528). Status: agreed with the owner on 2026-12-26 ([decisions](#decisions)). It describes the server of `release/0.47.0`.

Today the API server knows one optional token, and whoever gets through counts as a person. This design gives each caller a key of its own, with a name and one of two roles:

- **`person`** may call every route. The owner's phone and Mac app get one each.
- **`machine`** may only read. Another computer, a script or an agent gets one.

Once a server has a key, every route but `/health` needs one, also from localhost. A key can be revoked without signing out the others, and a change is recorded with the name of the key that made it.

## What keys can and can't protect

**They protect one machine from another.** An agent on machine A can't change anything on machine B unless it finds a `person` key for B.

**They don't protect a machine from an agent that runs on it, under the owner's account.** Such an agent has the CLI, which works on the database without the server, and it can write to the database file itself. The CLI tells an agent by `CLAUDECODE=1`, which a command can unset. That check stops mistakes, not intent. No key for the server changes this, because the agent doesn't need the server.

So this design has two aims: a real limit between machines, and no key lying around on the same machine for an agent to use by mistake. A limit that also holds against intent on the same machine needs another operating system account or a sandbox for agents. That is separate work.

## Today

| | What happens |
|---|---|
| No token | Anyone who can reach the server can read everything, and cancel, pause or resume a run or answer an agent's question. Other changes are for localhost only |
| With a token | Every route but `/health` needs it. Gates, dismissing a run, pools and the timings are for localhost as well |
| Behind `tailscale serve` or another proxy on the same machine | The proxy connects from localhost, so "localhost only" keeps nobody out |
| Taking back access | Only by a new token, which signs out every device |
| Who did it | `person`, for every change over the API |
| Where the token is | In clear text in `~/.conductor/server-token`, which every program of the account can read, or in `CONDUCTOR_SERVER_TOKEN` |

## The design

### Keys

A key is `cdk_` followed by 32 random bytes in hex. The prefix lets secret scanners find one that was committed by mistake.

```bash
conductor server key create "iPhone"                   # role person, the default; printed once
conductor server key create "Build PC" --role machine
conductor server key list [--json]                     # id, name, role, created, last used, revoked
conductor server key revoke "iPhone"
```

- **Names** are unique among the keys in use, so a record names one device. A revoked key's name can be used again.
- **The first key must be a `person` key.** Creating it closes the server to callers without one, and a `machine` key alone would lock the owner's apps out.
- **`create` and `revoke` are a person's commands.** In an agent's shell (`CLAUDECODE=1`) they are refused with exit 74, like `queue watch-mode`. There is no MCP tool and no route for them, so a stolen key can't make another one.
- **A new `person` key sends a notification** through the notification hooks. This is what tells the owner if an agent got around the refusal.
- **Keys don't expire.** `list` shows when each was last used, written at most once an hour.

### Storage

A new table, `server_keys`: `id`, `name`, `role`, `digest` (SHA-256, unique), `created_at`, `last_used_at`, `revoked_at`. **This needs a migration.** A revoked key keeps its row, so old records can still name it.

The server looks up the digest on each request, one read through an index. So a new or revoked key counts at once, without a restart. If the read fails, the request is refused.

| Option | Why not |
|---|---|
| A file of digests beside the config | No migration, but the server and the CLI would both write it and need a lock. The database already has that |
| `[server.keys]` in `config.toml` | `save_config` writes the whole file again, and `last_used_at` doesn't belong in a config |
| Signed tokens that need no storage | Revoking one needs a stored list anyway |

### Roles

One rule decides, in one place in front of every route: **a `machine` key may `GET`, and everything else needs a `person` key.** A new route that changes something is closed to machines without anyone having to remember it.

| Answer | When |
|---|---|
| 401, empty, as today | No key, an unknown key or a revoked key |
| 403 with the code `role_not_allowed` | A `machine` key on a route that needs `person` |

**"Localhost only" goes away on a server with keys.** Behind a proxy it never said who called, and the key does. The checks of the host name and the page's origin stay as they are.

**`GET /api/caller`** is new and answers the key's `id`, `name` and `role`, so an app can hide the buttons its key can't use. On a server without keys it answers `"kind": "open_server"`. The payloads are in [#4533](https://github.com/devinrosen/conductor-ai/issues/4533) and [#4535](https://github.com/devinrosen/conductor-ai/issues/4535).

**No `agent` role for now.** An agent on the same machine has the CLI and the MCP server, which hold it to the watch mode. An agent on another machine should only read, which is `machine`. If agents ever have to act over the API, the role can be added without changing existing keys. It would then be limited like the CLI (`Caller::agent`).

### Live updates

A `machine` key gets all of `/api/events`. The events hold IDs, states, a step's progress and a line on what an agent is doing, all of which it can also read. Filtering would add code and hide nothing.

The server closes a stream within a minute after its key was revoked.

### Records

- **`queue_actions`** gets the columns `key_id` and `key_name`, in the same migration. `actor` stays `person` or `agent`. `key_name` is a copy, so the record still reads well later.
- **Every change over the API gets a row.** Today only gate answers, approvals, retries, fixing marks and rechecks do. Pausing, moving, removing, cancelling, pool sizes and the watch mode are added.
- **A gate's step** has `gate_approved_by`, today the server's `$USER`. It stays that, and the key's id and name go beside it in `gate_approved_key` ([#4536](https://github.com/devinrosen/conductor-ai/issues/4536)). Text for a person shows both: `sam (iPhone)`.

### The owner's CLI

It needs no key. It works on the database directly, and so do the TUI and the MCP server. A key for it would have to be stored where an agent can read it, and would stop nobody who can open the database.

### Keeping a `person` key from an agent

| Where a key could be | Can an agent on that machine get it? | Design |
|---|---|---|
| The server's machine | Only a digest is stored | Nothing to find |
| The Mac app's Keychain | macOS asks the owner before another program may read it. The owner can say yes by mistake, or have chosen "Always Allow" | Used, as today |
| The iPhone's Keychain | No | Used, as today |
| A file or an environment variable | Yes | Only `machine` keys belong there |
| The terminal and its history when a key is made | `create` prints it once. An agent that reads the terminal's output sees it | Make keys in your own terminal, not in an agent's session |

The Mac app uses the login Keychain, not the data protection Keychain, which would keep other programs out without asking. Moving it there needs an entitlement in the app. It is worth doing later, but isn't needed first.

### Proxies

**`tailscale serve`** adds `Tailscale-User-Login`, `Tailscale-User-Name` and `Tailscale-User-Profile-Pic`, and removes copies that a caller sent itself. It adds none for [tagged devices or Funnel traffic](https://tailscale.com/docs/features/tailscale-serve).

The design doesn't use them:

- They name a Tailscale user, not a device. All of an owner's machines are the same user, so the headers can't tell a phone from a build machine or an agent.
- Any program on the server's machine can connect to the port directly and send the headers itself.

Other proxies, such as Caddy, pass on whatever they are set up to, so nothing can be assumed. **A proxy never counts as proof of who is calling.** Tailscale's access rules are still useful in front of the server, to limit which devices reach it at all.

A server with keys still refuses to start on plain HTTP away from localhost, unless `--allow-plain-http` is given, as with the token.

### runkon

**Nothing has to change there.** runkon's `Authorizer` gets the request's extensions and returns an `Actor` with a name. Conductor's check runs first and puts the caller in the extensions, and the authorizer passes the key's name on instead of today's `web`. Keys, roles, storage and commands are conductor's. If a second host of `runkon-http` needs named keys, they can move there then.

## Which role may call which route

Every route of `docs/api/routes.md` in `release/0.47.0`, once. The generated table gets a role column instead of "from where".

| Route | Methods | `machine` | `person` |
|---|---|---|---|
| `/health` | GET | without a key | without a key |
| `/api/agent/runs` | GET | yes | yes |
| `/api/agent/runs/{id}` | GET | yes | yes |
| `/api/agent/runs/{id}/feedback` | GET | yes | yes |
| `/api/agent/runs/{id}/timeline` | GET | yes | yes |
| `/api/debug/timings` | GET | yes | yes |
| `/api/events` | GET | yes | yes |
| `/api/idle` | GET | yes | yes |
| `/api/milestones` | GET | yes | yes |
| `/api/milestones/ticket` | GET | yes | yes |
| `/api/needs-you` | GET | yes | yes |
| `/api/pool-assignments` | GET | yes | yes |
| `/api/pool-assignments` | PUT, DELETE | no | yes |
| `/api/pools` | GET | yes | yes |
| `/api/pools/{pool}` | GET | yes | yes |
| `/api/pools/{pool}/capacity` | PUT, DELETE | no | yes |
| `/api/queue` | GET | yes | yes |
| `/api/queue` | POST | no | yes |
| `/api/queue/milestone-report` | GET | yes | yes |
| `/api/queue/move` | POST | no | yes |
| `/api/queue/pause` | PUT, DELETE | no | yes |
| `/api/queue/recap` | GET | yes | yes |
| `/api/queue/remove` | POST | no | yes |
| `/api/queue/report` | GET | yes | yes |
| `/api/queue/runner/cancel-stop` | POST | no | yes |
| `/api/queue/runner/drop-holds` | POST | no | yes |
| `/api/queue/runner/stop` | POST | no | yes |
| `/api/queue/trends` | GET | yes | yes |
| `/api/queue/watch-mode` | PUT | no | yes |
| `/api/queue/{item_id}` | GET | yes | yes |
| `/api/queue/{item_id}/after` | POST, DELETE | no | yes |
| `/api/queue/{item_id}/close-as-fixed` | POST | no | yes |
| `/api/queue/{item_id}/fix-from-note` | POST | no | yes |
| `/api/queue/{item_id}/fixing` | POST, DELETE | no | yes |
| `/api/queue/{item_id}/recheck` | POST | no | yes |
| `/api/queue/{item_id}/retry` | POST | no | yes |
| `/api/repos` | GET | yes | yes |
| `/api/repos/{id}/worktrees` | GET | yes | yes |
| `/api/tickets/sync` | POST | no | yes |
| `/api/workflows/runs` | GET | yes | yes |
| `/api/workflows/runs/{id}` | GET | yes | yes |
| `/api/workflows/runs/{id}/cancel` | POST | no | yes |
| `/api/workflows/runs/{id}/dismiss` | POST | no | yes |
| `/api/workflows/runs/{id}/gate/approve` | POST | no | yes |
| `/api/workflows/runs/{id}/gate/plan` | GET | yes | yes |
| `/api/workflows/runs/{id}/gate/reject` | POST | no | yes |
| `/api/workflows/runs/{id}/pause` | POST | no | yes |
| `/api/workflows/runs/{id}/resume` | POST | no | yes |
| `/api/workflows/runs/{id}/steps` | GET | yes | yes |
| `/api/workflows/runs/{id}/steps/{step_name}/log` | GET | yes | yes |
| `/api/worktrees/{id}` | GET | yes | yes |
| `/api/worktrees/{id}/agent/feedback/{feedback_id}/respond` | POST | no | yes |

Not in the generated table: `/api/docs` and `/api/openapi.json` need a key of either role, as they need the token today. `GET /api/caller` is for both.

## What is still possible afterwards

On a server without a key (one that never had one, and no old token) nobody can change anything over the API, also from its own machine, and only its own machine can read: a loopback peer, a `localhost` or loopback `Host`, and no `Forwarded`, `X-Forwarded-For` or `X-Forwarded-Host` header. Anyone else, a proxy on the same machine included, gets a 401 with the code `server_has_no_key`. `/health` answers everyone.

| Server | Caller | Read | Change |
|---|---|---|---|
| without a key | its own machine | 200 | 401 `server_has_no_key` |
| without a key | elsewhere, or through a proxy | 401 `server_has_no_key` | 401 `server_has_no_key` |
| with keys | no key, unknown or revoked | 401, empty | 401, empty |
| with keys | a `machine` key | 200 | 403 `role_not_allowed` |

On a server with keys:

| Who | Can | Can't |
|---|---|---|
| Another device on the network, without a key | Read `/health`: that the server is up, and its version | Read or change anything else |
| An agent on another machine with a `machine` key | Read everything, step logs and ticket texts of private repos included | Change anything |
| An agent on the server's own machine | Everything, through the CLI with `CLAUDECODE` unset or by writing to the database. It could also add a key that way, without the notification | Find a `person` key on disk |
| An agent on a Mac with the app | Ask for the app's key, which makes macOS ask the owner. Control the app itself, if the owner gave it that permission | Read the key without the owner noticing |
| Someone with a stolen `person` key who can reach the server | Everything the API offers, until it is revoked | Make or revoke keys, or run commands |
| Someone with a stolen `machine` key who can reach the server | Read everything until it is revoked | Change anything |
| A web page in the owner's browser | Nothing: it has no key, and the origin check stays | |

"Everything the API offers" includes resuming a run and answering an agent's question. A stolen `person` key can therefore steer an agent, which does run commands.

## Moving from the single token

**A server with a token:**

1. The owner upgrades. When the server starts, it stores the token's digest as a `person` key named `server-token`. This works for the file and for `CONDUCTOR_SERVER_TOKEN`.
2. Every app goes on working with what it has. An app sends a key exactly as it sent the token, so **an app that isn't updated keeps working, with old tokens and new keys.**
3. The owner makes a key for each device and pastes it into the app's Token field.
4. `conductor server key list` shows when `server-token` was last used. Once nothing uses it, the owner revokes it, which also deletes the file. A revoked digest is never stored again, so a variable that is still set doesn't bring it back.
5. `conductor server token` went on printing the file for one minor release, with a note that named `server key create`. It is removed since part 7 (#4538): with or without `--rotate` it fails with exit 27 and names `conductor server key create <name>`. An adopted `server-token` key goes on working until it is revoked.

**A server without a token:**

1. After the upgrade everything works as before. The server logs a warning at each start, and `conductor server status` shows it too, with the command that makes the first key.
2. The first key closes the server. From then on an app without a key gets a 401, which the apps already show as a refused token. `create` says this and asks before it goes on (`--yes` skips the question).
3. **One minor release later, a server without a key refuses every change,** also from localhost. Reads from its own machine still work without a key until the first one is made, so a new user can try the server. Done in part 7 (#4538): see [What is still possible afterwards](#what-is-still-possible-afterwards). `scripts/release/finish.sh` warns when the machine's server has no key.

## Implementation tickets

| # | Ticket | Needs | Migration | App | runkon |
|---|---|---|---|---|---|
| 1 | The table, the two columns of `queue_actions`, and `server key create`, `list` and `revoke` | | yes | no | no |
| 2 | The server checks keys instead of the token, and takes the old token over as `server-token` | 1 | no | no | no |
| 3 | Roles: the one rule, 403, `GET /api/caller`, no "localhost only" with keys, and the role column in the generated docs | 2 | no | no | no |
| 4 | Every change over the API is recorded with the key's name, and a gate shows it | 3 | no | no | no |
| 5 | A notification for a new `person` key, and streams that close after a revoke | 2 | no | no | no |
| 6 | Apps: say "key" instead of "token", explain a 403, and hide what a `machine` key can't do | 3 | no | yes | no |
| 7 | One minor release later: no changes without a key, and `server token` is removed (done, #4538) | 3, 6 | no | no | no |

Tickets 1 to 5 belong in one minor release, since ticket 1 has the migration. Each updates the user guide for its part. Changing watch modes over the API ([#4479](https://github.com/devinrosen/conductor-ai/issues/4479)) can start after ticket 3.

## Decisions

The owner picked these on 2026-12-26. The text above follows them.

1. **Reading needs a key too, once a server has keys.** Step logs and ticket texts can be about private repos. Not chosen: only changes need one, so any device on the network goes on reading.
2. **A `machine` key may read everything,** step logs and ticket texts included, so that one rule covers every route. Not chosen: leaving out logs and texts. A stolen key would show less, but every new route would have to be checked against a list of exceptions.
3. **A server that never gets a key works as today for one minor release, then refuses changes.** Not chosen: leaving it open for good, with a warning.
4. **A new `person` key is refused in an agent's shell and sends a notification.** Not chosen: a Touch ID prompt. It works only on a Mac and not over SSH, and an agent could still write to the database.
5. **No `agent` role until something needs it.**

## Not tested

- That macOS asks before another program reads the Mac app's key. This is how the login Keychain is documented to work.
- What `tailscale serve` sends. The text follows its documentation. The design depends on neither.

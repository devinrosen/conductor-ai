# Reading another machine's queue

Each machine runs its own conductor, with its own queue. This guide connects two of them, so that the commands and the MCP tools on one can read the queue of the other, in either direction. Nothing can be changed on the other machine this way: no option or tool does it, and the key only reads.

The examples have a `laptop` and a `studio`.

## Before you start

The machine that is read needs a running API server with HTTPS in front of it:

```bash
conductor server install
tailscale serve --bg 3000
```

See [Run it as a service](getting-started-web.md#run-it-as-a-service) and [Remote Access via Tailscale](getting-started-web.md#remote-access-via-tailscale). `tailscale serve status` prints its address, such as `https://studio.example.ts.net`.

- **HTTPS is needed**, except for an address of the same machine (`localhost`, `127.0.0.1`).
- **The certificate has to come from a public authority**, as those of `tailscale serve` do. One from a private authority, such as Caddy's own, isn't trusted, also when the system trusts it.

## Let the laptop read the studio

1. **On the studio, make a key for the laptop.** A server that never had a key needs a `person` key first, for your phone for example. Once it has a key, every caller needs one:

   ```bash
   conductor server key create iPhone                  # only when there is no key yet
   conductor server key create laptop --role machine   # prints the key once
   ```

2. **On the laptop, connect to the studio.** Paste the key when it asks:

   ```console
   $ conductor server remote add studio https://studio.example.ts.net
   Key (not shown):
   Added studio: conductor 0.55.0, key "laptop", which may only read.
   ```

   There is no option for the key, so it doesn't end up in the shell's history. From a password manager, pipe it in: the command reads one line from stdin when that isn't a terminal.

`add` asks the server whose key it is and stores only a `machine` key, which [may only read](getting-started-web.md#roles). A `person` key is refused.

## Let the studio read the laptop

The same the other way round: the laptop needs the server and `tailscale serve`, and a key of its own for the studio.

```bash
# On the laptop
conductor server key create iPhone                  # only when there is no key yet
conductor server key create studio --role machine

# On the studio
conductor server remote add laptop https://laptop.example.ts.net
```

The two directions don't depend on each other. Each machine holds only the key the other made for it.

## Read it

```bash
conductor queue status --server studio
conductor queue status --server studio --brief --repo my-app
conductor needs-you --server studio --json
```

The output has the same form as without `--server`, and `From studio (conductor 0.55.0)` goes to stderr.

- **Finished items aren't sent,** so `--all` is refused with `--server`.
- **`--repo` and `--base`** pick from what the server sent. The repo needn't be registered here, and one the other machine doesn't have gives an empty list.
- **Left out** are the device suites (`branch_suites`) and what an agent may do there (`agent_may`, `agent_handling`).
- **The MCP tools** `conductor_queue_status` and `conductor_needs_you` take the name as `server`. An agent can read a connected server, but only a person connects one: `remote add` and `remote remove` exit 74 in an agent's shell.

To answer something, do it on the other machine or in the app.

## When it doesn't work

| Exit | MCP error starts with | What it means |
|---|---|---|
| 36 | `remote_unavailable` | The server didn't answer within 10 seconds, or what answered isn't a conductor server. Look whether the machine is on, and at `conductor server status` there |
| 37 | `remote_key_refused` | The server refused the key, for example because it was revoked. [Replace it](#replace-or-revoke-a-key) |
| 27 | | A name that isn't connected, `--all` with `--server`, or an address or a key that `add` doesn't accept |
| 74 | | `add` or `remove` in an agent's shell |

Nothing is kept of an earlier answer, so a failed read never shows an old queue. A redirect isn't followed: give `add` the final address.

## Replace or revoke a key

To replace a key, make a new one on the studio and give it to the laptop:

```bash
# On the studio
conductor server key revoke laptop
conductor server key create laptop --role machine

# On the laptop
conductor server remote add studio https://studio.example.ts.net --replace
```

To disconnect, forget the server on the laptop and revoke the key on the studio, where it works until then:

```console
$ conductor server remote remove studio
Removed studio. Its key "laptop" still works: revoke it on that server with `conductor server key revoke laptop`.
```

## Where the keys are kept

`conductor server remote list` shows the servers, their addresses and the names of their keys. The keys themselves are in `~/.conductor/server-remotes.json`, which only you can read (mode 0600). Conductor refuses the file when others can read it, and prints the `chmod` that repairs it. Don't copy the file to another machine: make a key for each.

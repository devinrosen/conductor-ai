# conductor server

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
The API server behind the iPhone app: run it, install it as a service, or print its token

Usage: conductor server <COMMAND>

Commands:
  run        Serve the API in the foreground, on 127.0.0.1:3000 by default
  install    Run the server as a launchd user agent: now, at every login, and again when it exits (macOS)
  uninstall  Stop the launchd agent and remove it. The log and the token stay
  status     Show whether the launchd agent is installed and running, its address, build and log
  restart    Restart the launchd agent, and wait up to 30 seconds until the new server answers /health. When it doesn't, this fails with the end of its log
  token      Print the server's API token, creating it (~/.conductor/server-token, mode 0600) on first use. The server requires it as a bearer token on every route but /health
  key        Make, list and revoke the server's named keys: one for each device or machine
  remote     Connect to other conductor servers, to read their queues from this machine
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor server run

```text
Serve the API in the foreground, on 127.0.0.1:3000 by default

The server answers only under host names it knows. At the start it adds this machine's Tailscale names, from `tailscale status --json`. When a request over Tailscale gets a 403 with the code foreign_host, look for "No Tailscale host names" in the log of the start, or list the name in `[server] hosts` in config.toml.

Every 30 seconds the server looks whether its database file is still the one it opened. When the file is deleted, or another file replaced it, at two looks in a row, it logs why and exits at once with code 77: open requests and event streams are cut off. Start it again with `conductor server run`; launchd starts an installed server again by itself.

Usage: conductor server run [OPTIONS]

Options:
      --host <IP>
          IP address to bind. Wins over CONDUCTOR_HOST [default: 127.0.0.1]

      --port <PORT>
          Port to listen on. Wins over CONDUCTOR_PORT [default: 3000]

      --allow-plain-http
          Start with a server token or key on a non-loopback address without a TLS terminator

  -h, --help
          Print help (see a summary with '-h')
```

## conductor server install

```text
Run the server as a launchd user agent: now, at every login, and again when it exits (macOS)

Writes ~/Library/LaunchAgents/com.devinrosen.conductor-server.plist, starts the agent and waits until it answers /health. It replaces an agent with that name, also one set up by hand, and refuses while another conductor server runs.

The agent stores the options, a PATH, and CONDUCTOR_HOME when it is set, but no other variable. When it replaces an agent that has others, it names them and says how to set one again. Installing again without the address options goes back to their defaults. The server's token stays in its file (`conductor server token`).

The PATH is that of the replaced agent, or a list of standard folders for a new one. A folder of your own PATH is added only when gh, git, claude or tmux is found nowhere else.

The agent runs only while you are logged in on the Mac.

Usage: conductor server install [OPTIONS]

Options:
      --host <IP>
          IP address to bind [default: 127.0.0.1]

      --port <PORT>
          Port to listen on [default: 3000]

      --allow-plain-http
          Start with a server token or key on a non-loopback address without a TLS terminator

      --path <PATH>
          Store exactly this PATH, instead of the replaced agent's or the standard folders

  -h, --help
          Print help (see a summary with '-h')
```

## conductor server uninstall

```text
Stop the launchd agent and remove it. The log and the token stay

Usage: conductor server uninstall

Options:
  -h, --help
          Print help
```

## conductor server status

```text
Show whether the launchd agent is installed and running, its address, build and log

Usage: conductor server status [OPTIONS]

Options:
      --json
          Print the status as JSON

  -h, --help
          Print help
```

## conductor server restart

```text
Restart the launchd agent, and wait up to 30 seconds until the new server answers /health. When it doesn't, this fails with the end of its log

Usage: conductor server restart

Options:
  -h, --help
          Print help
```

## conductor server token

```text
Print the server's API token, creating it (~/.conductor/server-token, mode 0600) on first use. The server requires it as a bearer token on every route but /health

Usage: conductor server token [OPTIONS]

Options:
      --rotate
          Replace the token with a new one. Restart the server to use it

  -h, --help
          Print help
```

## conductor server key

```text
Make, list and revoke the server's named keys: one for each device or machine

A `person` key may do everything, a `machine` key only read. Only a key's SHA-256 digest is stored. Once the server has had a key, every route but /health needs one in use; the server stores its token as the key `server-token` when it starts.

Usage: conductor server key <COMMAND>

Commands:
  create  Make a key and print it once
  list    List every key, the revoked ones too, with its id, name, role and times
  revoke  Revoke the key in use with this name
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor server key create

```text
Make a key and print it once

The key alone goes to stdout, so `conductor server key create iPhone | pbcopy` keeps it off the screen; the words go to stderr. It isn't shown again. A name is unique among the keys in use, and the first key in use must be a person key. Refused in an agent's shell (CLAUDECODE=1), with exit 74.

The first key closes the server to every caller without one, so it asks first, on stderr, unless a server token is set up already. Without a terminal it makes no key and exits 1 unless `--yes` is given.

A person key sends `server_key.created` to the notification hooks, a machine key none. The command waits for those hooks after printing the key; a failing one doesn't fail it.

Usage: conductor server key create [OPTIONS] <NAME>

Arguments:
  <NAME>
          The key's name, for the device or machine it is for

Options:
      --role <ROLE>
          What the key may do: person (everything) or machine (only read)

          [default: person]

      --yes
          Make the first key without asking

  -h, --help
          Print help (see a summary with '-h')
```

## conductor server key list

```text
List every key, the revoked ones too, with its id, name, role and times

Never shows a key or a digest. Two keys that had the same name are told apart by their id. A last use is written at most once an hour, so it can be an hour old.

Usage: conductor server key list [OPTIONS]

Options:
      --json
          Print `{ "keys": [...] }`; `last_used_at` is null for a key never used, `revoked_at` null for a key in use

  -h, --help
          Print help (see a summary with '-h')
```

## conductor server key revoke

```text
Revoke the key in use with this name

The row stays, with the time it was revoked, and its name can be used for a new key. Revoking `server-token`, the key the server made of the old server token, deletes the token file too. Refused in an agent's shell (CLAUDECODE=1), with exit 74.

Usage: conductor server key revoke <NAME>

Arguments:
  <NAME>
          The name of the key in use

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor server remote

```text
Connect to other conductor servers, to read their queues from this machine

`queue status` and `needs-you` with `--server <name>` then ask that server, and so do the MCP tools `conductor_queue_status` and `conductor_needs_you`. Nothing can be changed there.

The servers and their keys are kept in ~/.conductor/server-remotes.json, mode 0600.

Usage: conductor server remote <COMMAND>

Commands:
  add     Connect to another conductor server with a machine key of it, which may only read
  list    List the connected servers with their addresses and the names of their keys, never the keys. It asks none of them
  remove  Forget a server and its key
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor server remote add

```text
Connect to another conductor server with a machine key of it, which may only read

Make the key on the other machine with `conductor server key create <name> --role machine`. This command asks for it without showing it, or reads one line from stdin when that isn't a terminal. There is no option for it, so it doesn't end up in the shell's history.

It asks the server whose key it is before it stores anything, and refuses a person key. The key is sent only to this address; a redirect isn't followed.

Exits 27 for a name, address or key it doesn't accept, 36 when the server doesn't answer, 37 when it refuses the key, and 74 in an agent's shell (CLAUDECODE=1). It then stores nothing.

Usage: conductor server remote add [OPTIONS] <NAME> <URL>

Arguments:
  <NAME>
          The name to give it here: letters, digits, `-`, `_` and `.`

  <URL>
          Its address, such as https://studio.example.ts.net. Plain http only for this machine itself (localhost, 127.0.0.1)

Options:
      --replace
          Overwrite the server of this name. The key is asked for again

  -h, --help
          Print help (see a summary with '-h')
```

## conductor server remote list

```text
List the connected servers with their addresses and the names of their keys, never the keys. It asks none of them

Usage: conductor server remote list [OPTIONS]

Options:
      --json
          Output JSON: `remotes`, each with `name`, `url` and `key_name`

  -h, --help
          Print help
```

## conductor server remote remove

```text
Forget a server and its key

The key still works until it is revoked on that server. Exits 27 for an unknown name, and 74 in an agent's shell (CLAUDECODE=1).

Usage: conductor server remote remove <NAME>

Arguments:
  <NAME>
          The server's name

Options:
  -h, --help
          Print help (see a summary with '-h')
```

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
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor server run

```text
Serve the API in the foreground, on 127.0.0.1:3000 by default

The server answers only under host names it knows. At the start it adds this machine's Tailscale names, from `tailscale status --json`. When a request over Tailscale gets a 403 with the code foreign_host, look for "No Tailscale host names" in the log of the start, or list the name in `[server] hosts` in config.toml.

Usage: conductor server run [OPTIONS]

Options:
      --host <IP>
          IP address to bind. Wins over CONDUCTOR_HOST [default: 127.0.0.1]

      --port <PORT>
          Port to listen on. Wins over CONDUCTOR_PORT [default: 3000]

      --allow-plain-http
          Start with a server token on a non-loopback address without a TLS terminator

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
          Start with a server token on a non-loopback address without a TLS terminator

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

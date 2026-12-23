# conductor server

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
The API server behind the iPhone app: run it, or print its token

Usage: conductor server <COMMAND>

Commands:
  run    Serve the API in the foreground on CONDUCTOR_HOST:CONDUCTOR_PORT (127.0.0.1:3000 by default)
  token  Print the server's API token, creating it (~/.conductor/server-token, mode 0600) on first use. The server requires it as a bearer token on every route but /health
  help   Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor server run

```text
Serve the API in the foreground on CONDUCTOR_HOST:CONDUCTOR_PORT (127.0.0.1:3000 by default)

Usage: conductor server run [OPTIONS]

Options:
      --allow-plain-http
          Start with a server token on a non-loopback address without a TLS terminator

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

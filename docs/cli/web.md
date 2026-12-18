# conductor web

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
conductor-web settings

Usage: conductor web <COMMAND>

Commands:
  token  Print the conductor-web API token, creating it (~/.conductor/web-token, mode 0600) on first use. conductor-web requires it as a bearer token on every route but /health
  help   Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor web token

```text
Print the conductor-web API token, creating it (~/.conductor/web-token, mode 0600) on first use. conductor-web requires it as a bearer token on every route but /health

Usage: conductor web token [OPTIONS]

Options:
      --rotate
          Replace the token with a new one. Restart conductor-web to use it

  -h, --help
          Print help
```

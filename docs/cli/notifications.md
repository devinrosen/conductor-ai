# conductor notifications

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

Aliases: `notify`

```text
Manage notification hooks (alias: notify)

Usage: conductor notifications <COMMAND>

Commands:
  test    Fire a synthetic notification event through the hooks in ~/.conductor/config.toml (for testing). A synthetic event belongs to no repo, so repo-declared hooks never see it
  events  List the events a `[[notify.hooks]]` entry can match, with the fields each sets (`conductor notify hooks` lists the hooks themselves)
  hooks   List the configured hooks: yours, and those each registered repo declares on its default branch, with whether you trust them (`[repos.<slug>] trust_hooks`)
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor notifications test

```text
Fire a synthetic notification event through the hooks in ~/.conductor/config.toml (for testing). A synthetic event belongs to no repo, so repo-declared hooks never see it

Usage: conductor notifications test [EVENT]

Arguments:
  [EVENT]
          Event name to fire; `conductor notify events` lists the valid names

          [default: workflow_run.completed]

Options:
  -h, --help
          Print help
```

## conductor notifications events

```text
List the events a `[[notify.hooks]]` entry can match, with the fields each sets (`conductor notify hooks` lists the hooks themselves)

Usage: conductor notifications events [OPTIONS]

Options:
      --json
          Print JSON instead of text

  -h, --help
          Print help
```

## conductor notifications hooks

```text
List the configured hooks: yours, and those each registered repo declares on its default branch, with whether you trust them (`[repos.<slug>] trust_hooks`)

Usage: conductor notifications hooks [OPTIONS]

Options:
      --json
          Print JSON instead of text

  -h, --help
          Print help
```

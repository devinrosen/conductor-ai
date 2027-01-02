# conductor dev

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Development utilities

Usage: conductor dev <COMMAND>

Commands:
  seed       Populate the current database with realistic test fixtures
  reinstall  Rebuild and install the CLI (with the MCP and API servers) from this checkout, uninstall an old TUI, then list conductor processes that need a restart
  processes  List registered conductor processes (MCP servers, TUI, API server, foreground workflows) and flag stale ones (--json for a machine-readable list)
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor dev seed

```text
Populate the current database with realistic test fixtures

Usage: conductor dev seed [OPTIONS]

Options:
      --reset
          Wipe and re-create the database before seeding

  -h, --help
          Print help
```

## conductor dev reinstall

```text
Rebuild and install the CLI (with the MCP and API servers) from this checkout, uninstall an old TUI, then list conductor processes that need a restart

Usage: conductor dev reinstall [OPTIONS]

Options:
      --check
          Only report: installed build vs. checkout HEAD / origin/main, and stale processes. Build nothing

      --force
          Reinstall even when workflow runs are active

      --path <PATH>
          Path to the conductor-ai checkout (default: git toplevel of the cwd)

  -h, --help
          Print help
```

## conductor dev processes

```text
List registered conductor processes (MCP servers, TUI, API server, foreground workflows) and flag stale ones (--json for a machine-readable list)

Usage: conductor dev processes [OPTIONS]

Options:
      --json
          Print a JSON array instead of the table (`[]` when none are registered)

  -h, --help
          Print help
```

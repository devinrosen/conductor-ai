# conductor setup

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Set up Claude Code integration (registers the MCP server with `claude mcp add`)

Usage: conductor setup <COMMAND>

Commands:
  install    Register the conductor MCP server with Claude Code at user scope (runs `claude mcp add --scope user`)
  uninstall  Unregister the conductor MCP server from Claude Code (runs `claude mcp remove --scope user`)
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor setup install

```text
Register the conductor MCP server with Claude Code at user scope (runs `claude mcp add --scope user`)

Runs `claude mcp add --scope user conductor -- <this binary> mcp serve` and checks it with `claude mcp get conductor`. A registration with the same command is left alone; one with another command is replaced. The `claude` commands run with `CLAUDE_CONFIG_DIR` set to `claude_config_dir` when that is set in conductor's config. Also removes the entry older versions wrote to Claude Code's settings, and prints the commands that install the session-tracking plugin. Needs `claude` on PATH; when it is missing or a command fails, it exits 1 and prints the command to run by hand.

Usage: conductor setup install

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor setup uninstall

```text
Unregister the conductor MCP server from Claude Code (runs `claude mcp remove --scope user`)

Succeeds when nothing is registered at user scope. Also removes the entry older versions wrote to Claude Code's settings.

Usage: conductor setup uninstall

Options:
  -h, --help
          Print help (see a summary with '-h')
```

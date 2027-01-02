# conductor CLI reference

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

Every command, argument and option of `conductor`, as its `--help` prints them. The pages are generated from the clap definitions with `cargo run --bin gen-cli-docs`.

```text
Multi-repo orchestration tool

Usage: conductor <COMMAND>

Commands:
  repo           Manage repositories
  worktree       Manage worktrees
  tickets        Manage tickets
  queue          The machine-wide milestone queue: what to work on, in what order
  agent          Run Claude agent (used internally as a headless subprocess)
  pipeline       Shared pipeline tooling: compare a repo's .conductor/ with conductor's own
  workflow       Multi-step workflow engine
  setup          Set up Claude Code integration (registers the MCP server with `claude mcp add`)
  mcp            Model Context Protocol server (stdio transport for Claude Code integration)
  usage          Show the latest Claude usage-window reading recorded from agent runs, with an estimate
  needs-you      What a person is asked to answer: open gates, failed or held queue items, failed runs outside the queue and Claude sessions' permission requests, oldest first
  plan           The open milestones of each GitHub repo in the owner's order, and what each waits for
  statusline     One short line for Claude Code's status line: what needs you, what runs and the queue
  dev            Development utilities
  notifications  Manage notification hooks (alias: notify) [aliases: notify]
  session        Interactive Claude Code sessions: open, resume or focus one in tmux
  server         The API server behind the iPhone app: run it, install it as a service, and manage its keys
  github         GitHub helpers: check text before it is posted
  help           Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help

  -V, --version
          Print version
```

| Command | Aliases | Description |
| --- | --- | --- |
| [`conductor repo`](repo.md) |  | Manage repositories |
| [`conductor worktree`](worktree.md) |  | Manage worktrees |
| [`conductor tickets`](tickets.md) |  | Manage tickets |
| [`conductor queue`](queue.md) |  | The machine-wide milestone queue: what to work on, in what order |
| [`conductor agent`](agent.md) |  | Run Claude agent (used internally as a headless subprocess) |
| [`conductor pipeline`](pipeline.md) |  | Shared pipeline tooling: compare a repo's .conductor/ with conductor's own |
| [`conductor workflow`](workflow.md) |  | Multi-step workflow engine |
| [`conductor setup`](setup.md) |  | Set up Claude Code integration (registers the MCP server with `claude mcp add`) |
| [`conductor mcp`](mcp.md) |  | Model Context Protocol server (stdio transport for Claude Code integration) |
| [`conductor usage`](usage.md) |  | Show the latest Claude usage-window reading recorded from agent runs, with an estimate |
| [`conductor needs-you`](needs-you.md) |  | What a person is asked to answer: open gates, failed or held queue items, failed runs outside the queue and Claude sessions' permission requests, oldest first |
| [`conductor plan`](plan.md) |  | The open milestones of each GitHub repo in the owner's order, and what each waits for |
| [`conductor statusline`](statusline.md) |  | One short line for Claude Code's status line: what needs you, what runs and the queue |
| [`conductor dev`](dev.md) |  | Development utilities |
| [`conductor notifications`](notifications.md) | `notify` | Manage notification hooks (alias: notify) |
| [`conductor session`](session.md) |  | Interactive Claude Code sessions: open, resume or focus one in tmux |
| [`conductor server`](server.md) |  | The API server behind the iPhone app: run it, install it as a service, and manage its keys |
| [`conductor github`](github.md) |  | GitHub helpers: check text before it is posted |

# Conductor

A local-first orchestration tool for managing multiple git repos, worktrees, tickets, and AI agent runs — all backed by SQLite.

## What is Conductor?

Conductor is a local tool for managing AI-assisted development across multiple git worktrees. If you're already using Claude to write and review code, Conductor is the layer that keeps everything organized when you're running multiple agents in parallel.

**The problem it solves:**

When you let an agent work on a branch, you don't want to sit and watch it. You want to kick off the work and move on to something else. But the moment you have two or three agents running at once — each on its own worktree — the overhead of managing them adds up fast: tracking which terminal has which branch, knowing when something needs your attention, keeping your ticket tracker in sync with what's actually happening in git.

Conductor handles that overhead. It gives you one place to see all your repos, worktrees, and in-flight work, and a workflow system for defining how agents should handle common tasks (fix-ci, review-pr, iterate-pr, etc.) so you're not copy-pasting prompts.

**Key things it does:**
- Manages git worktrees for you — create, push, PR, delete — with branch naming handled automatically
- Runs agent workflows (pre-defined sequences of Claude tasks) against a worktree, PR, or ticket with a single command
- Syncs GitHub issues so your tickets live next to your code, not in a separate browser tab
- Lets multiple workflows run in parallel without you babysitting them

**Interfaces:** Claude Code through the MCP server (`conductor mcp serve`), the CLI for setup and scripts, and the Mac and iPhone apps, which talk to the API server (`conductor server run`).

**What it is:** Local-first, no cloud, no account. Runs on your machine, your Claude API key stays yours.

## Prerequisites

- [Rust](https://rustup.rs/) through rustup, which fetches the version pinned in `rust-toolchain.toml`
- [GitHub CLI (`gh`)](https://cli.github.com/) — installed and authenticated (for GitHub issue sync)
- [Claude Code CLI (`claude`)](https://docs.anthropic.com/en/docs/claude-code) — installed and authenticated

## Build

The recommended way to build everything:

```bash
./build.sh
```

This clears old build units from the shared cargo target dir, then runs `cargo build --workspace`. Run it after pulling `main` or setting up a new worktree.

Individual commands for day-to-day development:

```bash
cargo build                                              # Build all crates
cargo build --release                                    # Release build
cargo test                                               # Run all tests
cargo clippy --workspace --all-targets -- -D warnings    # Lint (CI enforces -D warnings)
cargo fmt --all                                          # Auto-format
```

## Install

After running `./build.sh`, install the binary to `~/.cargo/bin`:

```bash
cargo install --path conductor-cli
```

The installed `conductor` binary is also the conductor MCP server (`conductor mcp serve`) and the API server (`conductor server run`), so after pulling, reinstall it. An MCP server from 0.52.1 on switches to the new build by itself, on the same connection; an older one needs `/mcp reconnect conductor` in Claude Code once. `./install-cli.sh` does the install, reusing `./build.sh`'s target dir. It works even when the installed binary is too old to have `conductor dev reinstall`. It also uninstalls an old TUI, which was removed in 0.56.0 and can't open a newer database.

To rebuild and reinstall the CLI from your checkout in one step, run `conductor dev reinstall` (add `--check` to only report, `--force` to proceed while workflow runs are active). It then lists the running conductor processes (MCP servers, API server) that still run the old build and need a restart. `conductor dev processes` shows the same list at any time, and `conductor --version` prints the embedded git commit.

During development you can skip the install step and use `cargo run --bin <name>` instead (see examples below).

## Usage

### CLI

```bash
# After install
conductor repo register <remote-url>      # Register a repo
conductor repo list                       # List registered repos
conductor worktree create <repo> <name>   # Create a worktree
conductor tickets sync <repo>             # Sync tickets from GitHub/Jira

# Without installing
cargo run --bin conductor -- repo list
```

Every command, argument and option is in the [CLI reference](docs/cli/README.md), generated from the `--help` text.

To see what is going on: `conductor queue status`, `conductor needs-you`, `conductor workflow list` and `show`, and `conductor worktree list`. With `--server <name>`, `queue status` and `needs-you` read another machine.

### API server

`conductor server run` serves the `/api` routes and live events (`/api/events`) that the iPhone app uses. It has no pages of its own; the API reference is at `/api/docs`.

```bash
conductor server run                              # After install
cargo run --bin conductor -- server run           # Without installing
conductor server install                          # macOS: run it as a service, started at login
```

`conductor server status`, `restart` and `uninstall` manage the service ([guide](docs/user-guides/getting-started-web.md#run-it-as-a-service)).

## Workflows

Conductor includes a workflow engine that orchestrates multi-step AI agent pipelines. Workflows are defined in `.wf` files using a minimal custom DSL.

```bash
conductor workflow list                              # list available workflows
conductor workflow show <name>                       # ASCII step graph
conductor workflow validate <name>                   # check agents, schemas, scripts, cycles, gate types, variables
conductor workflow run <name> <repo> <worktree> [--input k=v] [--dry-run]
conductor workflow run <name> <repo> <worktree> --wait --json   # start it and wait for the result
conductor workflow runs                              # run history
conductor workflow run-show <run-id>                 # per-step detail
conductor workflow cancel <run-id>
```

`<repo>` and `<worktree>` default to the worktree holding the current directory. Instead of them, `--pr`, `--repo`, `--workflow-run` or `--ticket` can pick what the run targets. Gates, waiting and the other subcommands are in [docs/cli/workflow.md](docs/cli/workflow.md).

A gate answer names its gate by step ID, which `run-show`, `workflow wait` and `queue status` print. If that gate was already answered, the answer is refused and nothing changes.

Workflow files live in `.conductor/workflows/<name>.wf`. Agent prompts live in `.conductor/agents/<name>.md`. The DSL supports sequential steps, `parallel` blocks, `if`/`unless`/`while`/`do-while` control flow, `gate` steps for human or automated approvals, `always` cleanup blocks, and `call workflow` for shallow composition.

For full details on the DSL grammar, constructs, structured output, and design tradeoffs, see [docs/workflow/engine.md](docs/workflow/engine.md).

## Getting Started

- **New machine or account** — from nothing installed to a first ticket, in order. See [docs/user-guides/new-account-setup.md](docs/user-guides/new-account-setup.md).
- **CLI** — manage repos, worktrees, and run workflows from the terminal. See [docs/user-guides/getting-started-cli.md](docs/user-guides/getting-started-cli.md).
- **API server** — run `conductor server run` for the iPhone app, with remote access over Tailscale. See [docs/user-guides/getting-started-web.md](docs/user-guides/getting-started-web.md).
- **Two machines** — read one machine's queue from the other. See [docs/user-guides/two-machines.md](docs/user-guides/two-machines.md).

## Configuration

- **Notification hooks** — fire shell commands or HTTP webhooks on workflow events. See [docs/examples/hooks/](docs/examples/hooks/).

## Architecture

Five crates in a Cargo workspace:

| Crate | Role |
|---|---|
| **conductor-base** | Library with the basic modules under core (errors, config, DB connection and migrations, git, `gh`) |
| **conductor-verify** | Library with the code behind `conductor pipeline verify` (`verify.toml`, the plan of the checks, their runner) |
| **conductor-core** | Library with all domain logic (repos, worktrees, tickets, agents, workflows) |
| **conductor-cli** | Thin CLI binary using clap, also the MCP server and the API server |
| **conductor-server** | Library with the API server, using axum |

Data lives in `~/.conductor/` — a single SQLite database and per-repo worktree directories. No daemon or background process; the CLI and the API server link directly against `conductor-core`.

For the layers, the runkon engine crates and how a workflow run executes, see [docs/architecture.md](docs/architecture.md).

## License

MIT

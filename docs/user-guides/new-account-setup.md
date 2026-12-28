# From an empty account to your first ticket

Everything to set up conductor on a machine, or in a new user account, in order. Each step links to the guide with the details. It is written for macOS and Linux; what only works on macOS says so.

Everything conductor keeps is in the user's home folder (`~/.conductor`), and so are the Claude and GitHub logins. For a second account on a machine that already runs conductor, read [Two accounts on one machine](#two-accounts-on-one-machine) first.

## 1. Tools

| Tool | Check | Sign in |
|---|---|---|
| Git | `git --version` | |
| [rustup](https://rustup.rs/) | `rustup --version` | |
| [GitHub CLI](https://cli.github.com/) | `gh auth status` | `gh auth login` |
| [Claude Code](https://docs.anthropic.com/en/docs/claude-code) | `claude --version` | start `claude` once and sign in |

On macOS, Rust needs Apple's command line tools: `xcode-select --install`.

Sign in to GitHub with an account that can reach the repos you will work on, and to Claude with the account that should pay for the agents.

## 2. Install conductor

```bash
git clone https://github.com/devinrosen/conductor-ai.git
cd conductor-ai
./install-cli.sh
conductor --version
```

This builds the `main` branch and installs `conductor` in `~/.cargo/bin`, which has to be on your `PATH`. The same binary is the CLI, the MCP server, the API server and the queue runner. To update, pull and run `./install-cli.sh` again.

The terminal UI is optional: `cargo install --path conductor-tui --locked`.

## 3. Connect Claude Code

```bash
conductor setup install
```

It registers the MCP server and prints the commands that install the conductor plugin, with its skills for watching the queue. Restart Claude Code afterwards. [Details](getting-started-cli.md#claude-code-integration).

## 4. Register a repo

```bash
conductor repo register https://github.com/your-org/your-repo --local-path ~/src/your-repo
conductor tickets sync your-repo
conductor repo list
```

Leave out `--local-path` to have conductor clone the repo.

The workflows come from the repo's own `.conductor/` folder. See what it has:

```bash
cd ~/src/your-repo
conductor workflow list
conductor workflow validate --all
```

- **The repo pins a pipeline base** (`.conductor/pipeline.toml`): see [Pinning the pipeline base](getting-started-cli.md#pinning-the-pipeline-base).
- **The repo has no `.conductor/` yet:** see [Embedding conductor in a project](getting-started-cli.md#embedding-conductor-in-a-project).

## 5. Run one ticket

Start with one small ticket, by itself, before you use the queue:

```bash
conductor worktree create your-repo fix-123-short-name --ticket 123
conductor workflow run ticket-to-pr your-repo fix-123-short-name --input ticket_id=123 --wait
```

The workflow's name comes first, then the repo and the worktree. `--wait` stops when the run ends or needs a person. [Running workflows](getting-started-cli.md#running-workflows) and [Gates](getting-started-cli.md#gates) have the rest.

## 6. The queue

The queue works through several tickets, one after another or side by side:

```bash
conductor queue add your-repo 101 102
conductor queue run      # start the runner; needed again after a restart or a new login
conductor queue status
```

It starts with one agent at a time. Keep that until a few tickets have gone through, then look at the machine's memory and your Claude usage (`conductor usage`) before you allow more: `conductor queue pool set agent 2`. If the machine is short on memory, also set the builds to one at a time: `conductor queue pool set compute 1`. [The queue](../queue.md) and its [settings](../queue.md#config).

## 7. The API server, for the apps

Only needed for an app that connects to conductor:

```bash
conductor server install     # macOS: runs now and at every login
conductor server status
```

It listens on `127.0.0.1:3000`, on this machine only. On Linux, run `conductor server run`. Read [the server's guide](getting-started-web.md) before you make it reachable from another device.

## Two accounts on one machine

For example, one account for work and one for your own projects. Each has its own repos, queue, history, settings, and Claude and GitHub logins.

- **Install conductor in each account** with `./install-cli.sh`. Don't copy one binary to a shared folder such as `/usr/local/bin`: a newer binary upgrades the database of the account that runs it, so an account has to choose when it upgrades.
- **Give the second server another port:** `conductor server install --port 3001`. An app then connects to two servers.
- **Queue a ticket in one account only.** The queues don't know about each other. The simplest way is to register each repo in one account only.
- **Pools count per account.** One build at a time in each account is two builds on the machine. Start the second account with one place in each pool (`conductor queue pool list`).
- **Logging out stops that account's work,** the queue runner and its agents included. On macOS, use fast user switching instead: the account stays logged in, and its work goes on. An app that belongs to the account on screen may stop in the other, a VPN app for example.
- **Copy settings, not secrets.** Create new keys in the second account instead of copying `~/.conductor/config.toml`.

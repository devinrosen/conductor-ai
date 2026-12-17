# conductor session

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Interactive Claude Code sessions: open, resume or focus one in tmux

Usage: conductor session <COMMAND>

Commands:
  open       Focus the live session of a worktree (or the repo's main checkout), resume its newest one, or start a fresh one in tmux
  take-over  Take over a finished headless agent run's Claude session in tmux
  help       Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor session open

```text
Focus the live session of a worktree (or the repo's main checkout), resume its newest one, or start a fresh one in tmux

Usage: conductor session open [OPTIONS] <REPO> [WORKTREE]

Arguments:
  <REPO>
          Repo slug

  [WORKTREE]
          Worktree slug or branch; omit to open the repo's main checkout

Options:
      --new
          Start a fresh session even when a past session exists. Claude's session lists show a fresh session under the worktree slug, or the repo slug for the main checkout

      --prompt <PROMPT>
          Start prompt (overrides any generated opener)

      --prompt-file <PATH>
          Read the start prompt from a file, or `-` for stdin

      --window <WINDOW>
          tmux window name (default: ticket key, or the worktree slug; the repo slug for the main checkout)

      --no-focus
          Never switch the tmux client, even inside tmux; only report the attach command

      --json
          Print the outcome as JSON

  -h, --help
          Print help
```

## conductor session take-over

```text
Take over a finished headless agent run's Claude session in tmux

Usage: conductor session take-over [OPTIONS] <RUN_ID>

Arguments:
  <RUN_ID>
          Agent run ID (must be completed, failed or cancelled)

Options:
      --window <WINDOW>
          tmux window name (default: ticket key, or the worktree slug)

      --json
          Print the outcome as JSON

  -h, --help
          Print help
```

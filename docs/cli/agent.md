# conductor agent

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Run Claude agent (used internally as a headless subprocess)

Usage: conductor agent <COMMAND>

Commands:
  run           Run a Claude agent for a worktree (spawned as a headless subprocess)
  create-issue  Create a new GitHub issue (called by agents during a run)
  help          Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor agent run

```text
Run a Claude agent for a worktree (spawned as a headless subprocess)

Usage: conductor agent run [OPTIONS] --run-id <RUN_ID> --worktree-path <WORKTREE_PATH>

Options:
      --run-id <RUN_ID>
          Agent run ID (from agent_runs table)

      --worktree-path <WORKTREE_PATH>
          Path to the worktree directory

      --prompt <PROMPT>
          Prompt for Claude (use --prompt-file for large prompts)

      --prompt-file <PROMPT_FILE>
          Read prompt from a file (avoids OS arg length limits for large diffs)

      --resume <RESUME>
          Resume a previous Claude session

      --model <MODEL>
          Model to use (e.g. "sonnet", "claude-opus-5-5"). Overrides per-worktree and global defaults

      --bot-name <BOT_NAME>
          Named GitHub App bot identity to use (matches [github.apps.<name>] in config)

      --permission-mode <PERMISSION_MODE>
          Override the permission mode for this run. Valid values: "plan", "repo-safe" (read-only repo agents using --allowedTools restriction)

      --plugin-dir <PLUGIN_DIRS>
          Additional plugin directories to pass to the Claude CLI

  -h, --help
          Print help
```

## conductor agent create-issue

```text
Create a new GitHub issue (called by agents during a run)

Usage: conductor agent create-issue [OPTIONS] --title <TITLE> --body <BODY>

Options:
      --title <TITLE>
          Issue title

      --body <BODY>
          Issue body

      --milestone <MILESTONE>
          Milestone title to file the issue in (must be an open milestone)

      --run-id <RUN_ID>
          Agent run ID (defaults to $CONDUCTOR_RUN_ID env var)

  -h, --help
          Print help
```

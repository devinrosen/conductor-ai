# conductor repo

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Manage repositories

Usage: conductor repo <COMMAND>

Commands:
  register            Register a repository
  list                List all repositories
  discover            Discover repos from your GitHub account or an org (requires gh CLI). Omit <owner> to list orgs; pass an org name to list its repos
  unregister          Unregister a repository, with its tickets, worktree records and runs. The folders on disk stay
  update              Change a registered repo's slug, paths or remote URL in place, keeping its id, tickets, worktrees, runs and queue items
  set-model           Set (or clear) the per-repo default model for agent runs
  sources             Manage issue sources for a repository
  allow-agent-issues  Allow or disallow agents to create issues for a repository
  help                Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor repo register

```text
Register a repository

Usage: conductor repo register [OPTIONS] <REMOTE_URL>

Arguments:
  <REMOTE_URL>
          Git remote URL, or the path to an existing local checkout (its `origin` remote is used)

Options:
      --slug <SLUG>
          Short slug for the repo

      --local-path <LOCAL_PATH>
          Local path to an existing checkout. Without it, conductor clones the repo to <workspace_root>/<slug>/main

      --workspace <WORKSPACE>
          Workspace directory for worktrees

  -h, --help
          Print help
```

## conductor repo list

```text
List all repositories

Usage: conductor repo list

Options:
  -h, --help
          Print help
```

## conductor repo discover

```text
Discover repos from your GitHub account or an org (requires gh CLI). Omit <owner> to list orgs; pass an org name to list its repos

Usage: conductor repo discover [OWNER]

Arguments:
  [OWNER]
          GitHub org login, or omit to list available orgs

Options:
  -h, --help
          Print help
```

## conductor repo unregister

```text
Unregister a repository, with its tickets, worktree records and runs. The folders on disk stay.

Refused (exit 38) while the repo has a queue item that isn't finished, or a workflow or agent run that hasn't ended, one at a gate or paused included: let them finish or cancel them first. Finished queue items go with the repo.

Usage: conductor repo unregister <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor repo update

```text
Change a registered repo's slug, paths or remote URL in place, keeping its id, tickets, worktrees, runs and queue items

Usage: conductor repo update <--slug <NEW_SLUG>|--remote-url <REMOTE_URL>|--local-path <LOCAL_PATH>|--workspace <WORKSPACE>> <SLUG>

Arguments:
  <SLUG>
          Slug of the repo to change

Options:
      --slug <NEW_SLUG>
          New slug; refused when another repo has it

      --remote-url <REMOTE_URL>
          New remote URL; refused when another registered repo has the same GitHub owner/repo

      --local-path <LOCAL_PATH>
          New path of the main checkout, already moved there; it must be the same repo

      --workspace <WORKSPACE>
          New workspace directory for worktrees, already moved there

  -h, --help
          Print help

Each flag works on its own. Conductor moves no folders: move the checkout and workspace
first, then pass their new paths. The new --local-path must be the same repo (its top level,
with an origin naming the same owner/repo). Worktree paths are rewritten and
`git worktree repair` relinks them; a worktree whose folder isn't at its new path is reported.
When only --workspace is given and the main checkout sits inside the old workspace, its path
moves with it.

--remote-url also repoints a GitHub issue source that named the old remote, and is allowed at
any time. --slug, --local-path and --workspace are refused while a workflow run (pending,
running or waiting) or a queue item (running, gated, approved, preparing, prepared or merging)
of the repo is active. After --slug, the keys in ~/.conductor/config.toml that still name the old slug are
listed for you to rename; the workspace directory keeps its path unless --workspace is given.

Example:
  conductor repo update old-name \
    --remote-url https://github.com/acme/new-name \
    --slug new-name \
    --local-path ~/src/new-name \
    --workspace ~/.conductor/workspaces/new-name
```

## conductor repo set-model

```text
Set (or clear) the per-repo default model for agent runs

Usage: conductor repo set-model <SLUG> [MODEL]

Arguments:
  <SLUG>
          Repo slug

  [MODEL]
          Model alias or ID (e.g. "sonnet", "claude-opus-5-5"). Omit to clear

Options:
  -h, --help
          Print help
```

## conductor repo sources

```text
Manage issue sources for a repository

Usage: conductor repo sources <COMMAND>

Commands:
  add     Add an issue source
  list    List issue sources for a repo
  remove  Remove an issue source
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor repo sources add

```text
Add an issue source

Usage: conductor repo sources add [OPTIONS] --type <SOURCE_TYPE> <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
      --type <SOURCE_TYPE>
          Source type (github or jira)

      --config <CONFIG>
          JSON config (auto-inferred for github from remote URL if omitted)

  -h, --help
          Print help
```

## conductor repo sources list

```text
List issue sources for a repo

Usage: conductor repo sources list <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
  -h, --help
          Print help
```

## conductor repo sources remove

```text
Remove an issue source

Usage: conductor repo sources remove --type <SOURCE_TYPE> <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
      --type <SOURCE_TYPE>
          Source type to remove (github or jira)

  -h, --help
          Print help
```

## conductor repo allow-agent-issues

```text
Allow or disallow agents to create issues for a repository

Off by default. It applies to both ways an agent of a run creates an issue: the command `conductor agent create-issue` and the MCP tool `conductor_create_gh_issue`. The MCP tool in a person's own session isn't affected.

This isn't a security boundary: an agent can still run `gh issue create`. The setting tells a cooperating agent what the owner wants.

Usage: conductor repo allow-agent-issues [OPTIONS] <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
      --allow
          Set to true to allow, false to disallow

  -h, --help
          Print help (see a summary with '-h')
```

# conductor repo

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Manage repositories

Usage: conductor repo <COMMAND>

Commands:
  register            Register a repository
  list                List all repositories
  discover            Discover repos from your GitHub account or an org (requires gh CLI). Omit <owner> to list orgs; pass an org name to list its repos
  unregister          Unregister a repository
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
Unregister a repository

Usage: conductor repo unregister <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
  -h, --help
          Print help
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

Usage: conductor repo allow-agent-issues [OPTIONS] <SLUG>

Arguments:
  <SLUG>
          Repo slug

Options:
      --allow
          Set to true to allow, false to disallow

  -h, --help
          Print help
```

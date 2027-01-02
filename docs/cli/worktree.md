# conductor worktree

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Manage worktrees

Usage: conductor worktree <COMMAND>

Commands:
  create           Create a new worktree
  list             List worktrees
  delete           Delete a worktree's folder and local branch, and mark it merged or abandoned
  purge            Permanently remove completed worktree records
  push             Push worktree branch to origin
  pr               Create a pull request for the worktree branch
  set-model        Set (or clear) the per-worktree default model for agent runs
  cleanup          Detect merged PRs and clean up their worktrees (branch + directory)
  leftovers        List the worktrees that look finished but aren't removed, and remove nothing
  set-base-branch  Set (or clear) the recorded base branch for a worktree
  adopt            Register an existing git worktree in conductor without recreating it
  create-stack     Create a stack of worktrees from a ticket dependency graph
  help             Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor worktree create

```text
Create a new worktree

Usage: conductor worktree create [OPTIONS] <REPO> <NAME>

Arguments:
  <REPO>
          Repo slug

  <NAME>
          Worktree name, without `/` (e.g., smart-playlists, fix-scan-crash)

Options:
  -f, --from <FROM>
          Base branch

      --from-pr <FROM_PR>
          Checkout an existing PR branch by PR number

      --ticket <TICKET>
          Link a ticket: issue number (42 or #42), Jira key or ticket ULID. Resolved before any git change; run `conductor tickets sync` first for a new issue

      --force
          Proceed even if the base branch has uncommitted changes

  -h, --help
          Print help

Examples:
  conductor worktree create my-repo fix-42-crash --ticket 42
  conductor worktree create my-repo smart-playlists --from main
  conductor worktree create my-repo feat-proj-42-export --ticket PROJ-42
  conductor worktree create my-repo pr-42-fix --from-pr 42
```

## conductor worktree list

```text
List worktrees

Usage: conductor worktree list [REPO]

Arguments:
  [REPO]
          Filter by repo slug

Options:
  -h, --help
          Print help
```

## conductor worktree delete

```text
Delete a worktree's folder and local branch, and mark it merged or abandoned

Refused, with exit 39 and nothing deleted, when the worktree is in use (a workflow or agent run in it hasn't ended, or a queue item that isn't finished has it), when it is merged or abandoned already, and when it has uncommitted files or commits that are on no remote and in no merged PR of its branch (or git couldn't say). In a terminal it lists that work and asks, and only `y` deletes it; without one it is refused unless --discard-work is given. The branch on GitHub stays.

Usage: conductor worktree delete [OPTIONS] <REPO> <NAME>

Arguments:
  <REPO>
          Repo slug

  <NAME>
          Worktree slug

Options:
      --discard-work
          Delete it also when its uncommitted files and unpushed commits are lost with it, without asking

  -h, --help
          Print help (see a summary with '-h')
```

## conductor worktree purge

```text
Permanently remove completed worktree records

Usage: conductor worktree purge <REPO> [NAME]

Arguments:
  <REPO>
          Repo slug

  [NAME]
          Specific worktree slug (purges all completed if omitted)

Options:
  -h, --help
          Print help
```

## conductor worktree push

```text
Push worktree branch to origin

Usage: conductor worktree push <REPO> <NAME>

Arguments:
  <REPO>
          Repo slug

  <NAME>
          Worktree slug

Options:
  -h, --help
          Print help
```

## conductor worktree pr

```text
Create a pull request for the worktree branch

Usage: conductor worktree pr [OPTIONS] <REPO> <NAME>

Arguments:
  <REPO>
          Repo slug

  <NAME>
          Worktree slug

Options:
      --draft
          Create as draft PR

  -h, --help
          Print help
```

## conductor worktree set-model

```text
Set (or clear) the per-worktree default model for agent runs

Usage: conductor worktree set-model <REPO> <NAME> [MODEL]

Arguments:
  <REPO>
          Repo slug

  <NAME>
          Worktree slug

  [MODEL]
          Model alias or full ID (e.g. "sonnet", "claude-opus-5-5"). Omit to clear

Options:
  -h, --help
          Print help
```

## conductor worktree cleanup

```text
Detect merged PRs and clean up their worktrees (branch + directory)

A worktree is cleaned up when its own branch is the head of a merged PR. A release worktree (cut from `release/X.Y.Z`, its commit pushed to that branch) is cleaned up too: its base branch, when it isn't the repo's default branch, counts when it is the head of a PR merged after the worktree was created, whose head commit is the worktree's HEAD and was made after the worktree was created. Only the worktree's own branch is deleted, never the base branch.

A worktree with a live run, uncommitted changes or commits not on the merged PR's head is kept.

Usage: conductor worktree cleanup [REPO]

Arguments:
  [REPO]
          Repo slug (cleans all repos if omitted)

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor worktree leftovers

```text
List the worktrees that look finished but aren't removed, and remove nothing

An active worktree is listed, with the first of these reasons that fits:

- its PR merged, but it has uncommitted changes or commits that aren't in the PR

- its PR was closed without a merge

- its ticket is closed and it has no merged PR

- it has no ticket and no PR, and nothing changed in it for 14 days

One with a live run is in use and isn't listed. Each entry shows the size on disk, the number of uncommitted files, and the commits that are on no remote. Those commits come from the remote branches this machine knows, without a fetch: a squash-merged branch that was deleted on the remote can show its commits here.

GitHub is asked once per repo. When that fails, none of the repo's worktrees are listed, and a warning says so (`errors` in the JSON).

Usage: conductor worktree leftovers [OPTIONS] [REPO]

Arguments:
  [REPO]
          Repo slug (lists all repos if omitted)

Options:
      --json
          Output as JSON, with every commit

  -h, --help
          Print help (see a summary with '-h')

Examples:
  conductor worktree leftovers
  conductor worktree leftovers my-repo --json
```

## conductor worktree set-base-branch

```text
Set (or clear) the recorded base branch for a worktree

Usage: conductor worktree set-base-branch [OPTIONS] <REPO> <NAME> [BASE_BRANCH]

Arguments:
  <REPO>
          Repo slug

  <NAME>
          Worktree slug

  [BASE_BRANCH]
          New base branch (omit to reset to repo default branch)

Options:
      --rebase
          Rebase the worktree branch onto the new base (default: reject if not ancestor)

  -h, --help
          Print help
```

## conductor worktree adopt

```text
Register an existing git worktree in conductor without recreating it

Usage: conductor worktree adopt [OPTIONS] <REPO> <PATH>

Arguments:
  <REPO>
          Repo slug

  <PATH>
          Absolute (or relative) path to the existing worktree directory

Options:
      --branch <BRANCH>
          Branch name (auto-detected from on-disk state if omitted)

      --base-branch <BASE_BRANCH>
          Base branch to record (defaults to repo default branch)

      --ticket <TICKET>
          Link a ticket: issue number (42 or #42), Jira key or ticket ULID

  -h, --help
          Print help

Examples:
  conductor worktree adopt my-repo /path/to/existing/worktree
  conductor worktree adopt my-repo /path/to/wt --base-branch release/1.0 --ticket 42
```

## conductor worktree create-stack

```text
Create a stack of worktrees from a ticket dependency graph

Usage: conductor worktree create-stack [OPTIONS] --root-branch <ROOT_BRANCH> <REPO>

Arguments:
  <REPO>
          Repo slug

Options:
      --root-branch <ROOT_BRANCH>
          Base branch for tickets with no in-set blockers

      --tickets <TICKETS>
          Comma-separated issue numbers, Jira keys or ticket ULIDs

  -h, --help
          Print help

Examples:
  conductor worktree create-stack my-repo --root-branch main --tickets 101,102,103
  conductor worktree create-stack my-repo --root-branch release/0.6.0 --tickets PROJ-1,PROJ-2
```

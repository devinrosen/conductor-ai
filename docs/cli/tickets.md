# conductor tickets

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Manage tickets

Usage: conductor tickets <COMMAND>

Commands:
  sync    Sync tickets from configured sources, and ask the API server to sync the milestones of each GitHub repo synced
  list    List cached tickets
  get     Get a single ticket by ID (ULID or issue number)
  link    Link a ticket to a worktree
  stats   Show aggregate agent cost/turns/time per ticket
  delete  Delete a ticket by its source key
  upsert  Create or update a ticket from an external source
  update  Update a ticket's state, workflow, or agent_map
  help    Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor tickets sync

```text
Sync tickets from configured sources, and ask the API server to sync the milestones of each GitHub repo synced

The API server, when one runs, fetches the milestones within seconds; otherwise the next one to start does.

Usage: conductor tickets sync [REPO]

Arguments:
  [REPO]
          Repo slug (syncs all if omitted)

Options:
  -h, --help
          Print help (see a summary with '-h')
```

## conductor tickets list

```text
List cached tickets

Usage: conductor tickets list [REPO]

Arguments:
  [REPO]
          Filter by repo slug

Options:
  -h, --help
          Print help
```

## conductor tickets get

```text
Get a single ticket by ID (ULID or issue number)

Issue numbers repeat across repos. Without a repo, the current directory's repo wins, then a single match in any repo; a number that still matches several tickets is an error listing them.

Usage: conductor tickets get [OPTIONS] <ID>

Arguments:
  <ID>
          Ticket ID: an internal ULID, an issue number or other source ID, or `<repo>#<id>`

Options:
      --repo <REPO>
          Look only in this repo (same as `<repo>#<id>`)

      --json
          Output as JSON

      --format <FORMAT>
          Output format: "text" (default) or "json"

          [default: text]

  -h, --help
          Print help (see a summary with '-h')
```

## conductor tickets link

```text
Link a ticket to a worktree

Usage: conductor tickets link <TICKET> <REPO> <WORKTREE>

Arguments:
  <TICKET>
          Ticket source ID (e.g., GitHub issue number)

  <REPO>
          Repo slug

  <WORKTREE>
          Worktree slug

Options:
  -h, --help
          Print help
```

## conductor tickets stats

```text
Show aggregate agent cost/turns/time per ticket

Usage: conductor tickets stats [REPO]

Arguments:
  [REPO]
          Filter by repo slug

Options:
  -h, --help
          Print help
```

## conductor tickets delete

```text
Delete a ticket by its source key

Usage: conductor tickets delete --source-type <SOURCE_TYPE> --source-id <SOURCE_ID> <REPO>

Arguments:
  <REPO>
          Repo slug

Options:
      --source-type <SOURCE_TYPE>
          Source type (e.g. "github", "jira", "linear")

      --source-id <SOURCE_ID>
          Source ID (e.g. issue number or key)

  -h, --help
          Print help
```

## conductor tickets upsert

```text
Create or update a ticket from an external source

Usage: conductor tickets upsert [OPTIONS] --source-type <SOURCE_TYPE> --source-id <SOURCE_ID> --title <TITLE> --state <STATE> <REPO>

Arguments:
  <REPO>
          Repo slug

Options:
      --source-type <SOURCE_TYPE>
          Source type (e.g. "github", "jira", "linear")

      --source-id <SOURCE_ID>
          Source ID (e.g. issue number or key)

      --title <TITLE>
          Ticket title

      --state <STATE>
          Ticket state: open, in_progress, or closed

      --body <BODY>
          Ticket body/description

          [default: ""]

      --url <URL>
          URL to the ticket

          [default: ""]

      --labels <LABELS>
          Comma-separated labels

      --assignee <ASSIGNEE>
          Assignee

      --priority <PRIORITY>
          Priority

      --workflow <WORKFLOW>
          Workflow name override (bypasses routing heuristics)

      --agent-map <AGENT_MAP>
          Agent map JSON (pre-resolved agent assignments)

      --parent <PARENT>
          Source ID of the parent ticket within the same source_type (replaces any existing parent)

  -h, --help
          Print help
```

## conductor tickets update

```text
Update a ticket's state, workflow, or agent_map

Usage: conductor tickets update [OPTIONS] <ID>

Arguments:
  <ID>
          Ticket ID (ULID from `conductor tickets list`)

Options:
      --state <STATE>
          Set state: open, in_progress, or closed

      --workflow <WORKFLOW>
          Set workflow name (empty string clears)

      --agent-map <AGENT_MAP>
          Set agent map JSON (empty string clears)

  -h, --help
          Print help
```

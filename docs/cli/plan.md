# conductor plan

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
The open milestones of each GitHub repo in the owner's order, and what each waits for

The order comes from `After: https://github.com/<owner>/<repo>/milestone/<number>` lines in the milestones' descriptions. Each milestone shows how many of its tickets are closed (umbrellas not counted) and its state, the first that fits: running (a ticket of it is in this machine's queue and not finished), done (it has tickets and all are closed), waits (a milestone it comes after is still open, or an open ticket of it has an open blocker outside it; it names them) or ready. Milestones with no order come last, under "no order given", by number.

Reads only the stored milestone data and never asks GitHub. Each repo says how old its data is and why its last sync failed; for data older than 5 minutes, or never synced, it asks the API server for a sync. Lines that can't be followed (a circle, text that isn't a milestone's address, a repo not registered here) are warnings, on stderr.

Exit status: 0, also with warnings, a failed sync or old data; an error for an unknown repo.

Usage: conductor plan [OPTIONS]

Options:
      --repo <SLUG>
          Only this repo; repeat for more repos. An unknown repo is an error [default: every GitHub repo]

      --json
          Output JSON, warnings included (the answer of the conductor_plan MCP tool)

  -h, --help
          Print help (see a summary with '-h')
```

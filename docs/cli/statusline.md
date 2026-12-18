# conductor statusline

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
One short line for Claude Code's status line: what needs you, what runs and the queue

Prints, across all repos, the open requests for a person by group (decide, answer, fix), the running top-level workflow runs, and the queue's unfinished items with the runner's state (stopped, paused, held by the usage limit, or running) and the parked items. A part that is zero is left out, so the line is empty when there is nothing to show.

Reads conductor's database only, and reuses what it read for 10 seconds. On any error it prints nothing and exits 0.

Usage: conductor statusline [OPTIONS]

Options:
      --no-color
          Print no colors (also when NO_COLOR is set)

      --max-width <N>
          Drop the queue, then the running runs, when the line is wider than N columns [default: the COLUMNS environment variable, when set]

  -h, --help
          Print help (see a summary with '-h')
```

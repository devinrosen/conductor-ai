# conductor usage

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
Show the latest Claude usage-window reading recorded from agent runs, with an estimate

Usage: conductor usage [OPTIONS] [COMMAND]

Commands:
  check  Would a run of a workflow be admitted? Makes the decision `workflow run` makes (exit 0 either way; read `admitted`)
  help   Print this message or the help of the given subcommand(s)

Options:
      --json
          Output JSON

      --refresh
          Run a minimal Claude probe now and record its reading

  -h, --help
          Print help
```

## conductor usage check

```text
Would a run of a workflow be admitted? Makes the decision `workflow run` makes (exit 0 either way; read `admitted`)

Usage: conductor usage check [OPTIONS] <WORKFLOW>

Arguments:
  <WORKFLOW>
          Workflow name

Options:
      --repo <REPO>
          Repo slug: sizes the run from this repo's history and finds the workflow's definition there

      --json
          Output JSON

  -h, --help
          Print help
```

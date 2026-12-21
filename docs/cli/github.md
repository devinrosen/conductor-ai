# conductor github

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
GitHub helpers: check text before it is posted

Usage: conductor github <COMMAND>

Commands:
  check-text  Refuse text that names a private registered repo before it is posted to a public repo
  help        Print this message or the help of the given subcommand(s)

Options:
  -h, --help
          Print help
```

## conductor github check-text

```text
Refuse text that names a private registered repo before it is posted to a public repo

Reads the text (an issue, PR body, comment or review) from stdin or --file and searches it for the names of every registered repo that is private, or whose visibility gh can't read: its slug, owner/name, github.com links to it, an owner whose registered repos are all private, and PREFIX-<n> for its [repos.<slug>] ticket_prefixes. A private target is never checked. See docs/private-names.md.

Exit codes: 0 when the text may be posted (or the target is private); 1 when it names a private repo, with one `match:` line per name on stdout and the reason on stderr; 2 when the target or the text can't be read.

Usage: conductor github check-text [OPTIONS]

Options:
      --repo <REPO>
          The repo the text is posted to: a registered repo slug or owner/name. Default: the registered repo containing the current directory, else its origin remote

      --file <PATH>
          Read the text from this file instead of stdin

  -h, --help
          Print help (see a summary with '-h')
```

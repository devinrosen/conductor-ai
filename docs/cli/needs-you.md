# conductor needs-you

<!-- Generated from the clap definitions: don't edit. Run `cargo run --bin gen-cli-docs` instead. -->

```text
What a person is asked to answer: open gates, failed or held queue items, failed runs outside the queue and Claude sessions' permission requests, oldest first

Usage: conductor needs-you [OPTIONS]

Options:
      --json
          Output JSON (the body of GET /api/needs-you)

      --server <NAME>
          Ask another conductor server instead: a name from `conductor server remote list`. The output has the same form; where it came from goes to stderr. Exits 36 when that server doesn't answer, 37 when it refuses the key, and 27 for an unknown name

  -h, --help
          Print help
```

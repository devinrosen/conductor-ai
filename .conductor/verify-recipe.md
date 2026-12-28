# Verify recipe — conductor-ai

What `verify-acceptance` runs to check a reviewed PR against its issue. Run only what shows the issue's behaviour. Run everything from this worktree.

The pipeline runs the checks of `.conductor/verify.toml` before you start (formatting, clippy, the crates' tests, workflow validation, the pipeline fixture tests and workflow smokes) and gives you their results. Run no suite yourself.

## Build

- `cargo build --bin conductor`. It holds the API server too (`conductor-server/`).
- Use `target/debug/conductor` from this worktree. Never the installed `conductor` in `~/.cargo/bin`, and never `install-cli.sh`, `cargo install` or `conductor dev reinstall`.

## Exercise what the issue names

- **CLI:** run the commands the issue names through `target/debug/conductor`.
- **MCP tools:** start `target/debug/conductor mcp serve` and drive it over stdio with JSON-RPC (`initialize`, then `tools/call`), or use the CLI equivalent when there is one.
- **API server:** start `target/debug/conductor server run` with `CONDUCTOR_PORT` set to a spare port (not 3000, and not a port already in use), hit the endpoints with `curl`, then kill it.
- **Validation:** when workflow validation changed, run `target/debug/conductor workflow validate` with the branch binary.

## Data safety

**A scratch home** is `CONDUCTOR_HOME` set to a temp dir **and** `CONDUCTOR_DB_PATH` unset. `CONDUCTOR_DB_PATH` wins over `CONDUCTOR_HOME`, and a run can inherit it set to the real database, so `CONDUCTOR_HOME` alone may still write there. Make one scratch dir (`mktemp -d`) and note its path. Each Bash call starts with the inherited environment again, so start every call that uses it with:

```
export CONDUCTOR_HOME=<scratch dir>; unset CONDUCTOR_DB_PATH
```

or run each command as `env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME=<scratch dir> target/debug/conductor …`. Before the first write, in that same environment, check that `echo "${CONDUCTOR_DB_PATH:-$CONDUCTOR_HOME/conductor.db}"` prints a path under the scratch dir. Don't check with a `conductor` command: opening a database migrates it.

- If the diff adds a migration under `conductor-core/src/db/migrations/` (`git diff --name-only` against the base branch lists them), every command runs in a scratch home, as above. Never run the branch's build against `~/.conductor`: it migrates the database and locks out the installed binaries.
- Use a scratch home for anything that writes, migration or not.
- A debug build (`target/debug/conductor`) refuses to migrate `~/.conductor/conductor.db` when its schema is older than the build's, with an error that says nothing was changed. That is a backstop, not leave to skip the scratch home: a release build isn't covered, and a write without a migration still reaches the real data. Never set `CONDUCTOR_ALLOW_DEV_MIGRATION`.
- Never touch real repos' worktrees or tickets, and never run a workflow that makes model calls.
- Never push to, or delete branches or tags on, the real GitHub remote. That includes indirect pushes such as `conductor worktree cleanup` and `conductor worktree delete`, which run `git push origin --delete`. A scratch repo or worktree used to exercise such commands gets a local bare repo as `origin` (`git init --bare "$(mktemp -d)"`, then `git remote set-url origin <it>`), registered in a scratch home. Reads of the real remote (`gh pr view`, `gh issue view`, `git fetch`) are fine.

## Pipeline changes

- **A criterion about a pipeline script:** run the fixture file that shows it, `bash .conductor/tests/run.sh <file>`, for example `test-release-finish.sh` for `scripts/release/finish.sh` (`grep -l <script basename> .conductor/tests/test-*.sh` finds it). Its `passed: N, failed: M` line is the evidence. `test-verify-and-merge.sh` can take longer than 10 minutes, so run it in the background.
- **A changed `.conductor/workflows/*.wf` or `conductor-core/templates/*.wft`:** the pipeline's `workflow smokes` check runs the dry runs, and the PR's `## Smokes` section has their run IDs. Only for a workflow listed there as skipped that a criterion needs, run `target/debug/conductor workflow validate --dry-run <name>` from this worktree (`--input k=v` for required inputs), and put the run ID in `run_ids`.

## Tests

Run a targeted `cargo test -p <crate> <name>` only when it demonstrates a criterion that no command above shows.

## Release targets

- The PR must target the open `release/X.Y.Z` branch of its milestone (`git branch -r --list 'origin/release/*'`, `gh pr view --json milestone,baseRefName`). A PR for a release milestone that targets `main` is a `fail`.
- Linked issues are closed by `close-linked-issues.yml`. Do not close anything.

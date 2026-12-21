# Verify recipe — conductor-ai

What `verify-acceptance` runs to check a reviewed PR against its issue. Run only what shows the issue's behaviour. Run everything from this worktree.

Checks that come from CI: formatting, clippy, the workspace tests and workflow validation are required checks, which check-pr-ready confirmed passing or still running on the head. The run waits for any still running after verification and refuses on a failure, so do not re-run them. The pipeline fixture suite (CI's **Pipeline Scripts**) is not a required check, and its job reports success even when the path filter skipped every step, so read it with `.conductor/scripts/ci-check-result.sh` as **Pipeline changes** says.

## Build

- `cargo build --bin conductor`, and `cargo build --bin conductor-web` when `conductor-web/` changed.
- Use `target/debug/conductor` and `target/debug/conductor-web` from this worktree. Never the installed `conductor` in `~/.cargo/bin`, and never `install-cli.sh`, `cargo install` or `conductor dev reinstall`.

## Exercise what the issue names

- **CLI:** run the commands the issue names through `target/debug/conductor`.
- **MCP tools:** start `target/debug/conductor mcp serve` and drive it over stdio with JSON-RPC (`initialize`, then `tools/call`), or use the CLI equivalent when there is one.
- **Web:** start `target/debug/conductor-web` with `CONDUCTOR_PORT` set to a spare port (not 3000, and not a port already in use), hit the endpoints with `curl`, then kill it.
- **Validation:** when workflow validation changed, run `target/debug/conductor workflow validate` with the branch binary.

## Data safety

**A scratch home** is `CONDUCTOR_HOME` set to a temp dir **and** `CONDUCTOR_DB_PATH` unset. `CONDUCTOR_DB_PATH` wins over `CONDUCTOR_HOME`, and a run can inherit it set to the real database, so `CONDUCTOR_HOME` alone may still write there. Make one scratch dir (`mktemp -d`) and note its path. Each Bash call starts with the inherited environment again, so start every call that uses it with:

```
export CONDUCTOR_HOME=<scratch dir>; unset CONDUCTOR_DB_PATH
```

or run each command as `env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME=<scratch dir> target/debug/conductor …`. Before the first write, in that same environment, check that `echo "${CONDUCTOR_DB_PATH:-$CONDUCTOR_HOME/conductor.db}"` prints a path under the scratch dir. Don't check with a `conductor` command: opening a database migrates it.

- If the diff adds a migration under `conductor-core/src/db/migrations/` (`git diff --name-only` against the base branch lists them), every command runs in a scratch home, as above. Never run the branch's build against `~/.conductor`: it migrates the database and locks out the installed binaries.
- Use a scratch home for anything that writes, migration or not.
- Never touch real repos' worktrees or tickets, and never run a workflow that makes model calls.
- Never push to, or delete branches or tags on, the real GitHub remote. That includes indirect pushes such as `conductor worktree cleanup` and `conductor worktree delete`, which run `git push origin --delete`. A scratch repo or worktree used to exercise such commands gets a local bare repo as `origin` (`git init --bare "$(mktemp -d)"`, then `git remote set-url origin <it>`), registered in a scratch home. Reads of the real remote (`gh pr view`, `gh issue view`, `git fetch`) are fine.

## Pipeline changes

- A change under `.conductor/scripts/**`, `.conductor/tests/**`, `pipeline/**`, `scripts/release/**`, `.github/actions/**` or `.github/workflows/ci.yml` (the Pipeline Scripts path filter):
  1. **Full suite from CI.** Confirm `git rev-parse HEAD` equals `gh pr view --json headRefOid -q .headRefOid`, then run:
     ```
     .conductor/scripts/ci-check-result.sh "$(git rev-parse HEAD)" "Pipeline Scripts" "Run pipeline script tests"
     ```
     - `result=pass` (exit 0): record the check with `result: pass`, the output line as the excerpt and its `url` as `link`. Do **not** run the full `run.sh`.
     - `result=fail` (exit 1): record it as `fail` with the link. CI's suite failed on this head; don't try to outvote it with a local run.
     - `result=pending` (exit 3): CI is still running the suite on this head, usually because the run no longer waits for the checks before verifying. Do step 2 (the targeted fixtures) first. Then run the same `ci-check-result.sh` command again in a bounded loop that returns within about 9 minutes per call, and repeat that call until it gives `pass` or `fail`, or about 30 minutes have passed since the first read:
       ```
       for i in $(seq 1 16); do out=$(.conductor/scripts/ci-check-result.sh "$(git rev-parse HEAD)" "Pipeline Scripts" "Run pipeline script tests"); rc=$?; [ "$rc" = 3 ] && case "$out" in *result=pending*) sleep 30; continue ;; esac; break; done; echo "rc=$rc $out"
       ```
       Record `pass` or `fail` as above. Still pending after the wait, or any other answer, falls back to the case below.
     - `result=skipped` or `missing` (exit 3), still `pending` after the wait, or exit 2: CI gives no evidence for this head. Run the full `run.sh` locally as below, and say in its excerpt why CI wasn't used (skipped, missing, still pending after about 30 minutes, or the reader's error).
  2. **Targeted fixture files, always.** Run the fixture files that cover the issue's criteria and the diff: every changed `.conductor/tests/test-*.sh`, and for each changed script the test files that name it (`grep -l <script basename> .conductor/tests/test-*.sh`), for example `test-release-finish.sh` for `scripts/release/finish.sh`. Run them in one call, `bash .conductor/tests/run.sh <file> [<file> ...]`. When the set includes `test-verify-and-merge.sh` or more than about 3 files, start it detached as below, since it can outlive 10 minutes. Pass or fail comes from its `passed: N, failed: M` line, as for the full suite.
  3. Run the full local `run.sh` anyway when a criterion is about the suite as a whole (run.sh itself, its parallelism, the temp-leak checks).

  **Running `run.sh` locally** (the full suite, or a long targeted set): it takes more than 10 minutes on a developer machine, so never run it as one foreground call. Start it detached (add the file names after `run.sh` for a targeted set):
  ```
  log=$(mktemp "${TMPDIR:-/tmp}/run-sh.XXXXXX"); nohup bash .conductor/tests/run.sh > "$log" 2>&1 & echo "pid=$! log=$log"
  ```
  then repeat this poll (each call returns within about 9 minutes), with the PID and log it printed, until the run ends:
  ```
  for i in $(seq 1 50); do grep -qE '^passed: [0-9]+, failed: [0-9]+$' "$log" && break; kill -0 <pid> 2>/dev/null || break; sleep 10; done; grep -E '^(== |FAIL  |passed: )' "$log" | tail -n 20
  ```
  It passes when the log ends with `passed: N, failed: 0`; record that line as the excerpt. A `passed:` line with failures, or a process that exited without a `passed:` line, is a `fail`. If it has not finished after 45 minutes, kill it and record `incomplete`.
- A changed `.conductor/workflows/*.wf` or `conductor-core/templates/*.wft`: run `target/debug/conductor workflow validate --dry-run <name>` for each changed workflow from this worktree (`--input k=v` for required inputs). For a changed child workflow, smoke it and the workflows that call it, directly or through others, up to the top-level ones. Put each run ID in `run_ids`.

## Tests

Run a targeted `cargo test -p <crate> <name>` only when it demonstrates a criterion that no command above shows.

## Release targets

- The PR must target the open `release/X.Y.Z` branch of its milestone (`git branch -r --list 'origin/release/*'`, `gh pr view --json milestone,baseRefName`). A PR for a release milestone that targets `main` is a `fail`.
- Linked issues are closed by `close-linked-issues.yml`. Do not close anything.

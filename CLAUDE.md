# CLAUDE.md

Guidance for Claude Code in this repository: the commands, the rules and the conventions. Detail lives in the linked docs. Keep it that way: put new detail in the doc, and change this file only when a rule changes.

## Build, test and lint

```bash
cargo build                    # Build all crates
cargo build --release          # Release build
cargo build --bin conductor    # One binary: conductor or conductor-tui

# Progressive testing: only test what you touched (much faster dev loop)
cargo test -p conductor-core              # or conductor-base, conductor-verify, conductor-cli, conductor-tui, conductor-server
cargo test -p conductor-core --lib agent  # one module within a crate
cargo test -p conductor-core <test_name>  # a single test by name

cargo test --workspace         # Full suite: run before pushing

scripts/check-query-plans.sh   # Query plans of all SQL the tests run (CI gate): docs/development.md, "Query plan check"

cargo clippy --workspace --all-targets -- -D warnings  # Lint (CI gate)
cargo fmt --all                # Auto-format
cargo fmt --all --check        # Check formatting (CI gate)

# One-time setup: git hooks (pre-commit fmt check, pre-push workflow validation)
git config core.hooksPath .githooks
```

There is no Makefile or justfile. Each worktree has its own `target/`. Why not to share compiled crates with `sccache` (it slows rebuilds), and the pruning of the root scripts' shared target dir, are in [docs/development.md](docs/development.md#cargo-target-directories).

## Architecture

**Conductor** is a multi-repo orchestration tool: it manages git repos, worktrees, tickets and AI agent runs locally with SQLite. Layers, runkon crates, how a run executes and the database tables are in [docs/architecture.md](docs/architecture.md).

- **conductor-base:** library crate with the basic modules under core: errors, config, the database connection and migrations, git, `gh`. It uses no other conductor crate.
- **conductor-verify:** library crate with the code behind `conductor pipeline verify`, on top of conductor-base. What it needs from core is passed in as a `VerifyHost`.
- **conductor-core:** library crate with all domain logic. Everything else lives here. It re-exports the basic modules and verify, so the other crates use `conductor_core::` paths.
- **conductor-cli:** thin binary wrapping core with clap subcommands. The installed `conductor` is also the MCP server and the API server (`conductor server run`).
- **conductor-tui:** TUI binary using ratatui and crossterm.
- **conductor-server:** library crate with the axum API server, the `/api` routes and live events behind the iPhone app. It serves no pages.

The `runkon-*` workflow engine crates come from crates.io and live in [runkon/runkon](https://github.com/runkon/runkon).

**Library-first.** No daemon, no IPC and no async runtime in core. The binaries import `conductor-core` directly, and SQLite in WAL mode handles concurrency. All domain structs derive `Serialize`/`Deserialize`, so a daemon can be extracted later. Each action that the CLI, the MCP server or the API server offers has one function in `conductor-core` (or `runkon-ops`) that holds its rules and follow-ups, and the interfaces only call it ([One function for each action](docs/interfaces.md#one-function-for-each-action)).

**Managers.** Domain logic is organized into structs that take `&Connection` + `&Config`:

- `RepoManager`: CRUD for registered repos
- `WorktreeManager`: git worktree lifecycle (branch, create worktree, auto-install JS deps)
- `TicketSyncer`: upsert and list tickets, link them to worktrees
- `IssueSourceManager`: per-repo issue sources (GitHub, Jira)
- `AgentManager`: launch and stop Claude agents as PID-tracked headless subprocesses, track runs and events

**Errors.** `conductor-core` uses the `ConductorError` enum (`thiserror`) with a `Result<T>` alias. Binaries use `anyhow::Result`.

**External tools.** Git operations and GitHub sync are synchronous `std::process::Command` calls: `git branch` and `git worktree add/remove` for worktrees, `gh issue list` for tickets. `gh` must be installed and authenticated.

**Data.** `~/.conductor/` holds `conductor.db`, `config.toml` and `workspaces/<repo-slug>/<worktree-slug>/`. Versioned migrations are in `conductor-base/src/db_base/migrations/`.

## Rules that cause damage when broken

### Work in a worktree

**Always create a conductor worktree before starting any fix or feature.** Never make changes directly on `main` or in the primary working directory.

```bash
cargo run --bin conductor -- worktree create conductor-ai fix-800-snapshot-crash   # branch fix/800-snapshot-crash
cd ~/.conductor/workspaces/conductor-ai/fix-800-snapshot-crash
```

Do all work there: edits, builds, tests, commits, the push and the PR.

### Tests never touch the real conductor home

- A **new test binary** (a new `tests/*.rs` file or a new crate) must invoke `conductor_core::isolate_test_home!();` at the top level, which needs conductor-core's `test-helpers` feature, or it fails CI. In conductor-base and conductor-verify, which can't use core, the macro is `conductor_base::isolate_test_home!();`. A new integration test file of conductor-cli or conductor-server isn't one: it is a module of `tests/all/main.rs`, unless its tests need a process of their own.
- Code that **spawns a thread** which opens its own connection must pass the caller's database path down (`db::connection_db_path(conn)`, `Conductor::conn_db_path()`), never fall back to `config::db_path()`. Otherwise `cargo test` can migrate the developer's real database.
- **Test databases** come from `test_helpers::create_test_conn()` (in-memory) or, in a file, `test_helpers::TestDb`, never a `NamedTempFile`. A helper that returns a `TestDb` puts it first in the tuple. Only a test of the migrations themselves calls `migrations::run`.
- Tests that **spawn the `conductor` binary** use `conductor_cmd()` from `conductor-cli/tests/common/mod.rs`, which clears the environment, and set any variable they need explicitly.

Background: [Test isolation](docs/development.md#test-isolation).

### Schema compatibility

A binary refuses to open a database whose schema version is newer than it knows. That covers conductor's own schema and those of runkon-queue and runkon-pool, which keep tables in the same file with versions of their own. The first binary with a new migration that opens `~/.conductor/conductor.db` migrates it and locks out every older installed binary: the MCP server, TUI, API server and the `conductor` that workflow script steps call.

- **Never run a new-migration branch's build against the real home.** A branch that only moves to a runkon with a newer schema is one too. Use a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset ([it wins](docs/architecture.md#schema-compatibility)).
- Upgrade all installed binaries together.
- **Don't drop the unused tables and columns:** `conversations`, `agent_runs.conversation_id`, `agent_run_steps`, `agent_runs.plan`, `push_subscriptions`. Dropping `conversations` makes every insert into `agent_runs` fail. [Why each stays](docs/architecture.md#unused-tables-and-columns-that-stay).

### Never block the TUI main thread

The TUI renders on a single thread, so any synchronous blocking call freezes the UI. Blocking means anything in `conductor-core` that calls `std::process::Command` (all git operations, `gh`, dependency installs), large file reads (agent logs) and slow DB queries. The required pattern:

1. Clone `self.bg_tx` and the data the thread needs.
2. Show a non-dismissable `Modal::Progress`.
3. Do the work in `std::thread::spawn`, with its own database connection, and send an `Action::…Complete { result }`. Send errors back; don't `unwrap()`.
4. Handle that action on the main thread: clear the modal, then show the status message or `Modal::Error`.

Code and reference implementations: [docs/tui-threading.md](docs/tui-threading.md#diagram-3--canonical-blocking-op-handoff).

## CI

CI runs on PRs to `main` and `release/**`: **Format**, **Clippy**, **Test**, **Validate Workflows** (`conductor workflow validate --all --templates`) and **Pipeline Scripts** (`.conductor/tests/run.sh`). `Format`, `Clippy`, `Test`, `Validate Workflows`, `Schema Diagram Count` and `Schema Diagram Sync` must pass to merge. `main` takes PRs only, with linear history (squash or rebase). `v*` tags can't be moved or deleted. Path filters and rulesets: [CI and branch rules](docs/development.md#ci-and-branch-rules).

**Changes to the pipeline have extra checks** ([Pipeline changes](docs/development.md#pipeline-changes)):

- A change to `.conductor/scripts/*` needs `.conductor/tests/run.sh` to pass and a fixture case for any new decision logic.
- A change to a `.conductor/workflows/*.wf` file or a `conductor-core/templates/*.wft` template needs a passing `conductor workflow validate --dry-run <name>` of each changed workflow, and of the workflows that call it, with the run IDs in the PR description. The pipeline's verify step runs these smokes and fills the PR's `## Smokes` section. Run one by hand only for a workflow listed there as skipped, or for a PR the pipeline didn't open.

## Releases and milestones

Each release has a GitHub milestone and a `release/X.Y.Z` branch cut from `main`.

### Choosing the version

Decide when the milestone is next to start, and again if its contents change. Until then it has a name and no version ([Naming a milestone](docs/milestones.md#naming-a-milestone)).

- **Minor (0.X.0)** when any of these is true: it has a database migration; it removes or breaks something people, scripts or the iPhone app use (a command, route, config key, workflow input, or pipeline base file or hook); or it adds a feature worth its own headline in the release notes.
- **Patch (0.X.Y)** for everything else: fixes, docs, refactors, and small improvements to existing features, including a small new command or option that supports one.
- When unsure, use a patch, unless there is a migration or something breaks.
- If a ticket in a patch milestone turns out to need a migration, move the ticket to the next minor or renumber the milestone.

### Steps

Read [docs/milestones.md](docs/milestones.md) before starting a milestone or changing one (steps 1 and 2: the release branch, the queue, splitting and moving tickets), and [docs/releasing.md](docs/releasing.md) before doing any of steps 3 to 6.

The `release` workflow runs steps 3 to 5, with a person's approval at its gate before the merge, beside the queue: only unmerged queue items of the release branch stop it ([docs/releasing.md](docs/releasing.md#release-workflow)). `finish.sh` pauses the queue only around the install. The manual steps below stay the fallback.

The next milestone can be queued before the current release ships: `conductor queue add conductor-ai --milestone <next> --after-release <current>`. Its items wait, and once the current release's PR has merged and its tag is on `main`, the runner cuts and pushes `release/<next>` from `main` and starts them ([docs/queue.md](docs/queue.md#waiting-for-a-release-to-ship)).

1. **Per-issue PRs** target the release branch and are squash-merged, one issue per PR, with a written commit message. The `verify-and-merge` workflow does this for a reviewed PR.
2. **After each merge,** merge the release branch into the next open PR, build and test it, and let CI run again. Parallel PRs can break each other without a textual conflict. The milestone queue does the merge and build for the PRs it holds ([docs/queue.md](docs/queue.md#bringing-the-new-base-into-the-next-prs)).
3. **Smoke** `ticket-to-pr`, `iterate-pr` and `review-pr`, and the downstream repos (`scripts/release/smoke-downstream.sh`), with the binary built from the release branch. Try a migration against a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset.
4. **Release commit:** `scripts/release/bump.sh X.Y.Z` makes `release: X.Y.Z`, the last commit on the branch. It refuses a `[patch]` or a git dependency without a `tag` or `rev`. If a change must land after it, drop the release commit, merge the change and run `bump.sh` again (it prints the steps), then force-push the branch before the release PR merges. When `pipeline/base.toml` asks for a `min_conductor` raise, `bump.sh` makes it in the release commit; don't raise it by hand before the bump.
5. **Release PR:** `release/X.Y.Z` → `main`, **rebase-merged**. Its description becomes the release notes. The Release workflow then tags `vX.Y.Z`.
6. **Finish:** run `scripts/release/finish.sh X.Y.Z` from the main checkout, then do the manual steps it prints.
7. **On another machine or checkout,** run `./install-cli.sh` after pulling (an MCP server from 0.52.1 on switches to the new build by itself; reconnect an older one with `/mcp`), or, from this machine, run `scripts/release/upgrade-remote.sh <host>` (or `--all`) for each remote. `./restart.sh` only rebuilds the TUI.

### Pipeline base

The generic part of `.conductor/` (workflows, scripts, agents, prompts, schemas and tests) ships with each release as the **pipeline base**, which other repos pin in `.conductor/pipeline.toml`. `scripts/release/package-base.sh` packages it from `.conductor/`, using `pipeline/base.toml` (version, `exclude`) and the overlay in `pipeline/base-overrides/`. So a change under `.conductor/` usually reaches other repos. Four rules:

- Add a conductor-ai-specific file under those directories to `exclude` in `pipeline/base.toml`, along with the agents and scripts only it uses.
- Never name a step that isn't a reviewer `review-*` in `review-pr` or a reviewer hook: `aggregate-reviews.sh` finds reviewers by that name.
- A new pipeline piece goes in the language [the table](pipeline/README.md#which-language-a-piece-belongs-in) picks: Rust for mechanism, TOML for a policy choice, Python for a policy rule, short bash for glue. A bash script in `.conductor/scripts/` has at most 200 lines of code (`scripts/check-script-size.sh`); the longer ones of today are held to their limits in `scripts/script-size-limits.txt`, which are never raised.
- When a base script starts calling a new `conductor` subcommand, add a `Raise it to "X.Y.Z" with the X.Y.Z release: <reason>` comment line to `pipeline/base.toml` and leave `min_conductor` as it is. `bump.sh` makes the raise ([`min_conductor`](pipeline/README.md#the-oldest-conductor-a-base-runs-on-min_conductor)).

Read the matching section of [pipeline/README.md](pipeline/README.md) before changing the base or a repo's use of it:

- Contents and packaging: [what is in it](pipeline/README.md#what-is-in-it), [release](pipeline/README.md#release), [`min_conductor`](pipeline/README.md#the-oldest-conductor-a-base-runs-on-min_conductor)
- Using it: [pin, fetch and drift](pipeline/README.md#pin-and-fetch), [lookup order](pipeline/README.md#layered-resolution), [moving to a new version](pipeline/README.md#moving-to-a-new-base-version), [testing an unreleased base](pipeline/README.md#testing-an-unreleased-base), [fixture tests in a repo's CI](pipeline/README.md#running-the-repos-fixture-tests-in-ci)
- Per-repo settings: [models](pipeline/README.md#per-agent-model-overrides), [agent isolation](pipeline/README.md#agent-isolation), [prompt cache](pipeline/README.md#prompt-cache-lifetime), [review delivery, warnings and body sections](pipeline/README.md#review-delivery), [PRs a person merges](pipeline/README.md#prs-a-person-merges-queue-hold_merge), [a pool for a script step](pipeline/README.md#a-pool-for-a-script-step-step_pools), [more script extensions](pipeline/README.md#more-script-extensions-scripts-extensions), [giving the agent slot back during long tool calls](pipeline/README.md#giving-the-agent-slot-back-during-long-tool-calls-queue-give_back_slot_after), [`verify.toml`](pipeline/README.md#repo-configuration-conductorverifytoml)
- Extending it: [hooks](pipeline/README.md#hooks), [script overrides and `lib_path`](pipeline/README.md#scripts-and-libraries-in-overrides), [reviewer context](pipeline/README.md#repository-context-for-reviewers), [developer context](pipeline/README.md#repository-context-for-developers)

## Key conventions

- All record IDs are ULIDs (sortable, collision-resistant). All timestamps are ISO 8601 strings.
- **Worktree names set the branch prefix:** `feat-`, `fix-`, `bug-` (→ `fix/`), `release-`, `chore-`, `docs-`, `refactor-`, `test-`, `ci-` and `perf-` (`SLUG_PREFIXES` in `conductor-core/src/worktree/manager.rs`). Any other name gets `feat-` prepended: `bump-0223` becomes slug `feat-bump-0223` on branch `feat/bump-0223`. Name a release-commit worktree `chore-bump-XYZ`, because `release-X.Y.Z` collides with the release branch. Names may contain only letters, digits and `-`, `_`, `.`, `+`, `@`.
- **To start a run and watch it** from a session or script, run `conductor workflow run <wf> <repo> <worktree> --wait --json` as one background command. A target flag (`--pr`, `--repo`, `--workflow-run` or `--ticket`) can stand in for `<repo> <worktree>`, and inside a worktree both may be left out ([reference](docs/cli/workflow.md#conductor-workflow-run)). Its first stdout line is `{"run_id":"<id>"}`, then it waits and exits like `conductor workflow wait <id> --json` (0-4; 71 when usage admission refuses and no run exists). Don't copy a run ID from `--background` or `conductor_run_workflow` into a separate `workflow wait`.
- **A GitHub issue filed after the last ticket sync** isn't known to conductor yet. Run a full `conductor_sync_tickets` (syncing that single ticket fails) before passing its number as `ticket_id`.
- **Naming a new setting** in `pipeline.toml`, `verify.toml` or `config.toml`: follow [docs/setting-names.md](docs/setting-names.md).
- **Adding or changing an interface** (API, live event, MCP tool, command, `--json`, workflow language): design it first and show it in the ticket, by [docs/interfaces.md](docs/interfaces.md).
- JS dependency auto-install detects the package manager by lockfile: bun > pnpm > yarn > npm.
- **After changing a route, parameter or response** in `conductor-server`, run `cargo run --bin gen-api-docs` and commit `docs/api/` ([details](docs/development.md#generated-api-reference)).
- **After changing a command, argument or its help text** in `conductor-cli`, run `cargo run --bin gen-cli-docs` and commit `docs/cli/` ([details](docs/development.md#generated-cli-reference)).
- **After changing a type that reads `pipeline.toml`, `verify.toml` or `config.toml`** (or verify's `schema_model.rs`), run `cargo run --bin gen-config-schemas` and commit `docs/schemas/`; a new key goes into the all-keys fixture too ([details](docs/development.md#generated-settings-schemas)).
- **After changing a type of the merge check's facts or decision** (`pipeline::pr_facts`, `pipeline::pr_ready`), run `cargo run --bin gen-pipeline-types` and commit `pipeline/*.schema.json` and `.conductor/scripts/pr_ready_types.py` ([details](docs/development.md#generated-types-of-the-merge-check)).
- Ticket upserts use `ON CONFLICT DO UPDATE` on `(repo_id, source_type, source_id)` for idempotency.

## Further reading

- Direction: [docs/DIRECTION.md](docs/DIRECTION.md). History: [docs/VISION.md](docs/VISION.md), [docs/AUTONOMOUS-SDLC.md](docs/AUTONOMOUS-SDLC.md)
- Current priorities: https://github.com/devinrosen/conductor-ai/issues?q=is%3Aopen+label%3Aroadmap
- Workflow engine design: [docs/workflow/engine.md](docs/workflow/engine.md)
- Workflow language reference, for `.wf` authors and reviewers: [docs/workflow/language.md](docs/workflow/language.md). Update it and the Workflow Semantics brief together.
- Notification hooks: [docs/notification-hooks.md](docs/notification-hooks.md)

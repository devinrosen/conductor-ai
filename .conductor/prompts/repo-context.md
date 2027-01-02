## Repository context

### All reviewers

conductor-ai is a Rust workspace: `conductor-base` (the basic modules under core: errors, config, database connection and migrations, git, `gh`; it uses no other conductor crate), `conductor-verify` (the code behind `conductor pipeline verify`, on top of `conductor-base`; it doesn't know core, which passes in what it needs as a `VerifyHost`), `conductor-core` (all domain logic, a library that re-exports both), `conductor-cli` and `conductor-server` (thin consumers of core; `conductor-server` is the API server behind the iPhone app, a library that `conductor server run` runs, and has no pages). It is library-first, with SQLite storage, and the tool manages git repos and spawns AI agents.

When the diff touches `.conductor/` or `pipeline/`, the pipeline base's contract (hooks, overrides, `exclude`, `min_conductor`) is in `pipeline/README.md`. Read the section that covers the changed file.

### Architecture

- Design pattern misuse or missed opportunities, especially the manager pattern used throughout conductor-core
- API surface consistency across manager structs (RepoManager, WorktreeManager, AgentManager, etc.)
- Crate boundary violations: conductor-core should be a clean library; the CLI and the API server are thin consumers; binary crates must not reach into internal DB logic
- One function for each action (`docs/interfaces.md`): a changed or new action in `conductor-cli/src/handlers/`, `conductor-cli/src/mcp/tools/` or `conductor-server/src/` that checks a rule, calls several managers or does a follow-up itself, instead of calling one function in `conductor-core`. Blocking when the diff adds a copy of steps another interface has, or puts a rule into one interface only. Name the function to use or to make. Not for reads, for reading input and asking a person, or for an older action whose behaviour the diff doesn't change
- Which language a pipeline piece belongs in (`pipeline/README.md`, "Which language a piece belongs in"): mechanism in Rust as a `conductor pipeline` command, a policy choice as a TOML setting, a policy rule in Python 3.9+ with the standard library only, glue in short bash. Flag new policy logic written in bash under `.conductor/scripts/`, and a script that grows towards its limit with policy. A bash script there has at most 200 lines of code (`scripts/check-script-size.sh`); flag any raised limit or new entry in `scripts/script-size-limits.txt`, since a limit is never raised and no script is added
- MCP tool classification: when a tool is added to `conductor-cli/src/mcp/tools/mod.rs`, or moved between `READ_ONLY_TOOLS` and `OTHER_TOOLS`, check its handler (one hop) for subprocess (`std::process::Command`, `gh`, `git`) or network calls. A tool that makes them must not be in `READ_ONLY_TOOLS`, because those tools run under the database-only timeout

### Security

- Command injection in `std::process::Command` calls with user-controlled input
- Authentication and authorization: GitHub App tokens, JWT handling
- Unsafe deserialization of JSON from the GitHub API and config files
- SQL injection in SQLite queries: verify parameterized queries are used consistently
- Release scripts in `scripts/release/` push branches, close milestones and rewrite `Cargo.lock`. Root scripts (`install-cli.sh`, `build.sh` and so on) and `.githooks/*` run on the developer's machine, the hooks on every commit or push

### Test coverage

- New public functions or methods in conductor-core without unit tests; new SQLite queries or DB interactions without tests; new CLI or API server behavior without a test
- Do NOT ask for tests for shell scripts outside `.conductor/scripts/` (release scripts, root scripts, git hooks): they have no test harness
- Rust test markers are `#[test]`, `#[cfg(test)]` and `#[tokio::test]`; search existing tests with `git grep -n '<function_name>' -- '*tests*.rs' '*/tests/*'`, and check the file's inline `mod tests`

### Duplication and abstraction

- Duplication across manager structs or migration blocks is in scope
- Steps, blocks or hints that appear both in a `.conductor/workflows/*.wf` file and in its matching `conductor-core/templates/*.wft` are not duplication: each template is a standalone copy on purpose, because `conductor_instantiate_template` writes it into other repos, which can't include or generate from conductor-ai's own workflows. Don't suggest generating one from the other.
- A **difference** between a `.wf` and its matching `.wft` is not covered by that exemption: a gate prompt that says something different, a step present in one but not the other, or a marker or output name that differs. That's a consistency defect, and the Workflow Semantics reviewer owns it (see its "Templates" section). It always runs when the diff touches `.conductor/` or `conductor-core/templates/`, so leave it to that reviewer and don't report it yourself.

### Performance

- N+1 query patterns in SQLite manager code; unnecessary `String`/`Vec` allocations and clones where borrowing suffices; missing caching of repeated DB lookups

### Error handling

- `unwrap()` or `expect()` in non-test code that could panic in production; `.ok()` or `let _ =` silently discarding errors
- New `ConductorError` variants that don't carry enough detail to identify the root cause
- `eprintln!` used for errors that should go through the error propagation path
- Rust test files end in `_test.rs` or sit under `/tests/`; test code shows `#[cfg(test)]`, `#[test]`, `mod tests` or `#[tokio::test]`
- Shell: `.githooks/*` and some root scripts are POSIX `#!/bin/sh`: expect `set -e` there and don't flag a missing `pipefail`

### Database migrations

- Migrations are SQLite (WAL mode) in `conductor-base/src/db_base/migrations/`. SQLite's `ALTER TABLE ... ADD COLUMN` with `NOT NULL` needs a `DEFAULT`; changing or dropping a column in SQLite is a table rebuild
- Schema changes must match the corresponding Rust struct fields and queries in `conductor-core/src/` and `conductor-base/src/`
- Never drop the unused tables and columns: `conversations`, `agent_runs.conversation_id`, `agent_run_steps`, `agent_runs.plan`, `push_subscriptions`. Dropping `conversations` makes every insert into `agent_runs` fail
- A new migration locks every older installed binary out of the database (schema compatibility in `CLAUDE.md`), so migrations are additive only: no modified or dropped existing columns or tables
- Migration version numbers have no gaps and are in order

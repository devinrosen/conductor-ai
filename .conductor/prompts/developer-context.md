## Developer context

### Conventions to read first

Read `CLAUDE.md` at the repository root before writing code. It holds the architecture, the threading rule, the testing rules, the CI gates and the short release steps. Then read what the change touches:

- `.conductor/` or `pipeline/`: the matching section of `pipeline/README.md` (what ships to other repos, hooks, overrides, `exclude`, `min_conductor`) and *Pipeline changes* in `docs/development.md`.
- `scripts/release/` or the release process: `docs/releasing.md`.
- Milestones, release branches or per-issue PR rules: `docs/milestones.md`.
- Tests that need more than the rules in `CLAUDE.md`: *Test isolation* in `docs/development.md`.
- An action of the CLI, the MCP server or the API server, new or changed: *One function for each action* in `docs/interfaces.md`. The plan names the function, says which interfaces call it, and which copies of the steps go.

### Which language a piece of the pipeline belongs in

Pick the language before writing a pipeline piece, by its kind ([pipeline/README.md](pipeline/README.md#which-language-a-piece-belongs-in)):

- Mechanism (it just has to work, and no team would want it different): Rust, a `conductor pipeline` command.
- Policy, a choice (another team may want another value): a setting in TOML.
- Policy, a rule (another team may want to decide differently): Python 3.9 or later, standard library only.
- Glue (runs a tool and reports the result): short bash.

A bash script in `.conductor/scripts/` may have at most 200 lines of code, not counting blank and comment-only lines; `scripts/check-script-size.sh` fails a longer one. The longer scripts of today are in `scripts/script-size-limits.txt`, each with a limit that is never raised. Don't raise a limit or add a script to that list: when a listed script would go over its limit, move a part of it to Python, a TOML setting or a `conductor pipeline` command, and say so in the plan. When a change takes a listed script to 200 or less, take it off the list.

### Commit subjects

A commit subject is a conventional commit line ending in `(#<ticket number>)`: `<type>(<scope>): <imperative summary> (#<ticket number>)`, for example `fix(flow): match resumed steps by occurrence within an iteration (#108)`. A commit made to address review findings ends in `(review)` instead, as the address-reviews brief says.

### Commands not to run

Do NOT run `cargo build`, `cargo test`, `cargo nextest`, `cargo clippy`, or `cargo fmt`. The verify step runs the build, tests, clippy and fmt as a script, keeping cargo's output out of your context window. If a plan or ticket lists cargo commands as a "definition of done", ignore them; verify owns that work. Exception: the fix-verify brief may list check commands from `.conductor/verify.toml`; that agent runs those, as its brief says. Exception: the commands of the plan's `measurements` (a time, a size, a benchmark the PR must show); the implement and take-measurements briefs run those, and only those, after the last code change, as their briefs say.

### Formatting and lint

The lint-fix agent may run these, and only these:

- `cargo fmt --all` fixes formatting; `cargo fmt --all --check` re-checks it.
- Reproduce a failing clippy check with the exact `Command:` the prior context gives. Don't substitute a broader or narrower one: `cargo clippy -p <crate>` builds the crate without the features other workspace members turn on, so it can fail (for example on a test that needs a feature) where `cargo clippy --workspace` passes.
- Never run `cargo build` (any profile) or `cargo test` / `cargo nextest` (any variant).
- To validate a workflow, fall back to `cargo run --bin conductor -- workflow validate <name> --path .` if the installed `conductor` fails.

### Reviews

The conductor review swarm posts a single body-only PR review (no inline review threads). Findings flow through workflow context, not GitHub's review-comment API.

### Examples

A FLOW_OUTPUT context lists the files and crates you modified, so the verify step can scope its test commands:

`Modified: conductor-core/src/workflow/coordinator.rs, conductor-core/src/agent/manager/mod.rs (crates: conductor-core)`

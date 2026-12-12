# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Test Commands

```bash
cargo build                    # Build all crates
cargo build --release          # Release build

# Progressive testing — only test what you touched (much faster dev loop)
cargo test -p conductor-core          # touched core logic
cargo test -p conductor-tui           # touched TUI
cargo test -p conductor-web           # touched web backend
cargo test -p conductor-core --lib agent  # specific module within a crate
cargo test -p conductor-core <test_name>  # single test by name

# Full suite — run before pushing (matches CI)
cargo test --workspace

cargo clippy -- -D warnings    # Lint (CI enforces -D warnings)
cargo fmt --all                # Auto-format
cargo fmt --all --check        # Check formatting (CI gate)
cargo build --bin conductor     # Build CLI only
cargo build --bin conductor-tui # Build TUI only
cargo build --bin conductor-web # Build web UI (requires frontend built first)

# Web frontend (must be built before cargo build --bin conductor-web)
cd conductor-web/frontend && bun install && bun run build
```

No Makefile/justfile — use `cargo` directly.

# One-time dev setup: enable git hooks (pre-commit fmt check + pre-push E2E tests)
git config core.hooksPath .githooks

# Playwright E2E tests run automatically on push when conductor-web files change.
# To skip: SKIP_E2E=1 git push
# To run manually: cd conductor-web/frontend && bun run test:e2e

### Cross-worktree build cache (recommended)

Each conductor worktree gets its own `target/` (Cargo default), so parallel
worktrees don't fight over a build lock — but they redundantly recompile the
same crates. Wire up `sccache` once per machine to share compiled artifacts
across worktrees while keeping per-worktree `target/` for linking:

```bash
brew install sccache

# Make it apply to every cargo invocation, in every shell, without polluting env.
mkdir -p ~/.cargo
cat >> ~/.cargo/config.toml <<'EOF'
[build]
rustc-wrapper = "sccache"
incremental = false
EOF

sccache --show-stats   # after a cargo clean + build, "Cache misses" > 0
```

`incremental = false` is required: sccache classifies incremental builds as
non-cacheable (the incremental cache state isn't deterministic), so without
this every invocation shows up as `Non-cacheable calls` and nothing is stored.
Cost is small — the cross-worktree cache more than pays for the lost
intra-worktree incremental speedup.

The first worktree pays full compile cost; subsequent worktrees pull unchanged
crates from cache. A worktree's own `target/` still grows per-worktree (linker
output) and is cleaned up automatically when conductor deletes the worktree;
the shared `~/.conductor/cargo-target` below is not.

### Shared target-dir prune

`build.sh`, `restart.sh`, `install-cli.sh`, `install-web.sh` and `trace.sh`
share `CARGO_TARGET_DIR=~/.conductor/cargo-target`. Before it builds,
`build.sh` (and so `restart.sh`) runs `scripts/prune-cargo-target.sh`, which
deletes `debug/` build units (a crate build's `deps`, `build`, `.fingerprint`
and `incremental` entries, grouped by cargo's hash) untouched for 14 days and
prints how many it removed and the space freed. It never touches `release/`
or the top-level binaries, and it skips while a cargo build holds
`debug/.cargo-lock` (without perl, while any cargo process runs). A failed
prune never fails the build. `CONDUCTOR_CARGO_PRUNE_DAYS=N` sets the age, and
`CONDUCTOR_CARGO_PRUNE_DAYS=0` turns the prune off. Run it by hand with
`--dry-run`, `--days N` or `--target-dir DIR` (#3685).

## Architecture

**Conductor** is a multi-repo orchestration tool: manages git repos, worktrees, tickets, and AI agent runs locally with SQLite.

### Workspace Layout

Conductor crates in a Cargo workspace (the `runkon-*` engine crates are now consumed from crates.io and live in their own [runkon/runkon](https://github.com/runkon/runkon) repo):

- **conductor-core** — Library crate with all domain logic. Everything lives here.
- **conductor-cli** — Thin binary wrapping core with clap subcommands.
- **conductor-tui** — TUI binary using ratatui + crossterm.
- **conductor-web** — Web UI binary using axum + React (Vite + Tailwind frontend embedded via `rust_embed`).
- **conductor-desktop** — Native macOS desktop app using Tauri v2 (wraps conductor-web).

### Library-First (v1)

No daemon, no IPC, no async runtime. CLI and TUI import `conductor-core` directly. SQLite WAL mode handles concurrency. Designed for future daemon extraction in v2 (all domain structs already derive `Serialize`/`Deserialize`).

### Manager Pattern

Domain logic is organized into manager structs that take `&Connection` + `&Config`:
- `RepoManager` — CRUD for registered repos
- `WorktreeManager` — Git worktree lifecycle (branch, create worktree, auto-install JS deps)
- `TicketSyncer` — Upsert/list tickets, link to worktrees
- `IssueSourceManager` — Configure per-repo issue sources (GitHub, Jira)
- `AgentManager` — Launch/stop Claude agents via PID-based headless subprocess, track runs and events

### Error Handling

- `conductor-core`: Custom `ConductorError` enum via `thiserror`, with `Result<T>` type alias
- Binaries: `anyhow::Result` for one-shot error reporting

### Git & External Tools

All git operations and GitHub sync use `std::process::Command` (synchronous subprocess calls):
- Worktree ops: `git branch`, `git worktree add/remove`
- GitHub sync: `gh issue list` (requires `gh` CLI installed and authed)

### Database

SQLite at `~/.conductor/conductor.db` with WAL mode, foreign keys on, 5s busy timeout. Schema managed via versioned migrations in `conductor-core/src/db/migrations/`. Key tables by domain:
- **Repos/worktrees:** `repos`, `repo_issue_sources`, `worktrees`
- **Tickets:** `tickets`, `ticket_labels`, `ticket_dependencies`
- **Agent runs:** `agent_runs`, `agent_run_events`, `agent_created_issues`, `conversations`
- **Workflows:** `workflow_runs`, `workflow_run_steps`, `workflow_run_step_fan_out_items`
- **Queue:** `queue_items` (the machine-wide milestone queue: one live item per ticket, ordered by `position`), `queue_runner` (one row: the runner's PID, heartbeat, stop request, admission hold and last error)
- **Misc:** `notification_log`, `push_subscriptions`, `usage_readings`

**Schema compatibility:** a binary refuses to open a database whose schema version is newer than it knows. So the first binary built from a branch with a new migration that opens `~/.conductor/conductor.db` migrates it and locks out every older installed binary: the MCP server, TUI, web and the `conductor` that workflow script steps call. Upgrade them together (see **Releases and milestones**), and never run a new-migration branch's build against the real home.

### Data Directory

```
~/.conductor/
├── conductor.db
├── config.toml
└── workspaces/<repo-slug>/<worktree-slug>/
```

## CI & Branch Rules

GitHub Actions runs on PRs to `main` (`.github/workflows/ci.yml`):
- **Format** — `cargo fmt --all --check`
- **Clippy** — `cargo clippy --workspace --all-targets -- -D warnings`
- **Test** — `cargo test --workspace`
- **Pipeline Scripts** — `.conductor/tests/run.sh`, fixture tests for `.conductor/scripts/*`; also covers `scripts/release/bump.sh`, `package-base.sh` and `smoke-downstream.sh`, and runs the packaged pipeline base's own fixture tests (`test-pipeline-base.sh`); runs when `.conductor/scripts/**`, `.conductor/tests/**`, `pipeline/**`, `scripts/release/**`, `scripts/prune-cargo-target.sh`, `.github/actions/**` or the `pipeline verify-config` sources change and reports success when skipped; it builds conductor first, for `vc_load` (#3705); it also runs the `fetch-pipeline-base` action against release 0.25.1 as a smoke

Branch ruleset on `main`: PRs required, linear history (squash/rebase only), `Clippy`, `Test` and `Validate Workflows` must pass. Branch ruleset on `release/**`: `Clippy`, `Test` and `Validate Workflows` must pass to merge a PR, no deletion or force push; repo admins may bypass, because the branch's creation and its `release:` bump commit are pushed directly. `Validate Workflows` runs `conductor workflow validate --all --templates` and reports success when its path filter skips it. Tag ruleset: `v*` tags cannot be deleted or overwritten.

### Tests never touch the real conductor home

Every test binary sets `CONDUCTOR_HOME` to its own temp dir before `main` runs, through `conductor_core::isolate_test_home!()`, and under nextest `conductor_dir()` panics when `CONDUCTOR_HOME` is unset. A **new** test binary (a new `tests/*.rs` file or a new crate) must invoke `conductor_core::isolate_test_home!();` at the top level, which needs conductor-core's `test-helpers` feature, or it fails CI. Code that spawns a thread which opens its own connection must pass the caller's database path down (`db::connection_db_path(conn)`, `Conductor::conn_db_path()`), never fall back to `config::db_path()`: before this was enforced, such threads made `cargo test` migrate the developer's real database (#3171, #3175).

Test databases come from `test_helpers::create_test_conn()` (in-memory) and `test_helpers::open_test_db_file(path)` (a fresh temp file). Both copy a per-build migrated template kept in the system temp dir (never under `CONDUCTOR_HOME`, so nextest's per-test processes share it) instead of running every migration. A test of the migrations themselves calls `migrations::run` on a fresh connection.

Tests that spawn the `conductor` binary build the command with `conductor_cmd()` from `conductor-cli/tests/common/mod.rs`. It clears the environment and pins `PATH` to `/usr/bin:/bin`, so output doesn't depend on which tools (`gh`, `tmux`, `claude`) or variables (`TMUX`, `CLAUDE_PID`, `CONDUCTOR_DB_PATH`) the developer has. A test that needs a variable sets it explicitly. Without this, #3235 passed locally and failed only in CI.

## Releases and milestones

Each release has a GitHub milestone and a `release/X.Y.Z` branch cut from `main`.

- **Per-issue PRs** target the release branch and are squash-merged, one issue per PR, with a written commit message (not the default list of commits). A reviewed per-issue PR can be verified against its issue and squash-merged with the `verify-and-merge` workflow ([docs/workflow/verify-and-merge.md](docs/workflow/verify-and-merge.md)).
- **Parallel PRs can conflict without a textual conflict.** GitHub's mergeability check doesn't compile anything. After one PR merges into the release branch, merge the release branch into the next PR, build and test it, and let CI run again before merging. Two PRs that each add the same constant, or one that adds a struct field another's test doesn't set, both show as cleanly mergeable.
- **Script changes need `.conductor/tests/run.sh` to pass.** A change to `.conductor/scripts/*` also adds a fixture case for any new decision logic (see `.conductor/tests/README.md`).
- **Pipeline changes need a smoke run.** A PR that changes a `.conductor/workflows/*.wf` file or a workflow template (`conductor-core/templates/*.wft`) needs a passing `conductor workflow validate --dry-run <name>` of each changed workflow before merge, run from the PR's worktree (`--input k=v` for required inputs), with its run ID in the PR description. For a changed child workflow, smoke the child and the workflows that call it. The command runs the static checks, then starts a recorded engine dry run that skips every script step, auto-approves gates and cancels at the first agent step, so it makes no model calls and has no side effects. The pipeline runs these smokes for you (#3453): `verify.sh`, which ticket-to-pr, iterate-pr and quick-fix-pr run through `verify.wf`, runs the smoke of each changed workflow and of each workflow that calls one, directly or through another workflow, when the diff changes a `.wf` or `.wft` file. A failing smoke fails verify, and the PR body's `## Smokes` section lists each workflow, its result and its run ID (iterate-pr and quick-fix-pr update it after a push). Run a smoke by hand only for a workflow the section lists as skipped (a required input with no value) or a PR the pipeline didn't open.
- **Smoke before releasing.** Before the release commit, smoke-start `ticket-to-pr`, `iterate-pr` and `review-pr` on the release branch with `conductor workflow validate --dry-run <name>` (`--input ticket_id=…` as needed), using the binary built from that branch. Then smoke the downstream repos against the release branch's base: `CONDUCTOR_BIN=<that binary> scripts/release/smoke-downstream.sh` packages the base from the branch, unpacks it and runs `conductor pipeline smoke`, which runs `validate --all` and the dry-run smokes in a throwaway worktree of each registered repo that pins a base, against that package, and exits 1 on any failure; fix a failure before the release commit (#3594). If the release adds a migration, run it against a scratch `CONDUCTOR_HOME`, not the real home.
- **Release commit:** the last commit on the release branch is `release: X.Y.Z`, made with `scripts/release/bump.sh X.Y.Z`. It bumps `[workspace.package] version` in `Cargo.toml`, `plugin/.claude-plugin/plugin.json` (`plugin_tests` fails when the two differ) **and** `pipeline/base.toml` (the pipeline base's version, see **Pipeline base**), runs `cargo update -w --offline`, and fails if `Cargo.lock` changes anything beyond the workspace crates' own versions. It then commits only those four files (`Cargo.toml`, `Cargo.lock`, `plugin.json`, `base.toml`) as `release: X.Y.Z` and checks the commit's subject and files. It refuses to start when anything is staged. It prints `git push origin HEAD:release/X.Y.Z` without running it. `--no-commit` stops before the commit and prints the commit command. When a change must land after the release commit, merge it, then run `scripts/release/bump.sh --remake X.Y.Z`: with every version file already at X.Y.Z and an earlier `release: X.Y.Z` in the history, it adds an empty `release: X.Y.Z` commit on top, so the release commit is the last again with no revert and no force push; `finish.sh` and the Release workflow use the newest one (if the release PR's rebase-merge ever drops the empty commit, run the Release workflow by hand with `workflow_dispatch`).
- **Pipeline base:** the generic part of `.conductor/` (everything under `workflows`, `scripts`, `agents`, `prompts`, `schemas` and `tests` except the conductor-ai-specific paths in `pipeline/base.toml`'s `exclude`) ships with each release as `conductor-pipeline-base-X.Y.Z.tar.gz` plus a `.sha256`, built by `scripts/release/package-base.sh X.Y.Z <outdir>` ([pipeline/README.md](pipeline/README.md)). The Release workflow packages it before it tags and attaches both files; it fails if `pipeline/base.toml`'s version isn't X.Y.Z. An optional `min_conductor = "X.Y.Z"` in `pipeline/base.toml` (never above its `version`; `package-base.sh` fails otherwise) reaches the packaged manifest, `.conductor/pipeline-base.toml`, and the installed conductor refuses a base that needs a newer conductor with one message naming both versions and `./install-cli.sh` / `finish.sh`: at a run's start, child run, resume and pin-follow, in `workflow validate` and its `--dry-run` smokes, in `pipeline fetch` (after caching the base) and in `pipeline bump` (before the worktree); there is no bash fallback ([pipeline/README.md](pipeline/README.md#the-oldest-conductor-a-base-runs-on-min_conductor), #3704). A repo pins a version in `.conductor/pipeline.toml` (`base = "X.Y.Z"`), `conductor pipeline fetch` caches it in `~/.conductor/pipeline-base/<version>/` after a checksum check, and `conductor pipeline drift` compares with the pinned base by default (`--since <X.Y.Z>` marks the overrides whose base copy changed since that version). `conductor pipeline bump <X.Y.Z> --repo <slug>` (MCP `conductor_pipeline_bump`) moves a registered repo to a newer base in one step: a worktree, the new pin, deletion of repo files identical to the new base or unchanged copies of the old one (`--keep-stale` keeps those; a deleted path named under `.github/` is a warning), `validate --all` and the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr`, `quick-fix-pr` and `verify-and-merge` (without `--ticket` the ticket smokes use the repo's most recent known ticket, #3643), then a PR listing what it deleted, the overrides kept (those whose base copy changed since the old pin first, marked with the base's diff, #3639), `## Smokes` and the release notes of each version skipped; a failed check stops before the commit ([pipeline/README.md](pipeline/README.md#moving-to-a-new-base-version)). The packaged base must pass its own tests, so a kept test must not use an excluded script. A run looks each workflow, child workflow, script, agent, prompt snippet and schema up in the worktree, then the repo, then the pinned base's cache, fetches the base on first use, and records the base version, its SHA-256 and the repo files shadowing base files on the run's `workflow_runs` row (migration 098); child runs and resumes rebuild from that recorded version, never from `pipeline.toml` (except that a run follows its worktree's own pin when one first appears or names a newer version than the run's base, recording the new base and logging the switch; an older pin or a pin in the registered checkout changes nothing, #3618, #3663), and `conductor workflow validate` and its `--dry-run` smokes use the same order. The worktree's and repo's own files are still read live (#3145). `CONDUCTOR_PIPELINE_BASE_DIR=<dir>` (or `conductor workflow validate --base-dir <dir>`, which sets it) replaces the pinned base with an unpacked `package-base.sh` output, whatever version a repo pins, with no download and no release checksum; a run records the manifest's version and a hash of the unpacked tree, so a resume needs the same directory, and a repo without a pin is unaffected; `conductor pipeline smoke --base-dir <dir>` runs the validate and dry-run smokes of every pinned registered repo against it, and `scripts/release/smoke-downstream.sh` builds the package from a branch and calls it ([pipeline/README.md](pipeline/README.md#testing-an-unreleased-base), #3594). `[models]` in `pipeline.toml` (for example `implement = "claude-sonnet-5-5"`), or `[repos.<slug>.models]` in the user's `~/.conductor/config.toml` (which wins), sets one agent's model without overriding its brief; a run-level `--model` wins over both, the tables are read live at each agent step, `workflow validate` warns on a key no workflow calls, and `pipeline drift` lists the overrides without counting them as drift ([pipeline/README.md](pipeline/README.md#per-agent-model-overrides), #3646). Agent runs (and their plan-generation call) launch isolated from the user's Claude setup, with `--strict-mcp-config --setting-sources project` and `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` (no MCP servers, user plugins, user settings or auto-memory; the project's settings and CLAUDE.md stay); `[agents] isolate = false` in `pipeline.toml`, or `[repos.<slug>] isolate_agents` in `~/.conductor/config.toml` (which wins), turns it off for a repo ([pipeline/README.md](pipeline/README.md#agent-isolation), #3729). Workflow agent steps that are short get `FORCE_PROMPT_CACHING_5M=1`, so Claude Code writes the five-minute prompt cache instead of the one-hour one; the lifetime is, highest first, `[repos.<slug>] short_agent_cache` in `~/.conductor/config.toml`, `[agents] short_cache = false` in `pipeline.toml` (every step on one hour), the agent's `[cache_ttl]` entry in `pipeline.toml`, the brief's `cache_ttl: 5m | 1h` frontmatter, then the role (reviewer five minutes, actor one hour), and any read error keeps one hour ([pipeline/README.md](pipeline/README.md#prompt-cache-lifetime), #3730). `[review] delivery = "comment"` in `pipeline.toml` makes `submit-review.sh` post the review as a marked PR issue comment and fold the earlier ones instead of a formal review (the default, `"review"`), for a repo whose reviews come from the PR author's own identity; the review readers go through `lib-review-delivery.sh`, which returns either kind in the REST review shape ([pipeline/README.md](pipeline/README.md#review-delivery), #3626). `[review] warnings_block = false` stops warning findings from blocking approval: `aggregate-reviews.sh` moves them to `nonblocking_warnings` and `submit-review.sh` lists them in a "Warnings (not blocking)" section and, unless `FILE_OFF_DIFF` is `false`, files each as a `conductor-review-warning` issue; critical findings and unreadable reviewers still block ([pipeline/README.md](pipeline/README.md#warnings-that-dont-block), #3722). The base `submit-review.sh` also writes the review body sections aperture once overrode it for (#3665): a skipped-reviewers section with a partial or Incomplete heading (it re-runs the detect-* scripts; an Incomplete review never approves, its payload has `incomplete: true` and `check-pr-ready.sh` refuses it), a `**Scope:**` line and a "Since the last review" list (from fetch-previous-round's entry in `PRIOR_CONTEXTS`), switched off by `[review] skipped_reviewers`, `coverage` and `since_last_review = false`, plus notes for off-diff findings on the PR's own lines (never filed); a repo adds its own sections with a `.conductor/scripts/review-body-sections.sh` hook (found through `lib_path`, output inserted before the findings, `<!--` defused, a failure only warns) ([pipeline/README.md](pipeline/README.md#review-body-sections)). review-pr's `pipeline-notice` step computes the self-review notice and pin-change section (`lib-review-notice.sh`) and passes them to `submit-review` as `REVIEW_NOTICE` / `REVIEW_NOTICE_WITHHOLD`, so an overriding `submit-review.sh` keeps them by appending the text and not approving while the flag is `"true"` (#3641). Files under `pipeline/base-overrides/<dir>/` replace or add the matching `.conductor/<dir>/` path in the package; that is how the base ships a neutral `prompts/repo-context.md`, the per-repo reviewer context (one section per reviewer) while conductor-ai keeps its own and a neutral `prompts/developer-context.md`, the per-repo developer context (commit subjects, commands not to run, conventions to read first, how reviews are posted) that the nine developer agents load with `with`, so a repo overrides that file instead of the briefs (#3601). Adding a conductor-ai-specific file under those directories means adding it to `exclude`. That includes a conductor-ai-specific workflow, with the agents and scripts only it uses; `test-pipeline-base.sh` fails when a base workflow refers to a file the base lacks (outside an optional call). The base's `ticket-to-pr`, `iterate-pr`, `quick-fix-pr` and `review-pr` have optional hook points (`hook-before-push`, `hook-after-pr-opened` (right after the PR opens, before review; `hook-after-pr` runs at the end of `ticket-to-pr`), `hook-after-pr`, `hook-after-iterate`, `hook-before-review` (inputs `base_branch`, `scope`, `since`), `hook-reviewers`, each `call workflow … { optional = true }`) that a repo fills with its own workflow of that name (the non-review hooks get the caller values, PR, verify result, review verdict and whether the run created the PR (`pr_created`, #3629), from a `hook-context` step, listed in [pipeline/README.md](pipeline/README.md#caller-values), #3620); the base ships none, and conductor-ai's own (`hook-before-push.wf`, `hook-reviewers.wf`) are in `exclude`, so those four workflows are pure base ([pipeline/README.md](pipeline/README.md#hooks)). A repo's CI gets its pinned base with `.github/actions/fetch-pipeline-base` and runs its own fixture tests with `tests/run.sh --repo .` ([pipeline/README.md](pipeline/README.md#running-the-repos-fixture-tests-in-ci)). Script steps get `CONDUCTOR_PIPELINE_REPO` and `CONDUCTOR_PIPELINE_BASE` (the repo's and the base cache's `.conductor`), and scripts load sibling libraries and scripts through `lib_path` (`lib-path.sh`: own folder, then repo, then base), so a repo override needs no library copies ([pipeline/README.md](pipeline/README.md#scripts-and-libraries-in-overrides)). Per-repo settings of `verify.sh`, `validate-workflows.sh`, `smoke-workflows.sh`, `analyze-lint.sh`, `fmt-fix.sh` and `detect-file-types.sh` (crates, per-crate nextest features, clippy flags, the conductor command, the templates directory, the pre-build, smoke inputs, a path-to-crate test mapping, or, under `[commands]`, the build, test, lint and fix commands that replace cargo for another toolchain, #3625, and in `[review]` the code extensions, file names and whether it decides from the full PR diff, #3628, or a deny-list mode, `code = "all-except"` with `not_code_extensions` / `not_code_globs`, and `include_conductor`, #3664) live in `.conductor/verify.toml`, read by `lib-verify-config.sh` (#3569), whose `vc_load` evals the output of `conductor pipeline verify-config --format sh` (#3705: real TOML, parsed and validated in conductor-core's `pipeline::verify_config`, so it needs conductor 0.29.0 or later; `VERIFY_CONFIG_CONDUCTOR` overrides the parser command, and `.conductor/tests/run.sh` sets it to a real binary), and which checks `verify.sh` runs and which workflows it smokes come from `conductor pipeline verify-plan` (#3706, conductor-core's `pipeline::verify_plan`; a conductor without it checks everything); `aggregate-reviews.sh` and `hook-context.sh` are wrappers around `conductor pipeline review-state` and `conductor pipeline hook-context` (#3707, conductor-core's `pipeline::review_state` and `pipeline::hook_context`, typed models with golden tests of the old jq output; an older conductor fails the review closed and passes empty hook values), and `squash-merge.sh`, `pr-body.sh` and `update-pr-smokes.sh` keep their gh calls and get the squash commit message and the PR body (and its `## Smokes` splice) from `conductor pipeline commit-message` and `conductor pipeline pr-body` (#3708, conductor-core's `pipeline::commit_message` and `pipeline::pr_body`, golden tests of the old jq/awk output; an older conductor merges nothing and opens the PR with a `--fill` body), and every such call goes through `lib-pipeline-conductor.sh` (`VERIFY_CONFIG_CONDUCTOR`, then the installed `conductor`); conductor-ai's reproduces its four crates, `test-helpers`, `cargo run` conductor, `conductor-core/templates` and the frontend build, and a config error fails the scripts ([pipeline/README.md](pipeline/README.md#repo-configuration-conductorverifytoml)). `aggregate-reviews.sh` finds reviewers by the `review-*` step-name convention, so never name a non-reviewer step `review-*` in `review-pr` or a reviewer hook.
- **Release PR:** `release/X.Y.Z` → `main`. Its description becomes the GitHub release notes, so write it as the notes, following the previous release's format. Put text meant only for this PR (the rebase-merge instruction and the like) between `<!-- release-pr-only -->` and `<!-- /release-pr-only -->`; `conductor pipeline bump` drops that section, and the known merge-instruction and footer lines, when it quotes the notes in another repo's PR. **Rebase-merge** it, so each issue's commit lands on `main` individually. The Release workflow (`.github/workflows/release.yml`) tags `vX.Y.Z` when a `release: ` commit reaches `main`.
- **After the release PR merges:** run `scripts/release/finish.sh X.Y.Z` from the main checkout (on `main`, no uncommitted changes). It pulls main first and re-runs itself when the pull changed `finish.sh`, so the release's own script changes take effect (finishing a release whose predecessor's script lacks this: `git pull --ff-only origin main` first). It waits for the Release workflow and verifies the `vX.Y.Z` tag and GitHub release, closes the `X.Y.Z` milestone (not if it still has open issues), fast-forwards each later unreleased `release/*` branch that has no commits of its own (and says which ones need main merged in instead), checks the release has the pipeline base assets, runs `./install-cli.sh`, then `./install-web.sh` (builds the frontend, needs bun, and installs `conductor-web`; a failure is listed as left over), reports each running `conductor-web` that predates the install (`conductor dev processes` marks it stale) as a manual restart step with its PID, tmux pane or tty, and reason, and signals nothing, then `conductor pipeline fetch X.Y.Z` (a missing asset or failed fetch is listed as left over), updates the conductor plugin (`claude plugin marketplace update conductor-ai`, `claude plugin update conductor@conductor-ai`) and checks it is at `X.Y.Z`, then prints what is left by hand (restart Claude Code or `/mcp`, and any stale `conductor-web` restarts; these don't make it exit 1). A missing `claude` or a failed update is listed as left over and the script exits 1. `--dry-run` shows the actions without taking them.
- **After pulling a release** (`finish.sh` does this for the release it finishes; on another checkout or machine do it by hand): run `./install-cli.sh` (`./install-cli.sh --web` also builds the frontend and installs `conductor-web`; restart a running web server afterwards, `conductor dev processes` flags it as stale), then reconnect the conductor MCP server (`/mcp`) to pick up new MCP tools. Runs started through MCP (`conductor_run_workflow`, `conductor_resume_run`) execute in their own process on the installed binary, so they use the new build without a reconnect and survive one. The installed `conductor` in `~/.cargo/bin` is also the MCP server, and `./restart.sh` only rebuilds and launches the TUI, warning when the installed CLI is stale. `conductor dev reinstall` does the same from an installed 0.17.1 or later, and `conductor dev processes` lists running processes on an older build.

## Project Context

- **Vision & motivation:** [docs/VISION.md](docs/VISION.md)
- **Autonomous SDLC vision:** [docs/AUTONOMOUS-SDLC.md](docs/AUTONOMOUS-SDLC.md)
- **Current priorities:** https://github.com/devinrosen/conductor-ai/issues?q=is%3Aopen+label%3Aroadmap
- **Workflow engine design:** [docs/workflow/engine.md](docs/workflow/engine.md)
- **Workflow language reference** (semantics for `.wf` authors and reviewers; update it, and the Workflow Semantics brief, together): [docs/workflow/language.md](docs/workflow/language.md)
- **Notification hooks reference:** [docs/notification-hooks.md](docs/notification-hooks.md)

## TUI Threading Rule

> Visual reference: [docs/tui-threading.md](docs/tui-threading.md)

**Never call blocking operations on the TUI main thread.** The TUI renders on a single thread — any synchronous blocking call (git, network, file I/O, subprocess) freezes the UI completely.

**What counts as blocking:** anything in `conductor-core` that calls `std::process::Command` (all git ops, `gh` CLI, dep installs), large file reads (agent logs), or slow DB queries.

**The required pattern:**

```rust
// 1. Capture data needed by the thread
let tx = self.bg_tx.clone();
let repo_slug = repo_slug.clone();

// 2. Show a non-dismissable progress modal
self.state.modal = Modal::Progress { message: "Pushing branch…".into() };

// 3. Do the work off-thread
std::thread::spawn(move || {
    let db = open_database(&db_path()).unwrap();
    let config = Config::load().unwrap();
    let result = WorktreeManager::new(&db, &config).push(&repo_slug, &wt_slug);
    let _ = tx.send(Action::PushComplete { result: result.map_err(|e| e.to_string()) });
});

// 4. Handle the result action back on the main thread
Action::PushComplete { result } => {
    self.state.modal = Modal::None;
    match result {
        Ok(msg) => self.state.status_message = Some(msg),
        Err(e)  => self.state.modal = Modal::Error { message: e },
    }
}
```

Reference implementations already using this pattern correctly:
- `has_merged_pr()` check before worktree delete (`conductor-tui/src/app/crud_operations.rs`)
- Workflow execution (`conductor-tui/src/app/workflow_management.rs` — `spawn_workflow_in_background`)
- Workflow resume (`conductor-tui/src/app/workflow_management.rs` — `handle_resume_workflow`)
- PR fetch background task (`conductor-tui/src/background.rs`)

## Worktree Workflow (REQUIRED)

**Always create a conductor worktree before starting any fix or feature.** Never make changes directly on `main` or in the primary working directory.

```bash
# Create a worktree (branch auto-normalizes: feat- → feat/, fix- → fix/)
cargo run --bin conductor -- worktree create conductor-ai <name>
# e.g. cargo run --bin conductor -- worktree create conductor-ai fix-800-snapshot-crash
#      cargo run --bin conductor -- worktree create conductor-ai feat-801-new-thing

# Worktree lands at:
~/.conductor/workspaces/conductor-ai/<name>/
```

Do all work — edits, builds, tests, commits — inside the worktree directory. Push and create the PR from there.

```bash
cd ~/.conductor/workspaces/conductor-ai/<name>
# ... make changes, run cargo test -p <affected-crate>, cargo fmt --all ...
git add <files> && git commit -m "..."
git push -u origin <branch>
gh pr create ...
```

## Key Conventions

- All record IDs are ULIDs (sortable, collision-resistant)
- All timestamps are ISO 8601 strings
- Worktree branch naming maps a fixed list of name prefixes to branch prefixes: `feat-`, `fix-`, `bug-` (→ `fix/`), `release-`, `chore-`, `docs-`, `refactor-`, `test-`, `ci-` and `perf-` (`SLUG_PREFIXES` in `conductor-core/src/worktree/manager.rs`). Any other name gets `feat-` prepended: `bump-0223` becomes slug `feat-bump-0223` on branch `feat/bump-0223`. A worktree named `release-X.Y.Z` maps to the `release/X.Y.Z` branch and collides with the release branch; name a release-commit worktree `chore-bump-XYZ` (branch `chore/bump-XYZ`). Names may contain only letters, digits and `-`, `_`, `.`, `/`, `+`, `@`; `worktree create` refuses any other character (#3773)
- To start a run and watch it from a session or script, run `conductor workflow run <wf> … --wait --json` as one background command: its first stdout line is `{"run_id":"<id>"}`, then it waits and exits like `conductor workflow wait <id> --json` (0-4; 71 when usage admission refuses and no run exists). Don't copy a run ID from `--background` or `conductor_run_workflow` into a separate `workflow wait` (#3690)
- A GitHub issue filed after the last ticket sync isn't known to conductor yet: run a full `conductor_sync_tickets` (syncing that single ticket fails) before passing its number as `ticket_id`
- JS dep auto-install detects package manager via lockfile: bun > pnpm > yarn > npm
- Ticket upserts use `ON CONFLICT DO UPDATE` on `(repo_id, source_type, source_id)` for idempotency

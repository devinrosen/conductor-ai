# Development Guide

## One-time setup

```bash
# Enable git hooks (pre-commit fmt check + pre-push workflow validation)
git config core.hooksPath .githooks
```

## Build & test

```bash
cargo build                     # Build all crates
cargo build --release           # Release build
cargo build --bin conductor     # Build CLI only
cargo build --bin conductor-tui # Build TUI only

cargo test                      # Run all tests
cargo test --lib github         # Run specific module tests
cargo test -p conductor-core    # Test a single crate

cargo clippy -- -D warnings     # Lint (CI enforces -D warnings)
cargo fmt --all                 # Auto-format
cargo fmt --all --check         # Check formatting (CI gate)
```

Builds and tests write only line tables (`debug = "line-tables-only"` under `[profile.dev]` in the workspace `Cargo.toml`, which the `test` profile inherits). That is enough for a backtrace to name file and line, and makes the build faster and the `target/` folder much smaller. Release builds keep their default. For full debug information, for a debugger:

```bash
CARGO_PROFILE_DEV_DEBUG=full cargo build   # or cargo test
```

The other setting rebuilds everything, and the next build without it rebuilds again.

## Rust and nextest versions

CI and every machine use the same pinned Rust, and at least the same cargo-nextest, so a commit that passes clippy, the format check and the tests in one place passes in the other.

| Tool | Pinned in | What it does |
|---|---|---|
| Rust, with clippy and rustfmt | [`rust-toolchain.toml`](../rust-toolchain.toml) | rustup uses exactly this version for every `cargo` and `rustc` call in the checkout, also from `install-cli.sh`, `build.sh` and `restart.sh` |
| cargo-nextest | `nextest-version` in [`.config/nextest.toml`](../.config/nextest.toml) | an older nextest stops, a newer one runs; `ci.yml` installs exactly this version |

conductor-core's `tool_versions` tests fail when `ci.yml` installs another nextest version, or when one of its steps selects a Rust toolchain. `RUSTUP_TOOLCHAIN` and `cargo +<version>` override the Rust pin, so don't set them for a check that has to match CI.

**Updating a machine:**

- **Rust:** nothing to do. rustup fetches the pinned version at the first `cargo` call in the checkout.
- **nextest:** run `cargo install cargo-nextest --locked`. Until then an old one exits with 92 and a message like "this repository requires nextest version 0.9.152, but the current version is 0.9.133". verify fails with that message too. It falls back to `cargo test` only where nextest isn't installed.

**Raising the versions** is a PR of its own; a release doesn't do it.

1. Change `channel` in `rust-toolchain.toml`, and `nextest-version` in `.config/nextest.toml` together with every `tool: nextest@…` in `ci.yml`.
2. For a newer nextest, check that the pinned `taiki-e/install-action` knows that version. If it doesn't, move its pin in the same PR.
3. Fix the new lints and formatting in the same PR.
4. Update nextest on every machine that runs verify, before verify runs on the PR.

## Cargo target directories

Each worktree has its own `target/` (Cargo's default), so parallel worktrees don't fight over a build lock. The cost is that each one compiles the same crates from nothing once; after that, cargo's incremental builds keep its rebuilds fast. Sharing compiled crates with sccache saves little of that first build and slows every rebuild (below). A worktree's `target/` is deleted with the worktree.

The queue runner, the runs it starts and every detached run (`workflow run --background`, the MCP server's launches) never inherit `CARGO_TARGET_DIR` or `CARGO_BUILD_TARGET_DIR`, so a shell that exports one can't make parallel runs build in one folder; `conductor queue run` says so on stderr when one was set. A script step or `.conductor/verify.toml` that sets one for its own command still can, and so can `target-dir` in a cargo config file. A workflow run in the calling process keeps them.

### Sharing compiled crates with sccache

Don't set it up. Use cargo's defaults: no `rustc-wrapper`, incremental on. sccache can't cache incremental builds, so it needs `incremental = false`, and then every rebuild after a change compiles the whole changed crate and every crate that depends on it again.

Measured at v0.52.0, `cargo test --workspace --no-run --features conductor-core/test-helpers`, in seconds:

| Setup | | Ryzen 5 5600G, 6 cores, WSL2 | M4 Pro, 12 cores |
|---|---|---|---|
| No sccache, incremental | from nothing | 268 | 84 |
| | after a one-line change in `conductor-core/src/queue/mod.rs` | 64, 82 | 17, 15 |
| sccache, `incremental = false` | from nothing, empty cache | 242 | 81, 79 |
| | from nothing in a second checkout, filled cache | 222 | 75 |
| | after the same change | 177, 179 | 59, 59, 58 |

A filled cache saves a new worktree 46 s on the first computer and 9 s on the second. Every rebuild after a change then takes 2 to 4 times as long, and a worktree is rebuilt many times.

sccache could still pay on a machine that does many builds from nothing and few rebuilds, such as throwaway checkouts that each build once.

**Undoing the old setup:**

1. Remove `rustc-wrapper = "sccache"` and `incremental = false` from `[build]` in `~/.cargo/config.toml`. Remove the `[build]` table too if that leaves it empty.
2. Check that your shell profile doesn't export `RUSTC_WRAPPER`, which sets the wrapper as well.

Existing `target/` directories can stay. The first build in each recompiles once, because the settings changed, and later builds are incremental.

### What a change compiles

`scripts/measure-rebuild.py COMMIT` clones a commit, builds the tests once, then appends one line to a file and builds again (`cargo test --workspace --no-run --features conductor-core/test-helpers`), twice per edit.

**0.52.1 against 0.52.2,** the release that merged the integration test programs and split off conductor-base and conductor-verify. Measured on an M4 Pro, 12 cores, with nothing else building, in the order 0.52.1, 0.52.2, 0.52.2, 0.52.1. Seconds of all four builds of each edit:

| edit in | 0.52.1 | 0.52.2 | mean |
|---|---|---|---|
| `text_util.rs` (conductor-base) | 16.7, 14.7, 17.8, 15.9 | 11.6, 11.4, 12.2, 11.6 | 16.3 → 11.7 (28% less) |
| `verify_run/mod.rs` (conductor-verify) | 14.2, 14.1, 14.3, 14.8 | 10.8, 11.1, 11.0, 10.9 | 14.4 → 11.0 (24% less) |
| `queue/mod.rs` (conductor-core) | 22.1, 22.8, 21.7, 21.8 | 16.9, 16.9, 16.7, 17.0 | 22.1 → 16.9 (24% less) |
| nothing: the first build | 75, 73 | 64, 65 | 74 → 64.5 (13% less) |

In 0.52.1 all three files are in conductor-core. To measure it again, add `conductor-core/src/text_util.rs` to the script's `EDITS`.

**The split of conductor-verify alone,** before (`337dc3b8`) and after (`baa42423`), with the 1-minute load average just before each build:

| edit in | before: s (load) | after: s (load) |
|---|---|---|
| `conductor-base/src/text_util.rs` | 16.5 (17.2), 14.3 (15.5) | 13.5 (8.0), 12.7 (8.1) |
| conductor-verify (`verify_run/mod.rs`; in conductor-core before) | 12.5 (13.9), 12.1 (14.2) | 11.9 (8.5), 11.7 (7.8) |
| `conductor-core/src/queue/mod.rs` | 18.7 (12.6), 18.2 (9.7) | 17.9 (9.6), 17.9 (8.8) |

Other builds were going during the "before" run (load 10 to 17, against 8 to 10 after), so its times are too high: read differences of 1 s or less as noise, and don't compare these times with the first table's.

What cargo compiles, from the `Compiling` lines of the second build of each edit:

- Edit in conductor-base: before conductor-base, conductor-core, conductor-server, conductor-tui, conductor-cli; after the same with conductor-verify added.
- Edit in conductor-verify: conductor-verify, conductor-core, conductor-server, conductor-tui, conductor-cli. **conductor-base isn't compiled again.** Before the split the same edit compiled conductor-core, conductor-server, conductor-tui and conductor-cli.
- Edit in `queue`: conductor-core, conductor-server, conductor-tui, conductor-cli, before and after.

The ten slowest pieces of `--timings` (seconds each; pieces run side by side, so they don't add up to the total). Edit in conductor-verify, after the split:

| s | piece |
|---|---|
| 8.0 | conductor-core unit tests |
| 3.6 | conductor-server unit tests |
| 3.2 | conductor-core library |
| 2.9 | conductor-cli tests of bin `conductor` |
| 2.6 | conductor-cli bin `conductor` |
| 2.4 | conductor-server test program `all` |
| 2.2 | conductor-tui tests of bin `conductor-tui` |
| 2.1 | conductor-server library |
| 1.8 | conductor-cli test program `all` |
| 1.6 | conductor-tui bin `conductor-tui` |

Edit in `queue` (after; before is within 0.5 s of it for every piece except conductor-core's library at 5.7 and its unit tests at 12.0):

| s | piece |
|---|---|
| 11.9 | conductor-core unit tests |
| 5.8 | conductor-server unit tests |
| 5.4 | conductor-core library |
| 4.5 | conductor-cli tests of bin `conductor` |
| 3.9 | conductor-cli bin `conductor` |
| 3.5 | conductor-server library |
| 3.3 | conductor-server test program `all` |
| 2.3 | conductor-tui tests of bin `conductor-tui` |
| 2.1 | conductor-tui bin `conductor-tui` |
| 2.0 | conductor-cli test program `all` |

Edit in conductor-base, after: conductor-core unit tests 8.3, conductor-server unit tests 3.6, conductor-core library 3.4, conductor-cli tests of bin `conductor` 3.1, conductor-server test program `all` 2.6, conductor-tui tests 2.5, conductor-cli bin 2.5, conductor-tui bin 2.2, conductor-server library 1.9, conductor-tui unit tests 1.7.

**What the table says:**

- 0.52.2 takes about a quarter off a rebuild. The split of conductor-verify is a small part of it. What each of the other changes saved wasn't measured.
- Moving verify out of conductor-core saved little: about 0.5 s on an edit in verify's own code. Only about 21,000 of conductor-core's 306,000 lines left, and what is slow is not conductor-core's library (3 s) but its unit tests (8 s) and what links on top of it: conductor-server, conductor-cli and conductor-tui, which are compiled again after every change in conductor-core. Together those pieces take more than the crate itself.
- An edit in `queue` is the slowest of the three and the split didn't change it, because queue stays in conductor-core.
- Splitting off the queue and the workflow code, about half of what is left, would make an edit in either compile a smaller crate, but the crates above still link again, and conductor-core's unit tests would still be the largest piece for whatever stays. Expect a saving of a few seconds per edit, not a halving. It pays only if the new crates also stop conductor-cli, conductor-server and conductor-tui from being compiled again, which they won't while those depend on conductor-core, which re-exports everything.

### The scripts' shared target directory

`build.sh`, `restart.sh`, `install-cli.sh` and `trace.sh` share `CARGO_TARGET_DIR=~/.conductor/cargo-target`, unless the variable is already set. Deleting a worktree doesn't clean it. Builds that run these scripts at the same time, from different checkouts, wait for each other's lock and overwrite the same binaries in `debug/`.

Before it builds, `build.sh` (and so `restart.sh`) runs `scripts/prune-cargo-target.sh`:

- **Deletes** `debug/` build units untouched for 14 days, and prints how many it removed and the space freed. A unit is one crate build's `deps`, `build`, `.fingerprint` and `incremental` entries, grouped by cargo's hash.
- **Never touches** `release/` or the top-level binaries.
- **Skips** while a cargo build holds `debug/.cargo-lock` (without perl, while any cargo process runs).
- **Never fails the build** when the prune itself fails.

`CONDUCTOR_CARGO_PRUNE_DAYS=N` sets the age, and `0` turns the prune off. Run it by hand with `--dry-run`, `--days N` or `--target-dir DIR`.

## Building on an unreleased runkon

Each runkon milestone is tried in conductor before runkon publishes it: conductor builds on runkon's `release/X.Y.Z-alpha` branch, so that a gap conductor finds is fixed in runkon first. The `paired-start` workflow starts it, and `paired-release` ends it once runkon publishes.

**Starting it** is `paired-start`, in a worktree cut from `main`:

```bash
conductor worktree create conductor-ai chore-paired-start-<host version> --from main
conductor workflow run paired-start conductor-ai chore-paired-start-<host version> \
  --input library_version=X.Y.Z-alpha --input host_version=<host version>
```

Scripts do every step, and an agent runs only when something breaks:

1. **Check**, read-only: both milestones are open, conductor's says `Pairs with runkon X.Y.Z-alpha`, every issue of runkon's milestone blocks a conductor issue of it or needs no host (labelled `no-host-use` or `umbrella`, or closed as not planned) (the check `paired-release` makes too), and `main` has no `[patch.crates-io]`. It lists every reason before it refuses.
2. **Branches:** `release/X.Y.Z-alpha` in runkon and `release/<host version>` in conductor, from `main`, when missing. The worktree's base becomes conductor's release branch.
3. **Switch:** the `[patch.crates-io]` section and `runkon-test-support` on the branch, as below. `Cargo.lock` is edited by hand, because `cargo update -p` for runkon's crates also moves unrelated ones (`windows-sys` and `socket2` for 0.45.0): only the `runkon-*` entries change, and `cargo metadata --locked` must accept the result. A package a runkon crate on the branch newly needs may be added; any other change refuses.
4. **Compile:** `cargo clippy --workspace --all-targets --locked -- -D warnings`, in the `compute` pool, with a scratch `CONDUCTOR_HOME` and `CONDUCTOR_DB_PATH` unset. `--all-targets` builds the tests too, so changed runkon types show up in one round.
5. **Fix,** only after a failed compile: an agent gets the errors, runkon's changelog fragments and the blocked-by links, changes only what runkon's changes need, refuses what conductor can't store yet with a message naming the ticket, and implements a new store method in conductor's wrapper. At most three rounds, then the run stops for a person.
6. **Generated files:** `docs/api/` and `docs/cli/` are regenerated.
7. **Database:** a copy of the live database is opened with the new build in a scratch home, and the schema versions, `quick_check` and the row counts of runs, steps, queue items and tickets are compared. The live database is only read.
8. **PR** into `release/<host version>`, whose description has the runkon commit, each raised schema version, what an agent changed and why, and the database check.
9. **CI:** after a failure an agent gets the failed logs and commits a fix, updating a golden file that runkon's change moved and listing it: at most two rounds.
10. **Gate:** a person approves the merge; the prompt says whether an agent changed code, how many lines, each raised schema version and each golden file. The PR is squash-merged at exactly the approved head; a head that moved asks again.
11. **Queue:** it syncs both repos' tickets and prints `conductor queue add conductor-ai --base release/<host version> #…` for the milestone's open issues, in the order of their blocked-by links, without umbrella and queued issues. It queues nothing.

A resume goes on where it stopped and reuses the branches, the switch commit and the PR. When CI still fails after the agent's two rounds, or clippy after its three, the run stops: fix it in the worktree, commit without pushing, and resume (from CI, with `--from-step paired-start-pr`, which pushes and waits again). When `release/<host version>` already takes runkon from its branch, only step 11 is left. A dry run (`--input dry_run=true`) does steps 1, 3 and 4 in the worktree, with no branch, commit, push or PR.

By hand, as the fallback:

- Add a `[patch.crates-io]` section to the root `Cargo.toml` that takes every `runkon-*` crate conductor uses from `https://github.com/runkon/runkon`, branch `release/X.Y.Z-alpha`. Point the dev-dependency `runkon-test-support`, which isn't on crates.io, at the same branch in `conductor-core/Cargo.toml`.
- Leave the version requirements as they are: the branch's crates keep the previous version until runkon's release commit.
- Change only the `runkon-*` entries of `Cargo.lock` (source the branch's head commit, no checksum), not with `cargo update -p`, and check that no other package moved.

**While it lasts:**

- **`Cargo.lock` pins the commit,** so every build uses the same one until someone moves it. To move the pin when a part merges into the branch:
  1. Run `cargo update -p runkon-queue` (or another runkon crate).
  2. Check that every `runkon-*` entry in `Cargo.lock` names the same commit, and that no other crate moved.
  3. Run the full suite (`cargo test --workspace`).
  4. Commit `Cargo.lock`, with the code the newer commit needs.
- **To add a runkon crate that conductor doesn't use yet,** give it a line in `[patch.crates-io]` like the others, and add its package entry to `Cargo.lock` by hand, at the commit the other `runkon-*` entries name. Cargo would lock the head of the branch for it instead, and can move unrelated crates.
- **Never run such a build against the real home.** The branch can have migrations of runkon's own tables, and conductor's migration of the workflow tables to match, and the installed binaries then refuse the database. Use a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset ([queue.md](queue.md#running-a-build-from-a-branch-with-a-new-migration), [Schema compatibility](architecture.md#schema-compatibility)). Before such a branch merges, check a copy of a real database backup with its build in a scratch home. A debug build refuses to migrate the real database ([Schema compatibility](architecture.md#schema-compatibility)), but a release build doesn't.
- **A gap found in runkon** is filed there, in the milestone of the branch.
- **No release can be cut meanwhile:** `scripts/release/bump.sh` refuses a `[patch]` section ([releasing.md](releasing.md)).

**Ending it** is part of the [paired release](releasing.md#paired-release), `conductor workflow run paired-release`: it validates the branch, has runkon publish `X.Y.Z-alpha`, and merges a PR that moves conductor to the published crates. By hand, as the fallback, once runkon has published `X.Y.Z-alpha`:

- Remove the `[patch.crates-io]` section and raise every `runkon-*` requirement to `X.Y.Z-alpha`.
- Pin `runkon-test-support` to the tag `runkon-flow-vX.Y.Z-alpha` (`bump.sh` accepts a git dependency with a `tag` or `rev`).
- Check that `Cargo.lock` takes every published `runkon-*` crate from crates.io at one version, and that no other crate moved. A second copy of a `runkon-*` crate from the tag, which `runkon-test-support` brings in by path (such as `runkon-sql-check`), is fine when it is at that version and the lock also has the crate from crates.io at it.
- Keep this section: only the patch goes.

## CI and branch rules

GitHub Actions runs `.github/workflows/ci.yml` on PRs to `main` and `release/**`. Each job has a path filter and reports success, or is skipped, when the PR changes nothing it covers. The jobs that use Rust or nextest print their versions in the `Rust version` and `nextest version` steps ([Rust and nextest versions](#rust-and-nextest-versions)). Every job in `.github/workflows/` sets `timeout-minutes`, so a hung job stops long before GitHub's default of 6 hours.

| Job | What it runs |
|---|---|
| **Detect Changes** | the path filters; uploads the base commit of the PR's merge commit as the `ci-base` artifact |
| **Format** | `cargo fmt --all --check` |
| **Clippy** | `cargo clippy --workspace --all-targets -- -D warnings` |
| **Test Build** | `cargo nextest archive` for the changed crates and the crates that depend on them, uploaded as the `nextest-archive` artifact, and the `check-query-plans` binary; with no crate selected it uploads nothing and the partitions skip. Both are built, like every dev build, with [line tables only](#build--test), which keeps the archive small: a failed test's backtrace still names file and line |
| **Test (1/3)**, **Test (2/3)**, **Test (3/3)** | the tests in three partitions: `cargo nextest run --profile ci --archive-file … --workspace-remap . --partition hash:N/3` from that archive on a checkout of the same commit, with the [test time limit](#test-time-limit); with `TMPDIR` set to an empty folder, and fails when a test left a database's `-wal` or `-shm` file in it ([A database file for a test](#a-database-file-for-a-test)); records the SQL the tests run and uploads it as `sql-records-N`, and the JUnit results as `test-results-N` |
| **Query Plans** | `check-query-plans` over the SQL every partition recorded ([Query plan check](#query-plan-check)); skipped when a partition fails. Not a required check of its own: Test waits for it |
| **Test** | the required check: passes only when Detect Changes and Test Build succeeded, and all three partitions and Query Plans succeeded or were skipped. Before that it joins the partitions' results into the `passed-tests` artifact (`scripts/passed-tests.py`), also after a failure |
| **Validate Workflows** | `conductor workflow validate --all --templates` |
| **Pipeline Build** | `cargo build --workspace`, with its `ran: cargo build --workspace` step, then uploads the `conductor` binary as the `pipeline-conductor` artifact (kept 1 day). It runs when the `pipeline_scripts` or the `pipeline_base` filter matches |
| **Pipeline Scripts (1/2)**, **Pipeline Scripts (2/2)** | `.conductor/tests/run.sh --part N/2` (every file, in two parts; verify runs only the affected ones), with the `conductor` binary of Pipeline Build as `VERIFY_CONFIG_CONDUCTOR`, which `vc_load` needs, and nextest installed for `test-nextest-limit.sh`. They build nothing. Part 1 also runs the checks that run once: the `mypy` check of the merge check's rules and the `fetch-pipeline-base` action against release 0.25.1, as a smoke |
| **Pipeline Scripts** | (its verdict is the composite action `.github/actions/pipeline-verdict`, shared with Pipeline Base; the parts share `.github/actions/pipeline-part-setup`) passes only when Detect Changes succeeded and Pipeline Build and both parts succeeded or were skipped, then has the `ran: pipeline script tests` step. Not a required check, but a failure of its `ran:` step stops the merge (#4780) |
| **Pipeline Base (1/2)**, **Pipeline Base (2/2)** | `.conductor/tests/run.sh test-pipeline-base.sh` with `PIPELINE_BASE_FULL=1` and `PIPELINE_BASE_PART=N/2`, with the same setup as the Pipeline Scripts parts: part N of the packaged base's own fixture tests, run standalone |
| **Pipeline Base** | decides for its parts as Pipeline Scripts does, then has the `ran: pipeline base tests` step. Not a required check, but a failure of its `ran:` step stops the merge (#4780) |
| **Schema Diagram Count**, **Schema Diagram Sync** | on a change to a migration, the diagram or its generator, that `docs/diagrams/database-schema.mmd` is up to date (`cargo run --bin gen-schema-diagram`). Both are required checks (see the rulesets below) |

**Pipeline Scripts** holds the fixture tests for `.conductor/scripts/*`, `scripts/release/bump.sh`, `package-base.sh`, `smoke-downstream.sh` and `upgrade-remote.sh`, and `test-pipeline-base.sh`'s fast cases: packaging the base, its excludes and checksum, and the static checks that every base workflow reference resolves and that no test kept in the base exercises an excluded path. With `PIPELINE_BASE_FULL` unset there, it skips the nested case that runs the packaged base's whole fixture suite standalone and prints a `SKIP` line for it. It runs when one of these changes: `.config/**`, `rust-toolchain.toml`, `.conductor/scripts/**`, `.conductor/tests/**`, `pipeline/**`, `scripts/release/**`, `scripts/prune-cargo-target.sh`, `scripts/check-private-names.sh`, `scripts/check-test-leftovers.sh`, `scripts/check-script-size.sh`, `scripts/script-size-limits.txt`, `scripts/passed-tests.py`, `docs/interfaces.md`, `.conductor/prompts/developer-context.md`, `.conductor/prompts/repo-context.md`, `.github/actions/**`, `ci.yml`, or the sources of `conductor pipeline verify-config` and `verify-plan`.

**Pipeline Base** runs that nested case, which takes about 10 minutes on one runner, in two parts (#4772): each part runs `test-pipeline-base.sh` with `PIPELINE_BASE_PART=N/2`, which the file passes on to the nested run as `run.sh --part N/2` (without it the nested run is whole), and the file's fast cases again, which take seconds. A release takes its result from there and runs it on the machine only when CI didn't ([What runs where](releasing.md#what-runs-where)). It runs when the `pipeline_base` filter matches: `.conductor/**`, `pipeline/**`, `scripts/release/package-base.sh`, `.github/actions/**` or `ci.yml`. `.conductor/**` is wider than Pipeline Scripts' filter because the base also ships workflows, agents, prompts and schemas. Local `run.sh` and verify skip the nested case; run it with `PIPELINE_BASE_FULL=1 .conductor/tests/run.sh test-pipeline-base.sh`.

**`ran:` steps** (#4364) tell the merge workflow what CI ran, so it doesn't run it again on the same commit ([What CI already ran](../pipeline/README.md#what-ci-already-ran)). A step `ran: <verify's name of the check>` follows the step that runs the check, with the same `if:`. When you change such a job, keep the two in step: `pipeline::ci_steps` in conductor-verify fails when a `ran:` step names a check its job doesn't run, has another `if:`, or names one verify doesn't know. The checks with a `ran:` step are `cargo fmt`, `cargo clippy -p <crate>`, `conductor workflow validate` and `pipeline script tests`. Two more, `cargo build --workspace` (Pipeline Build) and `pipeline base tests` (Pipeline Base), are read by the `release` workflow (#4368): verify must not know these names, and the same test checks that. A failure of any `ran:` step in CI still stops the merge, also for these two and when verify passed the check on the machine (#4780). A suite run in parts has the parts form (#4772): the `ran:` step is in the last job, Pipeline Scripts or Pipeline Base, right after the step that fails unless the build and every part passed or were skipped, and it has the parts job's `if:`. So when a part fails or is cancelled, that step fails and the `ran:` step doesn't run; when the filter doesn't match, the build and the parts are skipped, the job passes and the `ran:` step is skipped; and in a run a newer push cancelled, the job (`if: ${{ !cancelled() }}`) is cancelled, never skipped. `pipeline::ci_steps` checks that form too: the job's `if:`, that it waits for the parts and the jobs they wait for, that the parts' matrix is 1 to N and their name `<job> (${{ matrix.part }}/N)`, that each part runs its share (`run.sh --part ${{ matrix.part }}/N`, or `PIPELINE_BASE_PART`), and that the deciding step reads and checks every result. The single tests come from the `passed-tests` artifact. `checks_after_review = "quick"` in `.conductor/verify.toml` ([#4367](https://github.com/devinrosen/conductor-ai/issues/4367)) relies on both: after a review fix or a base merge the machine runs a [quick check](../pipeline/README.md#a-quick-check-after-a-review-fix-checks_after_review) and CI the full tests. The 0.44.0 release commit turned it on here, under its old name, and the 0.49.0 one renames it (a `# Rename it with the X.Y.Z release:` line, which `scripts/release/bump.sh` replaces with the setting lines under it, [#4605](https://github.com/devinrosen/conductor-ai/issues/4605)). The 0.52.0 one does the same in `.conductor/pipeline.toml`, where `fix_attempts` and `fix_hours` become `fixes` ([#4629](https://github.com/devinrosen/conductor-ai/issues/4629)).

**One run per PR** ([#4775](https://github.com/devinrosen/conductor-ai/issues/4775)). `ci.yml` has `concurrency: ci-${{ github.event.pull_request.number }}` with `cancel-in-progress: true`, so a new push cancels the PR's run that is still going. Test has `if: ${{ !cancelled() }}`: it runs, and fails, when a job it needs failed or was skipped, but not in a cancelled run, where it ends `cancelled` and never `skipped`, which a required check would read as passed. A cancelled run never counts against the PR's newest commit. `gh pr checks` reads only the checks of the head, so a run of an older commit is left out. Of two runs of a check on the same commit, as after closing and reopening the PR, gh keeps the one that started last, and a queued run hasn't started, so `lib-pr-checks.sh` looks each check gh lists as cancelled up on its commit: when a newer run of it exists, that run's state counts. `wait-for-pr-checks.sh`, `release-ci-checks.sh`, `check-pr-ready.sh`, `squash-merge.sh` and the merge check's facts read the checks through it. A cancelled check with no newer run, or one that can't be looked up, is failed, as before. `ci-check-result.sh` reads by commit and takes the newest run too. `release.yml` and `close-linked-issues.yml` have no `concurrency`: a release must never be cancelled half-way. `pipeline::ci_steps` checks the group, that neither of the two may be cancelled, and Test's `if`.

**Build caches** (#4775). GitHub keeps a cache that a `pull_request` run saves for that PR alone, so `ci.yml` saves none: each `Swatinem/rust-cache` step there has `save-if: false` and reads one of three caches that `.github/workflows/build-cache.yml` saves on a push to `main` and `release/**`:

| Key | Read by | Built by build-cache.yml with |
|---|---|---|
| `clippy` | Clippy | `cargo clippy --workspace --all-targets -- -D warnings` |
| `test` | Test Build | `cargo nextest archive --workspace` |
| `build` | Validate Workflows, Pipeline Build, Schema Diagram Sync | `cargo build --workspace`, `--bin conductor` and `--bin gen-schema-diagram` |

Each of its jobs first looks its key up (`lookup-only`) and ends without building when the cache for the current `Cargo.lock` and toolchain is there. A PR reads the caches of its base branch, and of `main`, the default branch, so a new release branch's PRs read `main`'s until its first push saved its own. A PR that changes `Cargo.lock` builds the changed dependencies in each of its runs, since it saves nothing; that is the trade. rust-cache hashes the `CARGO*`, `RUST*` and `CC*` variables into its key, so the top-level `env` of the two files must match, and build-cache.yml's job names must not be those of `ci.yml`: they run on the release branch's head, which is the release PR's head, and the rulesets require checks by name. `pipeline::ci_steps` checks each `rust-cache` step's key and `save-if`, the `env`, and that build-cache.yml has `permissions: contents: read`, a time limit for each job, actions pinned to a commit, no secret and no job name of `ci.yml`.

Rulesets:

- **`main`:** PRs required, linear history (squash or rebase only), and `Format`, `Clippy`, `Test`, `Validate Workflows`, `Schema Diagram Count` and `Schema Diagram Sync` must pass.
- **`release/**`:** `Format`, `Clippy`, `Test`, `Validate Workflows`, `Schema Diagram Count` and `Schema Diagram Sync` must pass to merge a PR; no deletion or force push. Repo admins may bypass it, because the branch's creation and its `release:` bump commit are pushed directly. So the `release` workflow's `delete-release-branch` step deletes the shipped branch only in a run an admin started; for anyone else GitHub refuses the delete, and the step ends with a `release_manual_step` that `release-done` prints. The rule stays as it is.
- **Tags:** `v*` tags can't be deleted or overwritten.

The repo owner sets the required checks in the repository's rulesets (GitHub settings); a PR can't change them. `Schema Diagram Count` and `Schema Diagram Sync` are required since #4547: a base taken in without a conflict could leave the diagram's header one short of the migrations, and the merge steps look only at required checks. Both jobs run only when a migration, the diagram or `gen_schema_diagram.rs` changed. A job skipped by its `if` counts as passed, so other PRs aren't held up.

## Generated API reference

`docs/api/openapi.json` (the API's OpenAPI document) and `docs/api/routes.md` (a one-page route table) are generated from the route code in `conductor-server`. Never edit them by hand.

Regenerate and commit them after changing a route, its parameters, bodies or responses, or the doc comment of a handler or of a type in the API. Some of those types are in `conductor-core`.

```bash
cargo run --bin gen-api-docs
```

- **When they are out of date,** a `conductor-server` test fails and names the command.
- **On a merge conflict** in these files, resolve the code first, then regenerate them instead of merging by hand.
- **A release doesn't change them:** the committed document has a placeholder version. The one a server returns has conductor's version.

Other tests fail when a route in the router isn't documented, or lacks a summary or a described response.

### API level

`GET /health` tells a client which server it talks to: `release` is the conductor release version (for example `0.34.2`), and `api` is the API level, an integer the iPhone app compares against the minimum it needs. `version` is the short git SHA of the build, kept for existing readers; it is not the release version.

The level is `API_LEVEL` in `conductor-server/src/routes/health.rs`. Bump it by one in the same PR as any change the app must know about: a new route it depends on, or a changed or removed response field or shape. An additive change the app can ignore needs no bump. The level only ever increases.

## Generated CLI reference

`docs/cli/` is generated from the clap definitions in `conductor-cli/src/commands.rs`: `README.md` holds the root help and a table of the top-level commands, and each `<command>.md` holds the `--help` text of a top-level command and of every subcommand under it. Never edit them by hand.

Regenerate and commit them after adding, removing or renaming a command, or changing an argument, an option or its help text.

```bash
cargo run --bin gen-cli-docs
```

- **When they are out of date,** the `cli_docs::tests::committed_files_are_current` test in `conductor-cli` fails and names the command. It also fails on a page whose command is gone; the generator deletes such pages.
- **On a merge conflict** in these files, resolve the code first, then regenerate them instead of merging by hand.
- **A release doesn't change them:** the pages don't contain the version. They can't contain a later version with the same major number either, because the release with that number would fail. In a help text's example, use a neutral version such as `1.2.0`.
- **Hidden commands and options** (`session hook`, `workflow launch-detached` and the like) are left out, as `--help` leaves them out.

## Generated settings schemas

`docs/schemas/pipeline.json`, `verify.json` and `config.json` are the JSON Schemas of `.conductor/pipeline.toml`, `.conductor/verify.toml` and `~/.conductor/config.toml` (#4425), which editors read through a `#:schema` first line. They are generated in `conductor-core/src/settings_schema/` from the types that read each file: `pipeline::pin`'s `PipelineConfig` and the types it holds, `config::Config` and the types it holds, and, because verify.toml has a hand-written parser, the schema-only types of `conductor-verify/src/pipeline/verify_config/schema_model.rs`. A field's doc comment is its description. Never edit the files by hand.

Regenerate and commit them after changing one of those types or its doc comments, a serde default, an enum's values or `pipeline::setting_names::RENAMES`:

```bash
cargo run --bin gen-config-schemas
```

- **When they are out of date,** `settings_schema::tests::committed_schemas_are_up_to_date` fails and names the command. A change to `docs/schemas/` runs it in CI.
- **A new key** goes into the all-keys fixture of its file in `conductor-core/src/settings_schema/fixtures/`: a test fails while a property of the schema is missing from the fixtures. A new verify.toml key goes into `schema_model.rs` too, since the parser isn't derived.
- **What the reader refuses, the schema refuses.** The tests check a misspelled key, a wrong type and a free-name table against the readers, and the whole-file examples in `pipeline/README.md` (a ```` ```toml ```` block whose first line is `# .conductor/pipeline.toml` or `# .conductor/verify.toml`) against both.
- **A release doesn't change them:** they hold no version. The `#:schema` URL gives one, and `conductor pipeline bump` moves it.

## Generated types of the merge check

`pipeline/pr-facts.schema.json`, `pipeline/pr-ready-decision.schema.json` and `.conductor/scripts/pr_ready_types.py` describe the facts that the merge check's rules read and the decision they print (#4126). They are generated in `conductor-core/src/pipeline/pipeline_types.rs` from `pipeline::pr_facts`'s `PrFacts` and `pipeline::pr_ready`'s `Decision`. A field's doc comment is its description. Never edit the files by hand.

Regenerate and commit them after changing one of those types or its doc comments:

```bash
cargo run --bin gen-pipeline-types
```

- **When they are out of date,** `pipeline::pipeline_types::tests::the_committed_files_are_up_to_date` fails and names the command.
- **The rules are type-checked against them:** the Pipeline Scripts (1/2) job runs `mypy --strict --python-version 3.9` over `pr-ready-rules.py`, the generated module and the rules' tests.

## Generated workflow diagrams

`pipeline/README.md` has Mermaid diagrams of `ticket-to-pr` and `review-pr`, between `<!-- generated: workflow-diagram <name> -->` and `<!-- end generated -->` lines. Regenerate and commit them after changing either workflow with `cargo run --bin gen-workflow-diagrams`; conductor-core's `committed_readme_diagrams_are_current` test fails when they are stale.

## Queue contract goldens

The milestone queue's outward shapes are a contract: the iPhone app, scripts, notification hooks and MCP clients read them. Golden files store each one in full, taken from one fixture database with an item in every state, so a changed field name, type or value fails a test ([#4017](https://github.com/devinrosen/conductor-ai/issues/4017)).

| Test file | What it locks |
|---|---|
| `conductor-core/tests/queue_contract.rs` | the `queue.item_parked`, `queue.items_not_ready` and `queue.empty` notifications, as a hook receives them, the list of the pools, and the workflows assigned to them |
| `conductor-cli/tests/all/queue_contract.rs` | `conductor queue status --json`, `conductor queue wait --json` with each outcome, and the MCP queue tools (status, wait, add, remove, clear, approve, retry, recheck, fixing, hold, pool set, reset, assign and unassign), with refusals |
| `conductor-server/tests/all/queue_contract.rs` | `GET /api/queue`, whose `detail`, `runner_status` and `in_flight` are also compared with the status golden of `conductor-cli`, the routes that change the queue: each one's change, the `message` and `runner_live` of a retry's answer, and the refusals of a retry, `close-as-fixed`, `fix-from-note` and `recheck`; `PUT` and `DELETE /api/pools/{pool}/capacity` with a refusal, and the `queue_changed` and `pools_changed` events |

A test in `conductor-cli/src/queue_host.rs` compares the runner's own notifications with the files of `conductor-core`. The list of the pools has one golden, also there: `conductor queue pool list --json`, `conductor_queue_pool_list` and `GET /api/pools` are compared with it. So has the list of the assignments, with `GET /api/pool-assignments`. These tests only compare: only `conductor-core`'s test updates those files, `UPDATE_GOLDEN=1` or not. The `conductor-cli` binary also runs the jq programs of `check-release-ready.sh` on the real status, which needs `jq`.

- **Where they are:** `<crate>/tests/snapshots/queue_contract__<name>.snap`, pretty-printed JSON with sorted keys.
- **What is replaced:** IDs, by what they stand for (`<item alpha#3>`, or `<ulid>` for an ID made during the test), and times, by `<time>`. Everything else is stored as it is, `null` included.
- **Reading a failure:** each line names the surface and the field, such as `GET /api/queue: items[3].detail.check.state: missing (golden has type string)`. Outside CI the test also writes the new output next to the golden as `.snap.new`. Git ignores those files; never commit one.
- **A field that is null everywhere** fails too, because its type could change unnoticed. Set it in the fixture (`conductor-core/src/test_helpers/queue_fixture.rs`), or add it to the test's allow-list with the reason.

When a change of the output is intended, update the files and review the diff:

```bash
UPDATE_GOLDEN=1 cargo test -p conductor-core --test queue_contract
UPDATE_GOLDEN=1 cargo test -p conductor-cli --test all queue_contract::
UPDATE_GOLDEN=1 cargo test -p conductor-server --test all queue_contract::
```

The parts of [#3915](https://github.com/devinrosen/conductor-ai/issues/3915) that move the queue onto `runkon-queue` must not change the golden files. They change how the fixture writes its rows instead.

## Test isolation

Tests never touch the real conductor home (`~/.conductor`).

A debug build, which is what `cargo test` and `cargo build` make, also refuses to migrate `~/.conductor/conductor.db` when a schema in it is older than the build's, however the path was named ([Schema compatibility](architecture.md#schema-compatibility)). The error names the database and the versions, says that nothing was changed, and gives the scratch home command. Set `CONDUCTOR_ALLOW_DEV_MIGRATION=1` only to migrate the real database with a debug build on purpose. So after pulling a release with a migration, `./restart.sh` (a debug TUI) refuses until `./install-cli.sh` has migrated the database with the release build. A test of the refusal passes its own settings with a temporary user home (`conductor-base/src/db_base/dev_guard.rs`), or sets `HOME` on a spawned binary; none changes the process's environment.

- **Every test binary** sets `CONDUCTOR_HOME` to its own temp dir before `main` runs, through `conductor_core::isolate_test_home!()`. The same hook removes an inherited `CONDUCTOR_DB_PATH`, which would win over that home. A new test binary (a new `tests/*.rs` file or a new crate) must invoke `conductor_core::isolate_test_home!();` at the top level, which needs conductor-core's `test-helpers` feature. `conductor-base` and `conductor-verify` can't use core and have the same macro as `conductor_base::isolate_test_home!()`. Under nextest, `conductor_dir()` panics when `CONDUCTOR_HOME` is unset, so a binary without it fails CI.
- **A new integration test file of `conductor-cli` or `conductor-server`** goes in the crate's `tests/all/` and gets a `mod` line in `tests/all/main.rs`, which has the macro for all of them. Each program links all of conductor again after an edit in core, so these crates have one ([#4707](https://github.com/devinrosen/conductor-ai/issues/4707)). Only a file whose tests need a process of their own under plain `cargo test`, for example because they set `PATH`, stays a program in `tests/`, with its own macro and the reason in its header comment (`conductor-server/tests/milestones.rs`). To run one file's tests: `cargo test -p conductor-cli --test all pool_run::`.
- **Code that spawns a thread** which opens its own connection must pass the caller's database path down (`db::connection_db_path(conn)`, `Conductor::conn_db_path()`), never fall back to `config::db_path()`. Before this was enforced, such threads made `cargo test` migrate the developer's real database.
- **Test databases** come from `test_helpers::create_test_conn()` (in-memory) and `test_helpers::TestDb` (a file, [below](#a-database-file-for-a-test)). `create_test_conn()`, `TestDb::open()` and `test_helpers::open_test_db_file(path)` copy a per-build migrated template instead of running every migration. The template lives in the system temp dir, never under `CONDUCTOR_HOME`, so nextest's per-test processes share it. A test of the migrations themselves calls `migrations::run` on a fresh connection.
- **Tests that spawn the `conductor` binary** build the command with `conductor_cmd()` from `conductor-cli/tests/common/mod.rs`. It clears the environment and pins `PATH` to `/usr/bin:/bin`, so output doesn't depend on which tools (`gh`, `tmux`, `claude`) or variables (`TMUX`, `CLAUDE_PID`, `CONDUCTOR_DB_PATH`) the developer has. A test that needs a variable sets it explicitly. Without this, a test can pass locally and fail only in CI.

### A database file for a test

`TestDb` makes a temp folder with one database file in it, and removes the folder with everything in it when it is dropped:

```rust
let (_db, conn) = TestDb::open(); // migrated, with a connection
let db = TestDb::new();           // an empty file at db.path()
```

**Don't use a `NamedTempFile` as a database.** SQLite keeps two more files beside a database, `-wal` and `-shm`, and deletes them when the last connection closes. When the database file is already gone by then, it leaves both. A `NamedTempFile` deletes only its own file, so the other two stayed in the temp folder for good: 76 GB in four days ([#4357](https://github.com/devinrosen/conductor-ai/issues/4357)). A `NamedTempFile` is fine for a log or a script.

**Keep the `TestDb` longer than the connections.** Locals drop in reverse order, so a helper returns the `TestDb` first: `let (_db, state) = seeded_state();` drops `state`, then the folder. In a struct, fields drop in the order they are declared, so the `TestDb` goes after the fields that hold a connection. A server or thread that outlives the test function owns the `TestDb` itself. Opening the database after the folder is gone fails and makes no new file.

**Wait for a detached process before the home goes.** A command that starts a detached process (`workflow run --background`, which re-execs itself in a new session) returns before that process is done with `<home>/conductor.db`. A test that runs one builds the command with `conductor_cmd()` and runs it through `output_and_wait_for_all()` from `conductor-cli/tests/common/mod.rs`, which also waits until every process the command started has ended. Otherwise the process can make `conductor.db-wal` and `-shm` while the test's `TempDir` removes the home, the removal fails quietly, and only the side files stay ([#4431](https://github.com/devinrosen/conductor-ai/issues/4431)). A test that keeps the process as a `Child` and kills and waits for it on drop (`Engine`, `start_server`) needs nothing more.

**The check.** CI runs the tests with `TMPDIR` set to an empty folder, and fails with the count when a `*-wal` or `*-shm` file is left in it at any depth. There is no retry and no allowance. Verify runs the check only when the script changes.

Each test process works in a temp folder of its own: `isolate_test_home!()` makes a `ct-*` folder in `TMPDIR`, writes the test's name to a `.conductor-test` file in it, and points `TMPDIR` and the isolated home there. Under nextest the name is the binary and the test, such as `all cli_tests::workflow_run_background_accepts_a_worktree_path`; under plain `cargo test`, where one process runs many tests, it is the binary alone, `all` for the files in `tests/all/`. At exit the folder is removed only when nothing but `.conductor-test` is left in it, so a leftover keeps its name. The check prints `(test: <name>)` after each leftover it lists, and the names of all of them under `Left by:`, or `Left by: no test's folder` for leftovers made outside a test process. The database templates stay in the shared temp folder. Without a `TMPDIR`, the script makes its temp folder in `/dev/shm` where there is one (Linux), because on a disk the suite takes many times longer. To run it by hand:

```bash
scripts/check-test-leftovers.sh                      # the whole suite with nextest
scripts/check-test-leftovers.sh --runner cargo-test  # with plain cargo test
scripts/check-test-leftovers.sh -p conductor-core    # one crate's tests
scripts/check-test-leftovers.sh --scan <folder>      # only count what is in a folder
```

## Tests that pass a fixed time

A test doesn't read the real clock (`Utc::now()`, `Local::now()`, `SystemTime::now()`): its result would depend on when it runs and on what the clock does meanwhile, and a clock can be set back ([#4448](https://github.com/devinrosen/conductor-ai/issues/4448)). It passes a fixed time instead, `test_helpers::t0()` (`2026-01-01T00:00:00Z`) or a fixed offset from it, and compares with exact times.

- **Code under test that reads the clock** takes the time instead: a `foo_at(…, now)` beside `foo(…)`, which passes `Utc::now()` (`read_pause` and `read_pause_at`), or a clock the test can set (`usage/waiter.rs`). The product reads the clock once, at the outermost layer, and passes that time down.
- **Pass the same time all the way through.** A seed at `t0()` read against the real clock looks months old, so leases are stale and pauses have ended. The queue's test setters and fixture (`queue::seed_runner`, `queue_fixture::seed`) seed at `t0()`; each has a `_at(…, now)` variant for another time.
- **A test that can't be given a time** (it spawns the `conductor` binary, or its request goes through runkon-http's routes, which read the clock themselves) reads the clock once and seeds with that time through the `_at` helpers, with margins of hours, so that a clock step of seconds can't change its result. Its PR names it and says why.

`Instant` is fine for measuring how long something takes: that clock never goes back.

## Tests that depend on the version

A test whose result can change when the release raises the version goes in a module named `release_version`, inside the file's `tests` module or at the top level of an integration test file. Examples are a test that compares a file with `CARGO_PKG_VERSION`, or one that refuses the version in generated docs.

The `release` workflow runs every test in a `release_version` module on the release commit, before the push (`release-version-checks.sh`, [Release workflow](releasing.md#release-workflow)). It selects them by the module's name, so a new test there joins by itself. The whole suite runs only after the push, in the release PR's CI, where a failure means dropping a release commit that is already on the branch ([#4322](https://github.com/devinrosen/conductor-ai/issues/4322)).

conductor-core's `tests_reading_the_version_are_in_release_version` test fails when a test file reads `CARGO_PKG_VERSION` outside such a module, in a test function or a helper. It skips the code above `#[cfg(test)]` in `src` files, `build_info::VERSION`, and the files in its `SELF_COMPARING` list, whose helpers only compare the build's version with itself.

## Test time limit

A test that hangs is reported as slow (`SLOW`) after 60 seconds, then stopped and failed (`TIMEOUT`) after 5 minutes. The other tests still run. The limit is `slow-timeout` in [`.config/nextest.toml`](../.config/nextest.toml). nextest reads that file without a flag, so the limit applies in verify, the release test suite, CI and a local `cargo nextest run`. Plain `cargo test` has no limit.

verify names the test in its failure list as `<crate> <test> (timed out)`. A test that a signal ended is named with the signal, for example `(SIGKILL)`.

Fix or split a slow test before you give it more time: the slowest one takes about 27 seconds in CI. A test that really needs longer gets an override of its own in `.config/nextest.toml`, with a comment that says why:

```toml
# Waits for a real 6-minute lease to expire; the lease has no test clock.
[[profile.default.overrides]]
filter = 'test(=lease::tests::expires_after_six_minutes)'
slow-timeout = { period = "60s", terminate-after = 8 }  # 8 minutes
```

A change under `.config/` runs all six crates' tests in verify and CI. `.conductor/tests/test-nextest-limit.sh` runs the real nextest with this file and a 1-second period, and checks that a sleeping test is stopped and the others run. `[profile.ci.junit]` in the same file makes CI's test partitions write their results as JUnit; the limit applies there too.

## Query plan check

A query can look right and still read a whole table, and only `EXPLAIN QUERY PLAN` shows it ([#4339](https://github.com/devinrosen/conductor-ai/issues/4339)). So the check explains every SQL statement the tests run, on an empty database made by the migrations. The crate `runkon-sql-check` does it, and conductor gives it the tables, the columns and the database (`conductor-base/src/db_base/query_plan/mod.rs`). That database has no statistics, as real ones have none.

```bash
scripts/check-query-plans.sh                     # the whole suite, as CI does when every crate is tested
scripts/check-query-plans.sh -p conductor-core   # only the SQL of one crate's tests
```

CI runs it for every PR that runs tests, in the Query Plans job. Verify runs it only when the check or its exceptions change, because it runs the suite a second time.

**What fails.** The big tables are `workflow_runs`, `workflow_run_steps`, `agent_runs` and `agent_run_events`. A statement fails when its plan

- reads a big table or one of its indexes whole (`SCAN`, or an automatic index), or
- searches one only by a column with few different values (`status`, `gate_type`, `runtime`, `workflow_name`), although the statement gives ids of that table or of its run. The check finds this out by explaining the statement again without the indexes on those columns.

It also fails when a statement names a big table and SQLite can't explain it. The tables and the columns are lists in `conductor-base/src/db_base/query_plan/mod.rs`.

**Reading the report.** Each failure starts with `error: query plan:` and gives the table, the statement, the plan and what to do:

- **Rewrite it.** A `+` before the broad column (`+status = 'completed'`) keeps SQLite off that column's index, and the result is the same.
- **Add an index.** That is a migration, so it gets a ticket of its own, and the statement an exception until then.
- **Add an exception.** Paste the entry the report prints into `conductor-core/query-plan-exceptions.toml` and fill in the reason: why the plan is acceptable, or what a fix needs.

Two kinds of statement need a word in them before SQLite uses their index:

- **A newest-first list** (`ORDER BY started_at DESC LIMIT …`) walks an index on `started_at` and stops at the limit, but SQLite calls that walk a `SCAN`, and the check can't tell it from a full read. Add `started_at >= ''`, which every row meets: the plan becomes a `SEARCH` of the same index. End the order with `rowid` if rows with equal times must stay in the order of insertion, because the walk goes backwards.
- **A partial index** is used only when the statement repeats the index's predicate, with literals and not parameters. For example, `idx_agent_runs_active` needs `status IN ('running', 'waiting_for_feedback', 'idle')` (`ACTIVE_STATUSES_SQL`) even beside `status = ?`.

Statements that differ only in whitespace, values, placeholders or the length of an `IN` list count as one. An `IN` list of placeholders is also explained with 1 and 25 entries, because the number can change the plan.

**Full and partial runs.** When all six crates' tests were recorded (`--full`), an exception that matches no recorded statement is an error: remove it. A run of only some crates skips that. The report ends with how many statements each crate writes, and its last line gives the totals. `target/query-plans/report.txt` also lists the exceptions used and the statements left out.

**Recording.** With `CONDUCTOR_SQL_RECORD_DIR=<absolute folder>` set, each process writes the distinct statements of conductor's connections to a file of its own there, without the bound values. Without the variable nothing is written. Only builds with conductor-core's `test-helpers` feature record, which includes the `conductor` that the CLI's tests start. An installed `conductor` ignores the variable and doesn't contain `runkon-sql-check`.

**What it doesn't see:**

- SQL that no test runs.
- SQL on connections that the runkon crates open themselves. Theirs on conductor's connections is checked, and needs an exception, because it can't be fixed here.
- SQL that only test code writes. Tests count rows and scan tables freely, so a failing statement is left out when its text is in a string literal of test code and in none of conductor's code. An unclear case counts as conductor's.
- What triggers and foreign key actions run, which `EXPLAIN QUERY PLAN` doesn't show.
- How much data there is: a scan that is fast on your machine still fails.

## Pipeline changes

**Scripts.** A change to `.conductor/scripts/*` needs `.conductor/tests/run.sh` to pass, and a fixture case for any new decision logic ([.conductor/tests/README.md](../.conductor/tests/README.md)). Verify's `pipeline script tests` runs only the fixture files the change can affect, with `RUN_JOBS` set to the CPU count divided by the size the `compute` pool has when verify starts, a live size from `conductor queue pool set` included (at least 2 jobs), unless it is set; it runs every file when the diff is unknown, when `lib.sh`, `run.sh` or the scan changed, or when a changed file under `.conductor/` or `pipeline/` maps to no test file. Its summary names the selection. The rules are in [pipeline/README.md](../pipeline/README.md#verifys-stages-stages-flaky-and-output) (#4275). CI's Pipeline Scripts parts (between them), a release's `local_suite` and `.conductor/tests/run.sh` with no file names still run every file, so run that to check them all locally.

**Language and size.** A new piece goes in the language its kind picks, and a bash script in `.conductor/scripts/` has at most 200 lines of code, or its limit in `scripts/script-size-limits.txt`, which `scripts/check-script-size.sh` checks ([pipeline/README.md](../pipeline/README.md#which-language-a-piece-belongs-in), #4426).

**Workflows and templates.** A PR that changes a `.conductor/workflows/*.wf` file or a workflow template (`conductor-core/templates/*.wft`) needs a passing smoke of each changed workflow before merge, with its run ID in the PR description:

```bash
conductor workflow validate --dry-run <name>   # from the PR's worktree; --input k=v for required inputs
```

For a changed child workflow, smoke the child and the workflows that call it. The command runs the static checks, then starts a recorded engine dry run that skips every script step, auto-approves gates and cancels at the first agent step, so it makes no model calls and has no side effects.

**The pipeline runs these smokes for you.** `ticket-to-pr`, `iterate-pr` and `quick-fix-pr` run `verify.sh` through `verify.wf`. When the diff changes a `.wf` or `.wft` file, it smokes each changed workflow and each workflow that calls one, directly or through another workflow. A failing smoke fails verify. The PR body's `## Smokes` section lists each workflow, its result and its run ID, and `iterate-pr` and `quick-fix-pr` update it after a push.

Run a smoke by hand only for a workflow that section lists as skipped (a required input with no value), or for a PR the pipeline didn't open.

**The pipeline base.** Most of `.conductor/` ships to other repos. [pipeline/README.md](../pipeline/README.md) says what is in the base and what a change to it must keep.

## Tracing SQLite write-lock holders

Set `CONDUCTOR_DB_TRACE=<absolute log path>` in every process you want to observe
(CLI, TUI, web, and the session hook's environment). The log is created with mode 0600
and is never opened through a symlink; keep it in a user-private directory, since it
records the start of each slow statement's SQL. Each process appends one
tab-separated line per slow statement (`stmt`) or long transaction (`tx`):
`timestamp  pid  process  thread  kind  ms  sql`. `CONDUCTOR_DB_TRACE_MS` sets the
threshold in ms (default 20). With the variable unset nothing is installed.

```bash
export CONDUCTOR_DB_TRACE=~/.conductor/db-trace.log
# run a normal TUI + web + workflow session, then:
sort -t$'\t' -k6 -nr ~/.conductor/db-trace.log | head -30
```

`tx` lines run from `BEGIN` to `COMMIT`/`ROLLBACK` and show the first statement inside,
so they name the code path holding the lock. `BEGIN DEFERRED` transactions only take the
write lock at their first write, so their `tx` lines over-approximate the hold.
`CONDUCTOR_SESSION_HOOK_DEBUG=1` also prints the hook's open / record / close timings.

### Findings so far (#3189)

- The startup migration check takes no write lock on an up-to-date database (a test keeps
  it that way).
- A hook that is the only open connection checkpointed the whole WAL on close under an
  exclusive lock, so a concurrent hook got `SQLITE_BUSY` and spooled. The hook connection
  now sets `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`.
- Other possible holders, to be confirmed with a trace: the explicit transactions in
  `tickets/syncer.rs` and `workflow/manager/lifecycle.rs`, and large autocommit deletes
  that cascade into `agent_run_events`.

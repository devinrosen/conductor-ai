# Architecture

Conductor manages repos, git worktrees, tickets and Claude agent runs on one machine, and runs agent workflows against them. Its state lives in a SQLite database in `~/.conductor/`. It ships as a CLI, which is also the MCP server and the API server that the Mac and iPhone apps use (`conductor server run`). Workflows run on [runkon](https://github.com/runkon/runkon), a workflow engine that started inside conductor and is now published separately on crates.io.

## Layers

```
┌─────────────────────────────────────────────────────────────────────┐
│                          USER SURFACES                              │
│                                                                     │
│            conductor (CLI)              conductor server run        │
│             + MCP server                 (axum API server)          │
└────────────────────┬──────────────────────────────┬─────────────────┘
                     └──────────────┬───────────────┘
                                    ▼
        ┌────────────────────────────────────────────────────┐
        │              conductor-core (library)              │
        │                                                    │
        │  Managers:  Repo · Worktree · TicketSyncer ·       │
        │             IssueSource · Agent                    │
        │  Workflow:  coordinator · manager · smoke ·        │
        │             runkon_bridge (conductor → runkon      │
        │             traits)                                │
        │  Notify:    event catalog · hooks                  │
        ├────────────────────────────────────────────────────┤
        │             conductor-verify (library)             │
        │                                                    │
        │  verify.toml · the plan of the checks ·            │
        │  their runner                                      │
        ├────────────────────────────────────────────────────┤
        │              conductor-base (library)              │
        │                                                    │
        │  errors · config · database and migrations ·       │
        │  git · gh                                          │
        └────────┬─────────────────────────────────┬─────────┘
                 ▼                                 ▼
   ┌──────────────────────────┐    ┌───────────────────────────┐
   │   runkon-* (crates.io)   │    │      Local resources      │
   │                          │    │                           │
   │  runkon-flow             │    │  ~/.conductor/            │
   │  runkon-flow-executors   │    │    conductor.db (SQLite,  │
   │  runkon-runtimes         │    │      WAL)                 │
   │  runkon-anthropic        │    │    config.toml            │
   │  runkon-google           │    │    workspaces/<repo>/     │
   │  runkon-notify           │    │      <worktree>/          │
   │  runkon-pool             │    │                           │
   │  runkon-queue            │    │                           │
   │  runkon-stats            │    │                           │
   └────────────┬─────────────┘    └───────────────────────────┘
                ▼
   ┌──────────────────────────┐
   │   External processes     │
   │                          │
   │  claude (headless CLI)   │
   │  git · gh                │
   │  GitHub / Jira APIs      │
   └──────────────────────────┘
```

Every surface links `conductor-core` directly. There is no daemon, no IPC and no async runtime in core. Processes share state through SQLite in WAL mode, and parallel work runs on threads and subprocesses. All domain structs derive `Serialize`/`Deserialize`, so a daemon could be extracted later without changing them.

## Crates

| Crate | Role |
|---|---|
| `conductor-base` | The basic modules under core: errors, config, database connection and migrations, git, `gh`. It uses no other conductor crate ([below](#the-basic-modules-in-conductor-base)) |
| `conductor-verify` | The code behind `conductor pipeline verify`: the parser of `verify.toml`, the plan of what a change needs checked, and the runner. It uses only `conductor-base` ([below](#verify-in-conductor-verify)) |
| `conductor-core` | All domain logic: managers, workflow coordination, notifications. It re-exports the modules of `conductor-base` and `conductor-verify` |
| `conductor-cli` | clap commands over core. `conductor mcp serve` serves repos, worktrees, tickets and runs as MCP tools and resources over stdio |
| `conductor-server` | Library with the axum API server that `conductor server run` starts: the `/api` routes and live events the iPhone app uses. It serves no pages |

The runkon crates, all versioned together:

| Crate | Role |
|---|---|
| `runkon-flow` | The engine: `.wf` DSL parser, executor, and the traits a host implements (`ActionExecutor`, `ItemProvider`, `GateResolver`, `RunContext`, `WorkflowPersistence` and others). Includes the SQLite persistence conductor uses (`SqliteWorkflowPersistence`) |
| `runkon-flow-executors` | Vendor-neutral executor pieces: event sinks, env providers, structured-output parsing, agent definition loading |
| `runkon-runtimes` | Spawns, polls and cancels agents as PID-tracked subprocesses |
| `runkon-anthropic` | Claude executors: direct API calls and the headless `claude` CLI |
| `runkon-google` | Gemini executors |
| `runkon-notify` | Notification primitives: event envelope, shell and HTTP hooks, web-push subscriptions |
| `runkon-pool` | Resource pools with limited places, and their SQLite store. The queue's pools are in it: the ticket checks, the agent steps of ticket runs (`max_concurrent`), and the merges into each repo and base |
| `runkon-ops` | What a person can do with the pools (list them, set a size live, reset it), with refusals by code, and a watcher that finds changes. `conductor-core/src/queue/pools.rs` opens it for the CLI, the MCP tools and the web routes. Also the queue's reads: its items, each with what it waits for. `conductor-core/src/queue/ops.rs` is conductor's `OpsHost` for them and has the one reader of the queue ([who decides a wait](queue.md#how-it-is-built)). And its changes: add, move, remove, retry, pause, stop. `conductor-core/src/queue/change.rs` makes them for the CLI and the MCP tools, and conductor's `OpsHost` in `ops.rs` adds its part of a retry, the retries a park offers, the limits of a pause and its notes about a stop. And a person's actions on a run: answer a gate, cancel, resume (`run_ops.rs` there; [which part is whose](#what-goes-through-runkon-ops)) |
| `runkon-http` | Those operations as axum routes. `conductor-server/src/pools.rs` mounts them under `/api/pools`, and `conductor-server/src/queue_routes.rs` the queue's under `/api/queue` |
| `runkon-stats` | Figures from the run history: the running, waiting and working time of a set of runs that overlap, and interval arithmetic. `conductor-core/src/queue/report.rs` builds the [milestone report](queue.md#how-long-a-milestone-took) on it, through `workflow/stats_history.rs`. Conductor also uses its arithmetic for usual times and ranks ([below](#usual-times-ranks-and-slow-steps)) |
| `runkon-queue` | A work queue on top of the engine and the pools, its runner, and its SQLite store. The [milestone queue](queue.md#how-it-is-built) runs on it: `conductor-core/src/queue/runkon/` has conductor's `QueueHost`, the driver around runkon's runner, and the mapping of an item. `conductor-cli/src/queue_launcher.rs` starts the runs |
| `runkon-sql-check` | The [query plan check](development.md#query-plan-check) of the SQL the tests run. Only builds with conductor-core's `test-helpers` feature have it, so the installed binaries don't. `conductor-base/src/db_base/query_plan/mod.rs` has conductor's configuration |

### What goes through runkon-ops

The CLI, the MCP tools and the API server do these through `runkon-ops`, so all three follow the same rules: list and size the pools, read and change the queue, answer a gate, cancel a run and resume a run. Conductor adds its own checks and its own words to them. A person may also answer a `pr_checks` or `pr_approval` gate, which a resolver decides, through `runkon-ops`; the one answer conductor writes itself is to a gate row stored before gates had a type, which runkon doesn't find.

These stay conductor's own:

- **Run lists and run details,** and what needs you across runs, tickets and agents.
- **Dismissing a run.**
- **Usage limits:** the check before a run starts or resumes, and the wait for a window's reset. A cancel of a run that waits for one goes through `runkon-ops`, which asks conductor whether a resume is planned and has it drop the plan (`PlannedResume` in `run_ops.rs`). One exception: the current ticket run of a queue item isn't cancelled, only its usage wait ends, and it stays `failed` so that a retry of the item resumes it (#4361). That writes conductor's usage columns, not the run's status. One more write goes past the operations: before the cancel of a failed run that waits for a usage reset, `release_ended_lease` (`workflow/manager/usage_resume.rs`) clears the lease the run's finished engine left (`owner_token`, `lease_until`), because `RunOps::cancel` refuses a run an engine holds and that lease runs on for a while. It does nothing once a waiter handed the run to a resume. It stays until runkon's cancel accepts a failed run whose lease has ended.
- **Stopping the agents** of a cancelled run and of its child runs.
- **Resumes that nobody asked for:** the usage waiter's and the queue runner's.

A resume by hand (`resume_run` in `conductor-core/src/queue/run_ops.rs`) goes to the root run of the tree. runkon refuses a run that is final, that is being cancelled or that an engine still holds, and a step the run doesn't have. Conductor then refuses a dismissed run, one that was just started, one without a worktree or a saved definition, and one that doesn't fit in the usage window. The caller starts the engine. The run of a queue item is the queue runner's to resume ([Resuming a queue item's run](queue.md#resuming-a-queue-items-run)).

### Usual times, ranks and slow steps

These come from `runkon-stats`, and conductor has no copy of them:

- the percentile (nearest rank) and the median (the lower middle value for an even count)
- the rank of a value among others, in whole percent, where a tie counts half
- the trust level that a number of samples gives
- the time intervals that working time is computed with

The rest stays in `conductor-core/src/workflow/`, because the crate's whole answers follow other rules or don't know conductor's tables:

- `estimation.rs`: usual step times, the blend with a plan's `estimated_minutes`, and the time left, from the completed runs of the workflow in the run's repo. A step's usual time counts its own waits for an outside source, such as for CI; the whole run and the time left leave every wait out. A step that overruns uses up only its own time, and a loop round is compared with the same round.
- `run_figures.rs`: which waits a run had, the runs it is ranked among, and the stored columns.
- `step_delay.rs`: the limits of `queue wait` with their fallback to all repos, the `[queue] stall_*` keys, the texts and `step_delay_reports`.
- `run_stats.rs`: the sums of a run tree, whose cost is in `agent_runs`.

`usage/rate.rs` and `usage/admission.rs` take the shared median too.

### Why the engine is a separate project

The workflow engine turned out not to depend on conductor's domain: resumable runs, parallel fan-out, human gates, loops and nested workflows apply to any agent pipeline. Keeping it in conductor-specific code tied it to one host. As runkon, conductor supplies its domain through the engine's traits (`conductor-core/src/workflow/runkon_bridge/`), and model vendors are separate crates that a host opts into. APIs can still break between alpha versions.

### The basic modules in conductor-base

Nineteen modules are the crate `conductor-base`: `error`, `config`, `db_base`, `git`, `github`, `private_names` and the like. They use each other and nothing above them, and the compiler holds that rule, because `conductor-base` doesn't depend on `conductor-core`. A change in `conductor-base` runs the tests of every crate, in verify and in CI, since all of them depend on it.

`conductor-core` re-exports the modules, so code in it and in the binaries keeps the paths `crate::error` and `conductor_core::error`. A test of a basic module that needs something from above is in `conductor-core`, in a file with the module's old path (`src/config.rs`, `src/db_base/migrations.rs` and others). For the tests of its own, `conductor-base` has a small stand-in for `db` that makes only the queue's tables.

When a basic module needs something from above, move that piece down into a basic module and re-export it from its old place, as `queue::priority` does with `queue_settings`. Or pass it in, as with the database: `db_base` holds the connections and the migrations and takes the two functions of the queue and the workflows that the migrations call (`MigrationSteps`). `db` passes them and re-exports the rest, so everything above the basic modules uses `db`. An `impl` of a foreign trait for a type of `conductor-base` has to be in `conductor-base`, and a method for such a type that needs something from above is an extension trait in `conductor-core`, as `NotifyHooksExt` is.

### Verify in conductor-verify

The crate `conductor-verify` has `pipeline::verify_run`, `verify_config` and `verify_plan`, with the small modules they need: the old setting names, `env_value` and the names of the tests in a file. It stands on `conductor-base` and doesn't know `conductor-core`, so an edit in it doesn't compile `conductor-base` again. `conductor-core` re-exports the modules under `conductor_core::pipeline`, their old place.

Three answers verify needs come from `.conductor/pipeline.toml`, which `conductor-core` reads: the repo's script endings, whether it may have `checks_after_review = "quick"`, and whether the device stage may be left to the base branch. The caller passes them in as a `VerifyHost` (`conductor-verify/src/pipeline/verify_run/host.rs`). `conductor-core/src/pipeline/verify_run/` fills it in and has `run_verify`, `run_quick`, `run_acceptance` and `record_result` without that parameter, which is what the CLI calls. The tests in `conductor-verify` use a stand-in host; a test that needs the real one is in `conductor-core`.

## How a workflow run executes

1. A surface starts the run:
   - MCP `conductor_run_workflow` validates the workflow, then starts the run in its own `conductor` process on the installed binary and waits for it to report the run ID, so the run outlives the MCP connection.
   - The CLI runs it in the foreground.
2. `conductor-core::workflow::coordinator` loads the definition, applies input defaults and hands the run to `runkon-flow`.
3. The engine walks the steps. Agent steps go through `RkActionExecutorAdapter` (`runkon_bridge/action_executor_adapter.rs`), which launches a headless `claude` subprocess. Script steps run `.conductor/scripts/*` with the run's variables in their env. Gates wait for a person.
4. `SqliteWorkflowPersistence` records `workflow_runs` and `workflow_run_steps`. Agent output goes to `agent_runs` and `agent_run_events`.
5. The running process renews a lease on the run. A run whose lease has expired can be resumed by another process: the [queue runner](queue.md#after-a-restart) does it by itself, also for a run outside the queue, and `conductor workflow resume` or `conductor_resume_run` by hand for a run outside the queue. A run that needs a place in a full pool ends its process and is `waiting` until it is resumed with its place: by the queue runner, or, for a run started outside the queue while no runner is live, by `conductor queue serve-outside`, which conductor starts for it ([Runs outside the queue in a pool](queue.md#runs-outside-the-queue-in-a-pool)).
6. Surfaces show progress by reading the database. Notification hooks fire on run, gate, agent-run and worktree events ([notification-hooks.md](notification-hooks.md)).

## How the MCP server picks up a new build

The installed `conductor` is also the MCP server, `conductor mcp serve`, which a Claude Code session starts once and keeps. From 0.52.1 on it goes on as a newly installed build by itself, on the same connection, so an install needs no `/mcp reconnect conductor` (#4699). A server from before 0.52.1 still needs one last reconnect; `finish.sh` names each such session.

- **When:** its own file on disk is another build than the one running (what `conductor dev processes` calls stale: both commits known and different), and no request is being answered. It looks before it passes on a request and every 30 seconds in between, which is a `stat` unless the file changed. A long call such as `conductor_wait_run` holds the switch off until it is answered; it is never cut short.
- **Whether the file starts:** `<file> --version` must name its commit, and the hidden `<file> mcp handoff-check` must name the handoff format this build writes. A file that fails either, such as a build from before 0.52.1 installed for a rollback, changes nothing, and is tried again only once the file changes.
- **How:** the server `exec`s the file with the same path and arguments, with the protocol streams back on fd 0 and 1, so it keeps its process ID and the connection. A handoff goes with it, in an unlinked temp file whose fd is in `CONDUCTOR_MCP_HANDOFF_FD`: the params of the client's `initialize`, the input it read and didn't handle yet, and the run subscriptions.
- **Then:** the new build registers over the same process record, resumes with rmcp's `serve_directly` without a new handshake, subscribes the client to the same runs again, and sends `notifications/tools/list_changed` and `notifications/resources/list_changed`, which the server declares from the start. Claude Code then fetches the tools again. On stderr it logs `conductor mcp serve: continuing as build <new> (from <old>)`.
- **Nothing half done:** the server reads its input itself (`conductor-cli/src/mcp/swap/transport.rs`) rather than through rmcp's stdio adapter, which keeps read bytes where they can't be handed over. It reads only on readiness, on a non-blocking fd; each write holds a lock, which the switch takes, and so does each poll of the subscriptions. When the `exec` fails, everything is put back and the server goes on as it was.

It switches only on unix, and only when its input can be polled (a pipe, as Claude Code gives it) and its build knows its commit. The code is in `conductor-cli/src/mcp/swap/`.

## What is removed with a worktree

Deleting a worktree, the cleanup of merged worktrees, the ticket sync (for a closed ticket whose PR merged), the reaper of merged and abandoned ones and the rollback of a failed create all remove the worktree the same way (`remove_worktree_dir` in `conductor-core/src/worktree/git_helpers.rs`):

- **Its folder**, with everything in it.
- **Its local branch.** A rollback removes the branch only if that create made it. The cleanup of merged worktrees also deletes the remote branch; the ticket sync doesn't.
- **Its Xcode build folders** (macOS): the direct children of `~/Library/Developer/Xcode/DerivedData` whose `info.plist` has a `WorkspacePath` inside the worktree. They go only once the worktree's folder is really gone. A symlink, and a folder without a readable `info.plist` or that key, such as `ModuleCache.noindex`, stay. A failure is logged as a warning and doesn't fail the removal.

The reaper (`reap_stale_worktrees`) also removes build folders left by earlier worktrees: those whose project was inside the workspaces folder (`general.workspace_root`), when both the project and its worktree's folder are gone. It never touches the build folders of projects anywhere else, which includes a repo whose own workspace folder is outside `workspace_root`. The first pass on a Mac with many leftovers can take a while.

A custom DerivedData location set in Xcode isn't looked up. The code is in `conductor-core/src/worktree/derived_data.rs`.

## Database

SQLite at `~/.conductor/conductor.db`, with WAL mode, foreign keys on and a 5-second busy timeout. Versioned migrations in `conductor-base/src/db_base/migrations/` manage the schema. They belong to the module `db_base` of `conductor-base`; the module `db` of `conductor-core` (`src/db.rs`) runs them with the two functions they need from the queue and the workflows ([basic modules](#the-basic-modules-in-conductor-base)). [diagrams/database-schema.mmd](diagrams/database-schema.mmd) shows the schema, without the `runkon_*` tables, which the runkon crates create themselves. Key tables by domain:

| Domain | Tables |
|---|---|
| Repos and worktrees | `repos`, `repo_issue_sources`, `worktrees` |
| Tickets | `tickets`, `ticket_labels`, `ticket_dependencies`, `ticket_unresolved_blockers` (the GitHub blockers that aren't synced tickets, with their state), `ticket_closed_reads` (per repo: when counting closed GitHub issues starts and the last read of them that succeeded, for `GET /api/tickets/flow`) |
| Milestones | `milestone_syncs` (per repo: the last sync, its error, and when one was asked for), `milestones` (the open ones), `milestone_tickets`, `milestone_ticket_blockers`. Only for `GET /api/milestones`; the queue doesn't read them |
| Agent runs | `agent_runs`, `agent_run_events`, `agent_created_issues` |
| Workflows | `workflow_runs`, `workflow_run_steps`, `workflow_run_step_fan_out_items`, `workflow_run_waits` (runkon-flow's record of a run's waits for a pool place, such as a queue slot, or for an outside source, and of the gap between a failed or stopped run's end and its resume; working time leaves them out), `conductor_usage_waits` (conductor's own: a run's pauses for a usage limit, which working time leaves out too), `step_delay_reports` (the slow and stalled steps that `queue wait` has reported), `agent_stuck_signs` (the signs that an agent step is stuck, such as no change to its worktree in many turns, once per step occurrence and sign; [report](perf/stuck-signs-report.md)), `workflow_step_usage` (runkon-flow's record of each agent step attempt's tokens and cost), `runkon_flow_schema_versions` (the runkon-flow schema version conductor's migrations brought the workflow tables to) |
| Queue ([runkon-queue](queue.md#how-it-is-built)) | `runkon_queue_items` (the machine-wide milestone queue: one live item per ticket, ordered by `position`, with conductor's data in `payload`), `runkon_queue_parks`, `runkon_queue_after` (`queue retry --after`), `runkon_queue_claims`, `runkon_queue_attempts` (failed starts), `runkon_queue_send_backs` (each time an item was sent back to prepare, and why), `runkon_queue_results` (the verdicts of the ticket checks), `runkon_queue_runner` (one row: the runner's lease, heartbeat and stop request, and the items whose start it holds, with the reasons), `runkon_queue_runner_pause`, `runkon_queue_run_resumes` and `runkon_queue_gate_deaths` (how often a dead run was resumed). The usage hold and last error that `queue status` shows are in `_conductor_meta`, under `queue_runner_notes`, the time of `queue stop` under `queue_stopped_at`, and the process that serves runs outside the queue under `outside_runner` |
| Pools (runkon-pool) | `runkon_pool_specs` (each pool's size), `runkon_pool_places` (who has a place: a run's step, a queue item or, with [`conductor queue pool run`](queue.md#a-pool-place-around-a-command), a process), `runkon_pool_waiters` (who waits for one) |
| Pools (conductor) | `queue_pool_assignments` (the live assignments of workflows to pools), `queue_pool_sizes` (the size of each pool that an assignment made), `queue_pool_commands` (each command of `queue pool run` that holds or waits for a place, by its holder's ID: its program, purpose, run and step, for the pool list's `command`). A run keeps its pool in `workflow_runs.place_pool` |
| Queue actions (conductor) | `queue_actions` (who did a gate answer, `queue approve`, retry, fixing mark, recheck, queue pause or resume: a person or an agent, with its time and note). [`queue recap`](queue.md#what-happened-since) reads it, and the [milestone report](queue.md#how-long-a-milestone-took) reads the pauses |
| Device suites on base branches (conductor) | `queue_branch_suites` (per repo and base branch: the last good commit, the run going on, the last run and its result, and a hold after two failures), `queue_branch_suite_merges` (the queue's merges into the base since the last good commit). See [Device suites on the base branch](queue.md#device-suites-on-the-base-branch) |
| Other | `notification_log`, `usage_readings` |

### How a commit waits for the disk

Every read-write connection sets `synchronous = NORMAL` with WAL (`conductor-base/src/db_base/mod.rs`). A commit then doesn't wait until the WAL is on the disk: SQLite syncs at checkpoints. That keeps a busy disk from holding the write lock for seconds, and other connections from giving up after the busy timeout. It covers `open_database`, the compat openers, and the connections conductor opens and configures for runkon's stores, which it passes to their `open_checked`: the queue runner's queue, pool and wake-signal stores, the pool stores of runs and of the API server's pool routes, and the notification dedup store. The read-only openers never write and leave the setting alone.

Migrations, runkon's store migrations included, run at `synchronous = FULL`, and the connection switches to `NORMAL` once they finish, so a schema change is on the disk before anything relies on it.

What it can lose:

- **A crash of conductor alone** (a panic, a kill, a closed terminal) loses nothing: a commit is in the WAL file, which the operating system writes out.
- **A power cut or an operating system crash** can lose the last commits since the last checkpoint. The database stays consistent: it opens as it was at an earlier commit, never half-written.

A lost commit is safe to repeat for each step that changes something outside conductor. A merge step looks the PR up on GitHub and skips one that is already merged, and the queue finds a merge it missed on GitHub too. Pushing the same commit again pushes nothing. A gate answer takes effect only through the database, so a lost one leaves the gate waiting and a person answers again. A release step looks the release up with `gh release view` and makes none that is there.

### Unused tables and columns that stay

Don't drop these in a cleanup:

| Unused | Why it stays |
|---|---|
| `conversations`, `agent_runs.conversation_id` | Dropping the table makes every insert into `agent_runs` fail on its foreign key (#3795) |
| `agent_run_steps`, `agent_runs.plan` | No longer written. The TUI showed the plans of old runs from `agent_run_steps` (#3810) until it was removed in 0.56.0; dropping them is a migration of its own |
| `push_subscriptions` | Left in place when browser push was removed (#3805) |
| `feedback_requests.options_json`, `feedback_requests.timeout_secs` | No longer written: only agents' questions had options and timeouts, and they were removed in 0.56.0 (#4829). Old rows keep theirs, and `GET /api/agent/runs/{id}/feedback` still returns them |

### Schema compatibility

A binary refuses to open a database whose schema version is newer than it knows. So the first binary built from a branch with a new migration that opens `~/.conductor/conductor.db` migrates it and locks out every older installed binary: the MCP server, the API server and the `conductor` that workflow script steps call. Upgrade them together ([releasing.md](releasing.md#after-pulling-a-release)), and never run a new-migration branch's build against the real home. Use a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset.

Up to migration 115, conductor migrated the workflow tables itself (runkon#131) and didn't run runkon-flow's own `migrate` on them, so what a runkon-flow schema version added came from a conductor migration. Migration 108 brings them to runkon-flow's schema 7 (runkon 0.22.0-alpha): the step columns `progress`, `last_output_at`, `script_file` and `script_layer`, which every step read names, the `workflow_runs` indexes that `list_runs` reads by, and `runkon_wake`, the wake counter the pool, queue and workflow tables share. Migration 109 brings them to schema 8 (runkon 0.23.0-alpha): `workflow_step_usage`, where the engine records each agent step attempt's tokens and cost, which `list_runs` sums per run, and its `run_id` index. It also records version 8 in runkon-flow's own `runkon_flow_schema_versions`. Migration 110 brings them to schema 9 (runkon 0.24.0-alpha) and records it there: it rebuilds conductor's older `workflow_run_waits` in runkon-flow's shape and keeps its rows, with a queue-slot wait as a `pool` wait for `agent`. runkon-flow's store then opens the pool waits itself, and conductor writes only the `stopped` gap of a run it resumes, because it reopens the run before the engine starts. The usage-limit pauses moved to `conductor_usage_waits`: runkon-flow's reader refuses a `kind` it doesn't know, so one such row would break every read of that run's waits. Conductor's own cost figures (`run-stats`, the queue and the app) still come from `agent_runs` and the run's figures.

**runkon-flow migrates the workflow tables from migration 117 on** ([#4418](https://github.com/devinrosen/conductor-ai/issues/4418)). Migration 117 is conductor's last migration of them. It rebuilds `workflow_runs` and `workflow_run_steps` in one transaction in runkon-flow's shape: runkon-flow's `CHECK`s on `status` and `role` (which add `agent`), no `CHECK` on `trigger`, and runkon-flow's `NOT NULL` and defaults for its columns. Every column, row, index and trigger is kept, and so are conductor's foreign keys and `ON DELETE CASCADE`. The two conductor indexes that duplicate runkon-flow's, `idx_workflow_run_steps_status_gate` and `idx_workflow_runs_parent_wf`, are dropped, and runkon-flow's `idx_steps_status_gate`, `idx_workflow_runs_parent_workflow_run_id` and `idx_workflow_runs_status` take their place. An error leaves the database as it was, at its old version. From then on every open runs the migrations in a fixed order:

1. conductor's migrations up to and including 117;
2. runkon-flow's own migration (`create_canonical_schema`), outside a transaction, skipped when `runkon_flow_schema_versions` is already at the version the binary knows;
3. conductor's later migrations (`LATER_MIGRATIONS` in `conductor-base/src/db_base/migrations.rs`), which may use what runkon-flow's adds.

A database that is already past 117 gets runkon-flow's migration before the first later one it lacks. Conductor keeps its own columns in these tables, and runkon-flow keeps them when it migrates. **A new conductor column in these tables starts with `conductor_`**, so that a later runkon-flow column can't have its name; the columns that were there before keep their names. Two tests in `db_base/workflow_table_rules.rs` keep to this: one fails when a new conductor column lacks the prefix or a conductor column has the name of a runkon-flow column, and one fails when a file with SQL on `workflow_runs`, `workflow_run_steps`, `workflow_run_step_fan_out_items`, `workflow_step_usage` or `workflow_run_waits` isn't on `db/workflow_table_sql_files.txt`, or a listed file has none any more. So no file gets new SQL on these tables, and the list only shrinks.

Migration 112 only adds indexes, for the statements that read all agent runs or workflow runs ([#4348](https://github.com/devinrosen/conductor-ai/issues/4348)): `agent_runs` by status (active runs only), `started_at`, `ended_at` (runs with a cost) and `runtime` (taken-over sessions), and `workflow_runs` by `started_at`. The SQL file says which statements each one serves.

Migration 113 adds `ticket_unresolved_blockers` ([#4324](https://github.com/devinrosen/conductor-ai/issues/4324)). It starts empty: each repo's next ticket sync fills it. See [When a blocker counts as done](queue.md#when-a-blocker-counts-as-done).

Migration 114 adds the four milestone tables ([#4323](https://github.com/devinrosen/conductor-ai/issues/4323)). They start empty: the API server fills them in the background when a client asks for the [milestones](user-guides/getting-started-web.md#milestones), and after the queue merged a ticket of the repo.

Migration 116 adds `queue_actions` ([#4004](https://github.com/devinrosen/conductor-ai/issues/4004)), which starts empty, and records when it was added as `queue_actions_since` in `_conductor_meta`: [`queue recap`](queue.md#what-happened-since) shows a gate answered before that time as "not recorded". It also adds an index on `workflow_run_steps.gate_approved_at` (answered gates only), so the recap finds those answers without reading every step.

Migration 120 adds `queue_branch_suites` and `queue_branch_suite_merges` ([#4491](https://github.com/devinrosen/conductor-ai/issues/4491)). It runs after runkon-flow's migration of the workflow tables. Both start empty: a repo's merges are counted from the first one after `[queue.branch_suites]` is added to its `pipeline.toml`.

runkon-queue, runkon-pool and runkon-flow keep their own tables in the same file, each with its own schema version (`runkon_queue_schema_versions`, `runkon_pool_schema_versions`, `runkon_flow_schema_versions`). A binary refuses a database where any is newer than it knows, too, with the same message for each, naming the crate, and migrates one where any is older. So a branch that only moves to a runkon with a newer schema is a new-migration branch, even when conductor's own version stays the same. runkon-pool's schema 5 (runkon 0.24.0-alpha) adds the columns `unlimited` and `external` to `runkon_pool_specs`, for the [`external` pool](queue.md#the-external-pool). A database without those tables gets them at the first open. Since 0.36.0, a database that still has the queue of 0.34, which 0.35 moves to those tables, is refused with nothing changed ([upgrading](queue.md#upgrading-from-034)). Where conductor opens a newer database in compatibility mode, it logs a warning instead.

`conductor pipeline schema-versions` prints every schema version a binary supports, one `<name>`, `<table>`, `<version>` line each, without opening a database. The pipeline uses it to keep a branch's build off the real database (`.conductor/scripts/lib-branch-home.sh`, #3469, #4110): before the dry-run smokes and the release's downstream smokes, it compares each version with the real database's. When the build would raise any of them, the smokes run on a copy. When any is newer in the database, or one can't be read (a `conductor` without the command counts), the build doesn't run. As a second check, `verify.sh` reads all the versions from the database before and after its checks, and fails naming each schema that changed.

`CONDUCTOR_DB_PATH` names the database file and wins over `CONDUCTOR_HOME`, so when it is set, a scratch `CONDUCTOR_HOME` moves everything except the database. Conductor sets the variable itself for some processes it starts, such as the queue runner. To keep it from reaching agent and script steps, each conductor binary removes it from its own environment at startup when it only repeats the default, `<its home>/conductor.db` (`config::drop_redundant_db_path_env`, #3828). A value that names any other file is kept, and everything the process starts inherits it. Unset it yourself anyway: the shell you are in may have such a value, or have been started by an older conductor.

**A debug build refuses to migrate the real database** ([#4601](https://github.com/devinrosen/conductor-ai/issues/4601), `db_base/dev_guard.rs`). `open_database`, `open_database_compat` and `open_database_compat_with_busy_timeout`, every opener that migrates, so hooks and drain threads too, check before anything is migrated, and fail when all of these hold:

1. the binary is a debug build (`debug_assertions`);
2. the file existed before the open, and is the default database of the user's home, `~/.conductor/conductor.db` from `HOME`, compared after resolving symlinks, however it was named: no setting, `CONDUCTOR_HOME` or `CONDUCTOR_DB_PATH`;
3. a schema in it is older than the binary's: conductor's own, or runkon's flow, queue or pool schema (a store whose tables are missing counts as older);
4. `CONDUCTOR_ALLOW_DEV_MIGRATION=1` isn't set.

The error names the database, each older schema with its version and the build's, says that nothing was changed, and gives the scratch home command (`env -u CONDUCTOR_DB_PATH CONDUCTOR_HOME="$(mktemp -d)" …`), `./install-cli.sh` and the override. A default database that doesn't exist yet, or one already at the binary's schemas, opens as before, and so does any other file. Release builds leave the check off, so `install-cli.sh` and `scripts/release/finish.sh` migrate as before. A release build run from `target/release` isn't covered either: the rule above still holds for it, and so does a scratch home for anything that writes.

## Further reading

- [VISION.md](VISION.md): why conductor exists and where it is going
- [workflow/engine.md](workflow/engine.md): engine design
- [workflow/language.md](workflow/language.md): the `.wf` language
- [diagrams/](diagrams/): Mermaid diagrams of the schema, data flow and state machines
- [development.md](development.md): building, testing, CI and pipeline changes
- [milestones.md](milestones.md): planning a milestone, starting it in the queue, changing it, merging its PRs
- [releasing.md](releasing.md): the release process
- [private-names.md](private-names.md): the check that keeps a private registered repo's names out of posts to public repos

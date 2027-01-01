# Getting Started with the Conductor CLI

This guide is for teams that want to use `conductor` as a standalone command-line tool — running workflows, managing worktrees, and interacting with agents — without the TUI or API server running.

For every command, argument and option, see the [CLI reference](../cli/README.md), generated from the `--help` text.

## Prerequisites

- **macOS or Linux**
- **[`gh` CLI](https://cli.github.com/)** — authenticated (`gh auth login`)
- **[Claude Code CLI (`claude`)](https://docs.anthropic.com/en/docs/claude-code)** — installed and authenticated
- **Git**
- **[rustup](https://rustup.rs/)**, to build it

Setting up a new machine or account? [From an empty account to your first ticket](new-account-setup.md) has every step in order.

## Installation

### Download a release binary (recommended)

> Release binaries are not yet published. See [Build from source](#build-from-source) below.

### Build from source

```bash
git clone https://github.com/devinrosen/conductor-ai.git
cd conductor-ai
./install-cli.sh      # builds it and installs it in ~/.cargo/bin
```

Verify:
```bash
conductor --help
```

## One-time setup

### Register your repo

```bash
# If you already have a local checkout:
conductor repo register https://github.com/your-org/your-repo --local-path ~/path/to/repo

# If you want conductor to clone it:
conductor repo register https://github.com/your-org/your-repo
```

Conductor stores all state in `~/.conductor/conductor.db`. Nothing is written into your repo except the `.conductor/` directory (workflows, agents, prompts) which you manage yourself.

### Ticket sync

```bash
conductor tickets sync               # every registered repo
conductor tickets sync your-repo     # one repo
```

This pulls the repo's issues (and their dependency links) into conductor. The MCP tool `conductor_sync_tickets` and the TUI's background sync do the same. `tickets sync` and the MCP tool's full sync also ask the API server to sync the milestones of each GitHub repo they synced, which the background syncs don't.

**A repo renamed on GitHub.** At the start of a full sync, conductor asks GitHub for the repo's current name (`gh api repos/<owner>/<repo>`, which follows a rename or transfer). If the name changed, ignoring case, it:

- updates the repo's saved remote URL to the new `owner/repo`, keeping its form: an https URL stays https, a `git@github.com:` URL stays SSH, and a `.git` suffix stays only if it was there;
- updates the repo's GitHub issue source, but only when it pointed at the old name (a source that points at another repo is left alone);
- logs one info line, for example `repo your-repo was renamed on GitHub: your-org/old-name → your-org/new-name; updated its remote URL and issue source`.

The sync then runs as usual, so dependency links GitHub reports under the new name resolve on that same sync. If the lookup fails (offline, a `gh` error, a deleted repo), or another registered repo already has the new name, nothing changes and the sync goes on; in the second case conductor warns that both repos claim the name. The repo's slug, local path and workspace directory stay as they were; change them with [`conductor repo update`](#renaming-or-moving-a-registered-repo). A Jira-only repo skips the lookup, and a single-ticket refresh doesn't check for a rename.

### Renaming or moving a registered repo

`conductor repo update <slug>` changes a registered repo in place (MCP: `conductor_update_repo`). The repo keeps its id, so its tickets, worktrees, workflow and agent runs, and queue items stay attached. Unregistering and registering again would cut them off.

```bash
conductor repo update old-name \
  --remote-url https://github.com/your-org/new-name \
  --slug new-name \
  --local-path ~/src/new-name \
  --workspace ~/.conductor/workspaces/new-name
```

Each flag works on its own:

- **`--remote-url`** saves the new URL and repoints the repo's GitHub issue source when it named the old `owner/repo`. This is the manual form of the rename fix that ticket sync applies. It is allowed at any time, and refused when another registered repo already has that `owner/repo`.
- **`--slug`** is refused when another repo has the new slug. Conductor doesn't edit `~/.conductor/config.toml`: afterwards it lists the keys that still name the old slug, the `[repos.<old>]` tables and the `[[notify.hooks]]` with `repo = "<old>"`, for you to rename. The workspace directory keeps its path unless you also pass `--workspace`. Old runs keep the label they were started with.
- **`--local-path`** and **`--workspace`**: conductor moves no folders. Move the main checkout and the workspace yourself first, then pass the new paths. The new `--local-path` must be the top level of a checkout whose `origin` names the same `owner/repo`. Conductor rewrites the saved worktree paths and runs `git worktree repair` from the main checkout, so the main checkout and each worktree find each other again. A worktree whose folder isn't at its new location is reported. When you pass only `--workspace` and the main checkout sits inside the old workspace (the default `<workspace>/main`), its path moves with it.

`--slug`, `--local-path` and `--workspace` are refused while any of the repo's workflow runs is pending, running or waiting at a gate, or any of its queue items is running, gated, approved or merging; the refusal names each one. Every check runs before anything is written, so a refused update changes nothing.

## Running workflows

### Against a PR (no worktree needed)

The fastest way to run a workflow on a PR — no registration, no worktree. Conductor shallow-clones the PR branch to a temp directory, loads the workflow from that repo's `.conductor/workflows/`, runs it, and cleans up.

```bash
conductor workflow run draft-release-notes --pr https://github.com/your-org/your-repo/pull/42

# Short-form reference also works:
conductor workflow run draft-release-notes --pr your-org/your-repo#42

# Pass inputs:
conductor workflow run publish-docs --pr your-org/your-repo#42 --input force=true
```

The workflow must exist in the PR branch's `.conductor/workflows/` directory and must have `targets = ["pr"]` in its meta block.

### Against a registered repo + worktree

```bash
# Create a worktree from a ticket or branch name:
conductor worktree create my-repo fix-login-bug

# List available workflows:
conductor workflow list my-repo fix-login-bug

# Run a workflow:
conductor workflow run ticket-to-pr my-repo fix-login-bug --input ticket_id=PROJ-123

# Small change with clear acceptance criteria (no plan step):
conductor workflow run quick-fix-pr my-repo fix-typo --input ticket_id=PROJ-124

# Dry run (agents with can_commit = true will not commit or push):
conductor workflow run ticket-to-pr my-repo fix-login-bug --dry-run

# From inside a worktree, the repo and worktree come from the current directory:
cd ~/.conductor/workspaces/my-repo/fix-login-bug
conductor workflow run ticket-to-pr

# Against a ticket with no worktree (a ULID, '#42' or 42 with --repo, or my-repo#42):
conductor workflow run ticket-to-pr --ticket '#42' --repo my-repo
```

With no `<repo> <worktree>` and no `--pr`, `--repo`, `--workflow-run` or `--ticket`, `workflow run` uses the registered worktree holding the current directory and names it on stderr. An explicit `<repo> <worktree>` always wins. To run on a worktree with its ticket, link them (`conductor tickets link 42 my-repo fix-login-bug`) and run on the worktree: the run takes the linked ticket.

`ticket_id` takes an issue number of the run's repo (`123`, `#123` or `my-repo#123`), another source ID such as a Jira key, or a ticket ULID; a ticket of another repo is refused. To look a ticket up first, run `conductor tickets get my-repo#123` (or `--repo my-repo`). Without a repo, a number means the current directory's repo, then the only repo that has it; if several do, the command lists them and fails.

**Choosing a workflow.** Use `quick-fix-pr` for changes to a few files with clear acceptance criteria, prompt and workflow edits, and small bugs. It has no plan step and runs one review plus at most one re-review, then hands off to a human if the PR still has blocking findings. Use `ticket-to-pr` (the default) for anything that needs a plan. When its plan finds the ticket already fixed on the base branch, `ticket-to-pr` stops after the plan, comments the evidence on the issue and ends `completed` with "No change needed"; closing the issue is up to you.

### Validate a workflow before running

```bash
# Against a local directory (no DB registration required):
conductor workflow validate publish-docs --path ~/path/to/repo

# From a registered repo's main checkout (or any subdirectory of it):
conductor workflow validate create-gh-issue

# Against a registered worktree:
conductor workflow validate ticket-to-pr my-repo fix-login-bug

# Every workflow in the repo, plus the embedded workflow templates:
conductor workflow validate --all --templates --path ~/path/to/repo

# Also smoke-start it: a recorded dry run that skips script steps, auto-approves
# gates and cancels at the first agent step. No model calls, no side effects.
conductor workflow validate ticket-to-pr my-repo fix-login-bug --dry-run --input qualify=false
```

Validation runs the same checks a run starts with: the DSL parses, agents, schemas and scripts exist (workflow-local files first, then shared ones), there are no cycles, and every gate type, executor and foreach item provider is registered. A `{{variable}}` that is not an input, a built-in or something a script exports is reported as a warning. A script's export counts only for steps that run after it (or in the same loop), and keys are read from the script's JSON output, so a key it builds dynamically isn't seen.

`--dry-run` then starts each workflow that passed, so registries, gate resolvers and input defaults are exercised for real. It reports `SMOKE PASS` with the agent step it stopped at and the run ID, or `SMOKE FAIL` with the failing step, and exits non-zero on a failure. With `--all`, a workflow whose required inputs have no default is skipped. No script step runs, so it's safe on any worktree. A smoke's run and its child runs end `cancelled`, and run lists hide them (`conductor_list_runs` and `GET /api/workflows/runs` take `include_dry_run` to show them). The agent runs that drive a smoke are cancelled and hidden from agent-run lists too (`conductor_list_agent_runs` takes `include_dry_run`), so a smoke sends no `agent_run.*` notification.

Add `--json` (with `--dry-run`, not with `--templates`) for scripts: stdout then carries only JSON, one object per smoke target per line, with `workflow`, `status` (`pass`, `fail` or `skip`), `run_id`, `stopped_at` (`{workflow, step, kind}`), `warnings`, `error` and `missing_inputs`. A workflow that fails the static checks or can't be loaded is a `fail` object. The human output and the exit code are unchanged; a named workflow with a missing required input is a `fail` with `missing_inputs` set.

`--path` inside a registered worktree behaves like `<repo> <worktree>`; inside a registered repo's checkout it gives a repo-level target; any other directory is used as-is without the database. A repo-level `--dry-run` (from the main checkout) only smokes workflows whose `targets` include `repo`: a named workflow that doesn't fails and says which worktree argument is missing, and `--all` skips it.

## Comparing a repo's pipeline with conductor's

```bash
conductor pipeline drift [--repo <slug>] [--base <ref>] [--json]
```

Compares the repo's `.conductor/` files in `workflows`, `scripts`, `agents`, `prompts`, `schemas` and `tests` (recursively; top-level files such as `config.toml` are per-repo configuration and are not compared) with conductor-ai's pipeline base (or a git ref), and lists:

- **unchanged copies:** identical to the reference
- **overrides:** different from the reference, with lines added and removed (`binary` for non-UTF-8 files)
- **missing:** in the reference, not in the repo
- **repo-only:** not in the reference

The reference is, in order: `--base <ref>`, the base pinned in the repo's `.conductor/pipeline.toml` (see below; fetched on first use), the installed conductor's tag (`vX.Y.Z`). An invalid `pipeline.toml` is an error, never a silent fallback. A git ref is read from git objects, never a working tree: from a registered conductor-ai checkout when it has the ref, otherwise from a bare clone cached at `~/.conductor/cache/pipeline-base/conductor-ai.git`. The first use without a checkout clones `https://github.com/devinrosen/conductor-ai` over the network, and a ref the cache lacks is fetched. Without `--repo` the command compares the git repo of the current directory and needs no database, so CI can run it; `--repo` opens the database read-only to find the slug.

Exit status: 0 with no drift, 2 when there are overrides or missing files (unchanged and repo-only files aren't drift), 1 on an error. `--json` prints the same four lists plus `base_ref`, `base_commit`, `base_source` (`checkout`, `cache` or `pinned`), `base_checksum` (pinned base only) and `drift`; the MCP tool `conductor_pipeline_drift` returns that JSON, with drift in the payload rather than as an error.

## Pinning the pipeline base

Each conductor release carries a **pipeline base**: the generic part of conductor-ai's `.conductor/` (workflows, scripts, agents, prompts, schemas and their fixture tests), attached to the GitHub release as `conductor-pipeline-base-X.Y.Z.tar.gz` with a `.sha256` file. A repo pins the version it uses in `.conductor/pipeline.toml`:

```toml
base = "0.24.0"
```

Unknown keys are refused, and a file without `base` is an error. Then:

```bash
conductor pipeline fetch [<version>] [--repo <slug>] [--force] [--json]
```

downloads the release asset into `~/.conductor/pipeline-base/<version>/` (the version defaults to the pin of `--repo` or of the current git repo), checks its SHA-256 before extracting, refuses archive entries outside `.conductor/<dirs>`, and moves the result into place only once complete. A version already cached is used with no network, so offline use works after the first fetch. `--force` downloads again. `CONDUCTOR_PIPELINE_RELEASE_URL` overrides the download location. Pinning a version whose release doesn't exist yet (or predates 0.24.0) fails with a message saying so. The checksum comes from the same release, so it catches corrupt downloads, not a compromised release. Nothing resolves from the base yet: today `drift` is its only consumer. See `pipeline/README.md`.

## Moving to a new pipeline base

```bash
conductor pipeline bump <version> [--repo <slug>] [--ticket <id>] [--from <branch>] [--dry-run] [--keep-stale] [--json]
```

moves a registered repo from its pinned base to a newer one and opens the PR (MCP: `conductor_pipeline_bump`). In a worktree `chore-pipeline-base-X-Y-Z` it rewrites the pin, deletes every `.conductor/` file identical to the new base's copy and every unchanged copy of the old base (listed separately; `--keep-stale` keeps those as overrides marked stale), warns about each deleted path named under `.github/`, and lists the overrides that remain with their line counts (never deleted). It then runs `conductor workflow validate --all` and the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr`, `quick-fix-pr` and `verify-and-merge`. Any failure stops before the commit, push and PR and leaves the changes in the worktree; otherwise it commits `.conductor/`, pushes and opens a PR with the deleted files, the overrides kept, the checks, `## Smokes` and the release notes of every version skipped. `--ticket` links the worktree so the `ticket-to-pr` and `quick-fix-pr` smokes find their ticket (without it they are skipped, not failed). `--dry-run` only prints what would be deleted and kept. Exit status: 0 when the PR was opened, 1 on an error or a failed check. A `#:schema` first line in `pipeline.toml` or `verify.toml` (below) gets the new version too; a file without one gets none. See `pipeline/README.md`.

## Editor completion for the settings files

conductor has a JSON Schema for each of its settings files (#4425, conductor 0.49.0+): `~/.conductor/config.toml`, and a repo's `.conductor/pipeline.toml` and `.conductor/verify.toml`. Each is made from the code that reads the file, with every key's description, default and allowed values, so an editor completes a key and marks a misspelled one or a value of the wrong type before conductor reads the file. The TOML language server [Taplo](https://taplo.tamasfe.dev/), and the editor extensions built on it such as Even Better TOML for VS Code, find the schema by a first line in the file. For `~/.conductor/config.toml`, with your conductor's version:

```toml
#:schema https://raw.githubusercontent.com/devinrosen/conductor-ai/v0.49.0/docs/schemas/config.json
```

or, without the network, a copy of your installed conductor's schema:

```bash
conductor pipeline schema config > ~/.conductor/config.schema.json
```

and `#:schema ./config.schema.json` as the first line (a path is read from the file's own folder). `conductor pipeline schema` takes `pipeline`, `verify` or `config`, and reads no settings file, so its output holds no value of yours, such as a token. When conductor saves `config.toml` itself (a setting it changes for you, or a migration), it writes the file without its comments, so the `#:schema` line goes too: add it again, or give the schema to the editor in its own settings instead. A table without a fixed list of keys, such as `[general]`, accepts a key the schema doesn't know, as conductor does; the tables conductor checks (`[queue.priority]`, `[queue.watch_modes.<name>]`) refuse one. For the two repo files, see "Editor completion: `#:schema`" in `pipeline/README.md`.

## Monitoring runs

```bash
# List runs for a repo:
conductor workflow runs my-repo

# List runs for a specific worktree:
conductor workflow runs my-repo fix-login-bug

# Show step-by-step detail for a run:
conductor workflow run-show <run-id>          # --json prints the run with its steps
```

A running script step that [reports its progress](../workflow/language.md#script) shows it in `run-show`, such as `UI tests · 43 of 74 (last output 12s ago)`.

To block until a run (and its child runs) finishes, use `wait`:

```bash
conductor workflow wait <run-id> [--timeout <secs>] [--stall-after <secs>] [--through-gates] [--json]
```

It prints the final status, error, and last step. A non-terminal run with no lease or step activity for `--stall-after` seconds (default 60) is reported as stalled (exit code 3). The stall must persist for about 25 s of awake time before `wait` reports it, so a machine waking from sleep doesn't look like a dead engine. That doesn't mean the run ended: the engine may be dead, or a slow step may have tripped the rule. Check `conductor workflow active` or wait again before resuming with `conductor workflow resume`. The output (and `--json`) carries `stall_reason`, `last_signal_age_secs`, `lease_age_secs`, `step_activity_age_secs` and `stall_after_secs` so you can tell the two apart. Exit codes 2 (timeout) and 4 (gate) don't mean the run ended either. `wait` also returns, with exit code 4, as soon as a step in the run or a child run waits at a gate for a person. The output names the gate, its run, prompt, timeout, options and plan path, plus the `context` the step before the gate emitted in its FLOW_OUTPUT (for ticket-to-pr's plan gate, the plan's decisions and defaults; capped at about 8 KiB); approve it, then wait again. Pass `--through-gates` to keep waiting through gates. Agents can use the `conductor_wait_run` MCP tool instead (`through_gates: true` for the same opt-out).

| Exit code | Meaning |
|-----------|---------|
| 0 | Run completed |
| 1 | Run failed or was cancelled |
| 2 | Timeout (the run may still be going) |
| 3 | Stalled (no lease or step activity for `--stall-after`; the run may still be going) |
| 4 | Waiting at a gate (in the run or a child run) |
| 71 | `workflow run --wait` only: usage admission refused the run, so no run exists |

To start a run and wait on it in one command, with no run ID to copy, add `--wait` to `workflow run`:

```bash
conductor workflow run <workflow> <repo> <worktree> --wait [--json] [--timeout <secs>] [--stall-after <secs>] [--through-gates]
```

It starts the run as `--background` does (its own detached process, the same usage admission and `--force`), and prints the run ID right away on the first stdout line: `run_id: <id>`, or `{"run_id":"<id>"}` with `--json`. The rest of the output and the exit code are exactly `wait`'s. A usage admission refusal exits 71 before any run exists; any other failure before the run ID line exits 1 and prints no `run_id` line. Interrupting `--wait` (Ctrl-C, or killing it) stops only the waiting: the run keeps going, and `conductor workflow wait <id>` picks it up again. `--wait` can't be combined with `--background`. Both work for every registered target: `<repo> <worktree>`, `<repo> --pr <number>` (the PR's linked worktree), `--repo`, `--ticket` and `--workflow-run`. An ephemeral `--pr <url>` run without a registered repo can't be detached, so both are refused for it.

## Gates

When a workflow reaches a `gate human_approval` or `gate human_review` step, it pauses and waits. Use these commands to unblock it. Each one names the gate by its step ID, which `conductor workflow wait` and `conductor workflow run-show <run-id>` print:

```bash
# Approve (continue):
conductor workflow gate-approve <run-id> --step-id <step-id>

# Reject (fails the workflow, unless the gate has on_reject = continue: then the run
# goes on with the feedback, as iterate-pr's review stop does for another round):
conductor workflow gate-reject <run-id> --step-id <step-id> --feedback "Fix the DRY finding first"

# Approve with feedback (injected into next agent as {{gate_feedback}}):
conductor workflow gate-feedback <run-id> --step-id <step-id> "Focus on the auth module, skip UI changes"
```

For a ticket in the queue, `gate-approve` and `gate-reject` take `--ticket <repo>#<n>` instead of the run ID, and find the run that holds the gate. The step ID is still required: `step_id` of the item's `waiting_gate` in `conductor queue status --json`.

```bash
conductor workflow gate-approve --ticket <repo>#<n> --step-id <step-id>
```

If someone answered that gate before you, the command fails, says who and when, and changes nothing, even when a later gate is waiting.

The run continues on its own. If it belongs to a queue item and no queue slot is free, the command says that it waits for one; the answer is already recorded, and the queue runner has to be running to continue it.

## What needs you

`conductor needs-you` lists every open request for a person, across repos, oldest first: gates on runs outside the queue, queue items at a gate, failed, held for sign-off, not ready or already fixed, agent questions, Claude sessions that wait for a permission (`Permission`: answer it where the session runs), and runs outside the queue that failed. Requests someone has claimed (a failed queue item marked with `conductor queue fixing`) are listed too, with the claim's note and end time. With nothing open it prints `Nothing needs you.`

```bash
conductor needs-you
#  2h 14m  Merge: pipeline change  conductor-ai#3935  The PR changes the review pipeline: ...
#     40m  Failed                  conductor-ai#3926  The work failed: ...  (being fixed: lint, until 5:00 pm)
#     12m  Failed                  01JD0000000000000000000001  release: release not ready: a PR is open against release/1.2.0
conductor needs-you --json   # the body of GET /api/needs-you
```

Each line has how long the request has waited, its kind, its subject (`<repo>#<ticket>`, or the run ID when there is no ticket) and what it asks. `--json` prints the same JSON as `GET /api/needs-you`: each request with its actions, its claim and, when a gate asks, the `gate` to answer (`run_id` and `step_id`), and what it is about (repo, ticket, title, URL, workflow, run and PR, and `run_error`: why that run failed). The `conductor_needs_you` MCP tool returns the same JSON.

A failed run outside the queue shows its workflow and its error. It is a top-level run that failed, stopped or needs a resume, and ended in the last 2 days. It is left out when someone has dealt with it or another request covers it:

- a newer top-level run exists in the same worktree, whatever its status, cancelled included;
- it was dismissed, or it ended because a person rejected its gate;
- it refused on purpose, or waits for a usage limit to reset;
- it is a run of an open queue item, or of a base branch's device suites.

Resume it with `conductor workflow resume <run>`, start the workflow again, or take it off the list with `conductor workflow dismiss <run>` (`--undo` brings it back).

### In Claude Code's status line

`conductor statusline` prints the same requests as counts, with what is running, in one short line for the status line under every Claude Code session:

```text
● 2 decide ● 1 answer ● 1 fix  │  ▶ 2 running  │  queue 4 · running · parked 1
```

- **What needs you:** requests to decide (orange: plans, merges, releases, reviews and other gates), to answer (blue: agent questions and tickets that aren't ready) and to fix (red: failures).
- **Running:** the top-level workflow runs that are running now.
- **Queue:** the unfinished queue items, the runner's state, and how many items are parked. The state is the first that applies of `stopped` (no live runner), `paused` (`conductor queue pause`), `held` (the usage limit) and `running`.

A part that is zero is left out, and the line is empty when there is nothing to show. The command only reads the database, and on any error it prints nothing and exits 0.

To add it to another status line, join the two in the `statusLine` setting of `~/.claude/settings.json`:

```json
{
  "statusLine": {
    "type": "command",
    "command": "printf '%s  %s\\n' \"$(~/.claude/statusline.sh)\" \"$(conductor statusline --max-width 60)\"",
    "refreshInterval": 15
  }
}
```

- **`refreshInterval`** runs the command every 15 seconds. Without it Claude Code runs it only on session events, so an idle session keeps old counts. The counts are cached for 10 seconds and shared by all sessions, so the timer costs little.
- **`--max-width`** drops the queue, then the running runs, when the line is wider than that many columns. What needs you always stays. Without the flag the limit is `COLUMNS`, which Claude Code sets to the width of the whole terminal, so give a smaller one when another status line uses part of it.

`--no-color`, or `NO_COLOR` in the environment, prints the line without colors.


## The plan of the milestones

`conductor plan` lists the open milestones of each GitHub repo in the owner's order, which comes from `After: https://github.com/<owner>/<repo>/milestone/<number>` lines in the milestones' descriptions ([Naming a milestone](../milestones.md#naming-a-milestone)). Each line has the milestone's number, its title, how many of its tickets are closed out of all (umbrellas not counted) and its state: `running` (a ticket of it is in this machine's queue), `done` (all its tickets are closed), `waits for …` (the milestones it comes after that are still open, and the open blockers of its tickets outside it) or `ready`. Milestones with no order come last, under `no order given:`, by number.

```bash
conductor plan
conductor plan --repo my-repo   # repeat --repo for more repos
conductor plan --json           # the answer of the conductor_plan MCP tool
```

It reads only what the milestone sync stored and never asks GitHub. Each repo's line says how old its data is and why its last sync failed; when the data is older than 5 minutes, or the repo was never synced, it asks the API server for a sync and says `new sync requested`. Lines it can't follow, such as a circle or a title in place of an address, are warnings on stderr, and the command still exits 0.

## Resuming failed runs

```bash
# Resume from the last failed step:
conductor workflow resume <run-id>

# Restart from the beginning:
conductor workflow resume <run-id> --restart

# Resume from a specific step:
conductor workflow resume <run-id> --from-step implement
```

A run whose process died can be resumed too, about a minute later, although it still shows as running. A child run is resumed through the root run of its tree. A run that belongs to a queue item is resumed by the queue runner, and only while the item is failed ([Resuming a queue item's run](../queue.md#resuming-a-queue-items-run)).

## Embedding conductor in a project

If your team wants to run conductor workflows directly from a project repo without setting up the TUI or API server:

1. **Add a `.conductor/` directory** to your repo with your workflows and agents:
   ```
   .conductor/
   ├── workflows/
   │   └── publish-docs.wf
   └── agents/
       ├── build-docutil.md
       └── publish-docs.md
   ```

2. **Register the repo once** per developer machine:
   ```bash
   conductor repo register https://github.com/your-org/your-repo --local-path .
   ```

3. **Run workflows** from anywhere:
   ```bash
   conductor workflow run publish-docs --pr https://github.com/your-org/your-repo/pull/99
   ```

For PR-targeted workflows using `--pr`, no registration is needed at all — conductor resolves everything from the PR URL.

## Claude Code integration

Conductor provides an MCP server that gives Claude Code access to repos, tickets, worktrees, and workflow runs.

```bash
# Register the MCP server with Claude Code (claude mcp add --scope user):
conductor setup install

# Unregister (claude mcp remove --scope user):
conductor setup uninstall
```

`conductor setup install` needs `claude` on `PATH`. It runs `claude mcp add --scope user conductor -- <full path of conductor> mcp serve`, then checks the result with `claude mcp get conductor`. Running it again leaves the same registration alone and replaces one with another command. When `claude_config_dir` is set in conductor's config, the `claude` commands run with `CLAUDE_CONFIG_DIR` set to it. It also removes the `mcpServers.conductor` entry that older versions of conductor wrote, where Claude Code never read it. `conductor setup uninstall` runs `claude mcp remove --scope user conductor`, and succeeds when nothing is registered.

When `claude` is missing or one of its commands fails, `setup install` exits 1 and prints the command to run by hand, for example:

```bash
claude mcp add --scope user conductor -- ~/.cargo/bin/conductor mcp serve
```

After installing, restart Claude Code. The conductor MCP server will be available for tool use.

When a newer `conductor` is installed later, the running MCP server (0.52.1 and later) switches to it by itself, on the same connection, and Claude Code fetches the tools again; no `/mcp reconnect conductor` is needed. It waits until no call is being answered. A server from before 0.52.1 needs one last reconnect. See [How the MCP server picks up a new build](../architecture.md#how-the-mcp-server-picks-up-a-new-build).

### Session tracking plugin

To have interactive Claude Code sessions in conductor worktrees show up in conductor, install the plugin (`conductor setup install` prints these commands too):

```bash
claude plugin marketplace add devinrosen/conductor-ai
claude plugin install conductor@conductor-ai
```

See [plugin/README.md](../../plugin/README.md).

### Opening sessions from conductor

`conductor session open <repo> <worktree>` focuses the worktree's live Claude Code session in tmux. If none is live it resumes the newest past session, or starts a fresh one in a new window of the tmux session (default `work`, created detached if missing).

```bash
conductor session open my-repo feat-123-thing                 # focus / resume / start
conductor session open my-repo feat-123-thing --new           # fresh session even if one exists
conductor session open my-repo feat-123-thing --no-focus      # launch without switching the tmux client
echo "status?" | conductor session open my-repo feat-123-thing --prompt-file -
conductor session open my-repo                                # the repo's main checkout
```

Without a worktree it opens the repo's main checkout (its registered `local_path`), for questions, triage or starting workflows. It works the same way, except that conductor never generates a prompt there (neither template below applies; `--prompt` still works) and the window is named after the repo slug. It fails without opening a window when that directory is missing. Only sessions started in the checkout's root are tracked: one you start by hand in a subdirectory isn't found or resumed.

A fresh session is launched with `claude --name <slug>`, so you can recognise it in the Claude app's session list: the worktree slug, or the repo slug for the main checkout. `--window` doesn't change that name, and a resumed session keeps the name it has.

Other flags: `--prompt <text>`, `--window <name>` (default: the ticket key, or the worktree slug; the repo slug for the main checkout), `--no-focus` and `--json`. Inside tmux it switches to the window unless `--no-focus` is given (for scripts, or a manager session launching on someone's behalf); elsewhere, or with `--no-focus`, it prints `tmux attach -t work \; select-window -t <window>`. In the TUI, press `C` on a worktree. The `conductor_open_session` MCP tool does the same (omit `slug` for the main checkout) but never switches focus.

Configure it in `~/.conductor/config.toml`; a repo's `.conductor/config.toml` can override the two templates:

```toml
[sessions]
tmux_session = "work"
opener_template = "Work on {{key}} ({{title}}). Read {{url}} first."  # fresh session with a linked ticket
resume_template = "Where did we leave off?"                             # unset = no prompt on resume
```

Template variables: `key`, `title`, `url`, `source`, `branch`, `base`, `worktree_path`. Sessions launched this way always report to conductor: if the conductor plugin isn't enabled, conductor passes its hooks with `--settings`.

#### Taking over a headless run

When a workflow agent is stuck, step into its conversation instead of starting a fresh session:

```bash
conductor session take-over <run-id>            # [--window <name>] [--json]
```

This launches `claude --resume <session_id>` in the run's worktree, in a tmux window, the same way `session open` does. The session keeps its name. In the TUI, press `O` on a worktree's latest agent run, or on a workflow step's agent run. The `conductor_take_over_session` MCP tool does the same but never switches focus.

- **Finished runs only.** Only `completed`, `failed` and `cancelled` runs can be taken over. A running run is refused: stop it first (`x` in the TUI).
- **Your own permission mode.** The session starts in your normal interactive mode. It doesn't inherit `agent_permission_mode` or any flag the headless run used.
- **A new interactive run** records the takeover, with the same `session_id` and the headless run as its parent. The headless run keeps its own history, cost and status. The TUI shows "taken over → interactive session" on the headless run and "from step '<name>'" on the interactive one.
- **Headless never resumes it again.** Once a human has continued a session, no headless path (the structured-output correction, finishing an unfinished turn, the TUI and web prompts) resumes that `session_id`. They start a fresh session instead.
- Taking over a step's run doesn't change the workflow's state. If the run was already taken over and that session is live, the command focuses it.

## Checking Claude usage

```bash
conductor usage             # latest reading, an estimate of the current usage, and k
conductor usage --refresh   # run a minimal Claude probe now and record its reading
```

Agent runs record the 5-hour and 7-day usage windows as they go. `conductor usage` adds an estimate (the reading plus `k` points per dollar of cost recorded since it, never below the reading, restarting after the window resets) and the `k` it used. `k` is measured from past readings and run costs, falling back to 2.5 (5-hour) and 0.25 (7-day) points per dollar with fewer than 3 measured spans. When the latest reading is older than `probe_after_secs`, `conductor usage` runs a one-turn Haiku probe first; `--refresh` probes regardless of config. The `conductor_usage` MCP tool reports the estimate but never probes.

```toml
[usage]
probe = true            # false: never probe automatically
probe_after_secs = 600  # a reading older than this is stale
enabled = true          # false: never check a run before it starts
five_hour_max = 90      # refuse a run projected over this 5-hour percentage
seven_day_max = 95      # refuse when the 7-day estimate is over this
size_runs = 10          # a run's size is the median of this many recent runs
default_run_cost_usd = 5.0   # size when there is no history
default_run_minutes = 60
auto_resume = false     # true: resume a run that hit a usage limit once the window resets
auto_resume_jitter_secs = 60  # random delay added to the reset time
auto_resume_max = 3     # most automatic resumes per run
```

### Admission check before a run starts

`workflow run` and `workflow resume` (and `conductor_run_workflow` / `conductor_resume_run`, the TUI, and a resume through the API server) check that the run fits in the usage window before it starts. The run's size is the median agent cost of the workflow's last `size_runs` completed top-level runs, in the same repo, else in all repos, else `default_run_cost_usd`. The projection is the current estimate plus `k` x that size. A run is refused when the 5-hour projection is over `five_hour_max` and the window doesn't reset before the run would end, or when the 7-day estimate is over `seven_day_max`. The 7-day cap applies even when there is no 5-hour reading, as on an account without a 5-hour window; a run under it is then admitted (`no_five_hour_reading`). Dry runs, smokes, child workflows and workflows with no agent steps are never checked (the waiter below does check), and an unknown usage (no reading for either window and no probe result) is admitted.

A refusal names the current estimate, the run's projected points, the threshold and when the window resets (local time):

```
Not starting 'ticket-to-pr': 5-hour usage is ~72% now; this run is projected at +15.3 points ($6.10, median of 10 runs in this repo, x 2.50 pts/$) = 87.3%, over the 90% threshold. The window resets 2026-12-02 15:30 local. Re-run with --force (MCP and web API: force: true) to start it anyway.
```

### Resuming a run after a usage limit

When a top-level run fails because Claude hit a usage limit, conductor records `resume_after` (the rejected window's reset time) on the run. `workflow run-show`, `workflow active` (under "Waiting for a usage reset"), `conductor_get_run` and the TUI show it. A run with no known reset time stays an ordinary failure.

With `[usage] auto_resume = true`, conductor also starts a detached waiter, `conductor workflow resume <id> --after <ts>` (`--after` takes RFC 3339 or epoch seconds). The waiter records its PID on the run, sleeps until the reset time plus up to `auto_resume_jitter_secs`, runs the admission check and resumes the run from its failed step. If the check refuses, it waits for the next reset. It exits without resuming if the run was resumed, cancelled or deleted in the meantime. A run that keeps hitting the limit is resumed at most `auto_resume_max` times. The waiter's output goes to `<conductor dir>/logs/usage-waiter-<run id>.log`.

`workflow cancel <id>` (and `conductor_cancel_run`) on such a run stops the waiter and marks the run cancelled. The ticket run of a queue item stays failed instead, so that `queue retry --from-step` can [resume it early](../queue.md#resuming-a-queue-items-run). `conductor dev processes` lists waiters with the run each one is waiting to resume.

`--force` (or `force: true`) starts the run anyway; the decision, including the override, is recorded on the run and shown by `conductor workflow run-show`.

```bash
conductor usage check ticket-to-pr --repo my-repo --json   # the decision `workflow run` would make
```

`usage check` makes the same decision through the same code and exits 0 whether or not the run would be admitted; read `admitted` in the JSON.

## The milestone queue

One machine-wide queue records which tickets to work, in what order, against which base branch and with which workflow. `conductor queue run` starts a detached runner that works through it (see [the runner](../queue.md)).

```bash
conductor queue add my-repo --milestone 0.23.0 --base release/0.23.0   # open issues, in issue order
conductor queue add my-repo 101 102 --workflow quick-fix-pr             # or specific tickets
conductor queue add my-repo 100 --force                                  # an umbrella named explicitly
conductor queue status                                                  # state, run, PR, what each waits on
conductor queue status --all                                            # merged, closed and cancelled items too
conductor queue status --json
conductor queue wait --repo my-repo --timeout 3600                      # block until an item needs a person, a step is slow or stalled, or none is left
conductor queue move my-repo#102 --before my-repo#101
conductor queue remove my-repo#101
conductor queue clear --yes                                            # remove every item not in flight; without --yes it only lists them
conductor queue retry my-repo#101 --from-step verify                    # a failed item resumes from the recommended step, or this one; --start-over starts it over
conductor queue retry my-repo#101 --after my-repo#99                    # retry once #99 merges; it needs no person until then
conductor queue recheck my-repo#101                                     # run the ready check again on a ticket that hasn't started
conductor queue fixing my-repo#101 --note "fixing it on the PR"         # being fixed for 4 h (--for <hours>, --clear)
conductor queue run                                                     # start the runner (one per machine)
conductor queue stop                                                    # stop starting items; started runs keep going
```

`--base` defaults to the repo's default branch and `--workflow` to `ticket-to-pr`. `add` skips a ticket that is already queued or whose PR already merged into the base, and says why. It also skips an umbrella: an issue that other synced tickets (open or closed, any milestone or repo) name in a `Part k/M of #U` header; sync first so the parts are known. Naming an umbrella explicitly is refused unless `--force`. `move` and `remove` take `<repo>#<n>`, a bare number (an error if it matches in more than one repo), a ticket ULID or an item id; `remove` is refused while a run, gate or merge is in flight; an item whose run has ended (cancelled, failed with no resume coming, completed, stopped) can be removed at once, even with the runner stopped. A run whose engine died hasn't ended: start the runner to resume it, then cancel it.

An item is `ready` when every ticket that blocks it (a `blocks` dependency, in any repo) is done: its own queue item is `merged`, a PR that closes it merged into its base (its own queue item's base, else the dependent's base in the same repo, else the blocker repo's default branch), or it is closed as completed. Otherwise the item stays `pending`, and `status` names the blockers. A GitHub lookup that fails keeps the item waiting. GitHub ticket sync records no dependency edges, so a GitHub-only milestone shows every item ready until edges exist (Jira sync, or `conductor_upsert_ticket`, create them).

The runner starts `ready` items while one of the `[queue] max_concurrent` (default 1) agent slots is free, each after the usage admission check, in a worktree from the item's base branch. An item waits while another one with the same repo and base is approved, or merging and not waiting at a gate (`status` shows `waiting for #<n> to merge`), unless it is a retry that continues its run. A run gives its slot back between its agent steps and while it waits at a human gate (the item is `gated`); when it needs one again it waits for a free slot, in queue order with the ready items (`status` shows `answered at gate <step>; waiting for a free slot`); a run that completes with an approved review makes the item `approved`; any other ending makes it `failed` with a reason (stored as `parked` in the JSON), and the items that depend on it show as `waiting`. `conductor queue retry <ticket>` resumes a failed item's run from the recommended step, keeping its finished steps, and `--start-over` starts it over; a run that can't be resumed is refused with the reason. `status` shows the recommended command, such as `--from-step <step>` or `--start-over`. With `--after <ticket>` the item waits for that ticket to merge and is then retried, and `conductor queue fixing <ticket> --note <text>` marks a failed item as being fixed for a few hours; neither needs a person while it waits (see [Retry after another item, and being fixed](../queue.md#retry-after-another-item-and-being-fixed)). `queue status` shows the runner's PID, heartbeat and any admission hold. It hides finished (`merged`, `closed` and `cancelled`) items and counts them in its last line; `--all` shows them, and `--json` always has every item. On a terminal it colors the state; `NO_COLOR` turns that off, and `--color auto|always|never` overrides it. `queue wait` exits with a code for what happened: 0 nothing left to run, 2 timeout, 3 a step is stalled, 4 waiting at a gate, 5 an item failed or needs a sign-off, 6 the runner is gone, 7 a step takes longer than usual (see [Waiting for the queue](../queue.md#waiting-for-the-queue)).

## Tips

- **Model override:** Pass `--model claude-opus-4-6` to any `workflow run` to use a specific model for all agent steps.
- **Step timeout:** Default is 12 hours per step. Override with `--step-timeout-secs 3600`.
- **Continue on failure:** Use `--no-fail-fast` to run remaining steps even if one fails.
- **Multiple inputs:** `--input` can be repeated: `--input ticket_id=123 --input skip_tests=true`
- **Agent logs:** Agent output is written to `~/.conductor/agent-logs/<run-id>.log` in real time.

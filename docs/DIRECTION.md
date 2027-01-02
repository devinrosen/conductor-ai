# Conductor: Direction

**Date:** 2026-12-17 (replaces the versions of 2026-12-15 and 2026-04-16)

What conductor is now, and what that means for what gets built. It supersedes [VISION.md](./VISION.md), which stays as the founding design. It isn't a roadmap: priorities are the open issues and milestones.

## What conductor is

- **A personal tool.** It is open source, with no plan to promote it or build for other users. Don't add options, settings or docs for users who don't exist.
- **The pipeline is the product,** alongside the primitives underneath it (repos, worktrees, tickets, runs, the queue). Most of the work is now in the pipeline: the workflows, agents, scripts and their fixture tests, shipped to other repos as the versioned [pipeline base](../pipeline/README.md).
- **Work runs through the queue.** A milestone's tickets are queued and run one at a time, and the queue merges each approved PR. A person answers gates, signs off on pipeline changes and ships releases.

## Where things belong

- **Workflow files** (`.wf`) for order and control flow: which step runs, when, and what it is given.
- **Rust** (`conductor-core`, `conductor pipeline …`) for parsing and for decisions that need tests: review state, verify config, commit messages, queue readiness.
- **Shell** only for glue around `git` and `gh`. A script that starts making decisions moves them into Rust.
- **Agents** for judgement: planning, implementing, reviewing, verifying against the issue.

## Surfaces

- **Claude, through MCP,** is how the owner works with conductor day to day. New features for people go to MCP first.
- **The Apple app** is how a person sees and answers conductor outside a Claude session. On the iPhone it covers what needs a person away from the desk: gates, sign-offs, failures, the queue and run progress. On the Mac it grows into the desktop surface: first a menu bar app, then a native Mac window with what the desk needs that the phone doesn't, such as a run's step log. `conductor server run` is the API server behind it and keeps only the routes the app uses.
- **The CLI** is for setup, scripts and the pipeline's own steps.
- **The TUI was removed** (decided 2027-01-02, #4482, in 0.56.0). To look at another machine without it: `conductor queue status --server <name>` and `conductor needs-you --server <name>` read that machine's conductor server; over SSH, every reading command (`conductor queue status`, `needs-you`, `workflow list` and `show`, `worktree list`, …) reads that machine's database directly, with no server running; and the Mac and iPhone apps are the place to look around.
- **No web pages.** They were removed in 0.30.0, with the web-based desktop app; the native Mac app above replaces that, on the same server's API.

## How work is chosen

- **Work comes from use.** A conductor change should trace to a problem met while using it on a real ticket, in this repo or another one, not only to a postmortem of conductor running on itself. In the 45 days to 2026-12-12, 63% of agent spend went to conductor improving itself.
- **Prefer removing to adding.** A feature nobody uses is a cost on every change around it.
- **Releases are small and frequent:** a patch for fixes, a minor for a migration or a removal ([CLAUDE.md](../CLAUDE.md#choosing-the-version)).

## Several machines

Each machine runs its own conductor: its own database, queue runner and Claude account, for the repos that live on it. Nothing is shared between machines. The Apple app talks to every machine's `conductor server run` and merges what it shows, sending each action to the machine that owns the item. A conductor can also [read another machine's queue](user-guides/two-machines.md), with a key that changes nothing there. A queue spanning machines, or pools on several machines, waits until work could run on any of them; today each repo belongs to one machine.

## Library-first stays

There is no daemon. The binaries use `conductor-core` directly, SQLite in WAL mode handles concurrency, and the queue runner is a plain process. A background service comes only when a measurement calls for one. In the 45 days of runs to 2026-12-12 there was one lease failure and no database-lock failure.

## Related documents

| Doc | Role |
|---|---|
| [PHILOSOPHY.md](./PHILOSOPHY.md) | The jig metaphor: why conductor exists |
| [VISION.md](./VISION.md) | Founding design, kept as history |
| [architecture.md](./architecture.md) | Layers, crates, how a run executes |
| [queue.md](./queue.md) | The milestone queue |
| [pipeline/README.md](../pipeline/README.md) | The pipeline base |

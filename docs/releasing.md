# Releasing

How a conductor release is planned, built and finished. `CLAUDE.md` has the short list; this is the detail behind it.

Each release has a GitHub milestone and a `release/X.Y.Z` branch cut from `main`.

## Choosing the version

The rule for a minor (0.X.0) or patch (0.X.Y) release is in [CLAUDE.md](../CLAUDE.md#choosing-the-version). The migration part was already the practice: from v0.16.0 to v0.29.2 the schema version changed only in 0.X.0 releases (0.17.0, 0.18.0, 0.23.0, 0.24.0 and 0.28.0).

## Starting a milestone

The steps that take a planned milestone into the queue. Each is a command, so a session can repeat them; improve this list when a start goes wrong.

1. **Cut the release branch** from `main`, unless the milestone continues an open release (then from that branch). The version comes from [Choosing the version](#choosing-the-version).

   ```bash
   git fetch origin
   git push origin origin/main:refs/heads/release/X.Y.Z
   ```

2. **Record each dependency as a GitHub "blocked by" link**, not only in the issue text. The queue reads the links and holds an item until its blocker merges, across repos too. Words like "Needs #N" aren't read.

   ```bash
   gh api -X POST repos/<owner>/<repo>/issues/<n>/dependencies/blocked_by \
     -F issue_id=$(gh api repos/<owner>/<repo>/issues/<blocker> --jq .id)
   ```

3. **Sync the tickets**, a full sync (`conductor tickets sync conductor-ai`, or `conductor_sync_tickets` with no ticket), so new issues, milestones and links are known.
4. **Back up the database** when the milestone adds a migration or moves to a runkon with a newer schema: `sqlite3 ~/.conductor/conductor.db ".backup '$HOME/.conductor/backups/conductor-<date>-before-X.Y.Z.db'"`, then `PRAGMA integrity_check` on the copy. A backup made while conductor runs is consistent: `.backup` copies a snapshot.
5. **Queue the milestone against the release branch, never `main`:**

   ```bash
   conductor queue add conductor-ai --milestone X.Y.Z --base release/X.Y.Z
   ```

   Check `base_branch` in the result. An item queued against the wrong base can be taken out with `conductor queue remove` before its check or run starts, and added again.
6. **Start the runner** (`conductor queue run`; it reports itself if it already runs), then watch with `conductor queue wait --repo conductor-ai --json`. Each ticket gets its ready check first: a ticket held as not ready lists its questions, answered with a comment on the issue.

## Per-issue PRs

Per-issue PRs target the release branch and are squash-merged, one issue per PR, with a written commit message (not the default list of commits). The `verify-and-merge` workflow verifies a reviewed PR against its issue and squash-merges it ([workflow/verify-and-merge.md](workflow/verify-and-merge.md)).

**Parallel PRs can conflict without a textual conflict.** GitHub's mergeability check doesn't compile anything. After one PR merges into the release branch, merge the release branch into the next PR, build and test it, and let CI run again before merging. For PRs in the milestone queue, the queue does the merge and the build itself, and parks a PR that conflicts or no longer builds ([docs/queue.md](queue.md#bringing-the-new-base-into-the-next-prs)); `verify-and-merge` still runs the tests at each PR's turn. Two examples that both show as cleanly mergeable:

- two PRs that each add the same constant;
- one PR that adds a struct field, and another whose test builds that struct without it.

A PR that changes a pipeline script, a workflow or a template has extra checks: see [Pipeline changes](development.md#pipeline-changes).

## Release workflow

The `release` workflow runs steps 3 to 5 of [CLAUDE.md](../CLAUDE.md#steps) in order: the checks, the smokes, the release commit, the release PR with drafted notes, a person's approval, and the rebase-merge. Its steps, hooks and settings are in [pipeline/README.md](../pipeline/README.md#release-workflow). The sections below stay the manual steps, and the fallback when the workflow can't be used, for example when the release's own changes break it.

Start it from a worktree cut from the release branch, when the milestone is done:

```bash
conductor worktree create conductor-ai chore-release-X.Y.Z --from release/X.Y.Z
conductor workflow run release conductor-ai chore-release-X.Y.Z --wait --json
```

- **Not while the milestone queue runs an item.** The run needs the agent-run slot, so `check-release-ready` refuses while an item is running or merging, a ticket check is running, or an approved one is about to merge (`in_flight` in `conductor queue status --json`). Hold the queue with `conductor queue pause --let-merges-finish --reason "releasing X.Y.Z"`: the runner stays up, records the runs that end and merges what is approved, but starts nothing new. Start the release once `in_flight` is false, and run `conductor queue resume` after it. Don't use `conductor queue stop` for this: a stopped runner records nothing, so an item whose run or merge already ended stays `running` or `merging` and the check keeps refusing ([Pause and resume](queue.md#pause-and-resume)).
- **What it checks first:** the `X.Y.Z` milestone has no open issues, no PR is open against the branch, the branch contains `main`, its checks aren't failing, and (conductor-ai's `hook-release-check`) a patch release adds no migration. It refuses with every reason it finds.
- **What it runs:** the build, `cargo test --workspace`, clippy, the format check and `.conductor/tests/run.sh`; the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr` and `verify-and-merge` and of the workflows that call them, with the branch build (on a copy of the home when the release adds a migration; `ticket-to-pr` and `quick-fix-pr` get the repo's oldest open synced issue as `ticket_id`, since the release worktree has no linked ticket, and each skipped smoke shows its reason); and `smoke-downstream.sh` with the branch build. A failure stops the run before anything is pushed.
- **Then:** `bump.sh X.Y.Z` (skipped when the release commit is already there), the push to `release/X.Y.Z`, the notes from the merged PRs in the previous release's format, and the release PR with a `<!-- release-pr-only -->` block holding the rebase-merge instruction and the test results.
- **The gate**, in the TUI, the iPhone app or the CLI, shows the version, the PR, its checks (failed or unfinished ones that aren't required are listed with links, [details](../pipeline/README.md#checks-at-the-release-gate)), the test results, whether there is a migration, and the breaking changes. Read the notes in the PR before approving; edit them there if needed. Approve to rebase-merge the PR at the head shown; a push after the approval stops the merge. Reject with a note to leave the PR open: the note is posted on it and the run stops.
- **After the merge** it prints what is left: wait for the Release workflow to tag `vX.Y.Z`, then run `scripts/release/finish.sh X.Y.Z` from the main checkout ([Finishing](#finishing)). The run never runs `finish.sh` itself, because `finish.sh` reinstalls the `conductor` the run is using.
- **A resumed or repeated run** makes no second release commit and no second PR: it reuses the open PR, and its notes, as they are.

## Smoke before releasing

Before the release commit, using the `conductor` binary built from the release branch:

1. Smoke-start `ticket-to-pr`, `iterate-pr` and `review-pr` on the release branch with `conductor workflow validate --dry-run <name>` (`--input ticket_id=…` as needed).
2. Smoke the downstream repos against the release branch's pipeline base:

   ```bash
   CONDUCTOR_BIN=<that binary> scripts/release/smoke-downstream.sh
   ```

   It packages the base from the branch, unpacks it and runs `conductor pipeline smoke`, which runs `validate --all` and the dry-run smokes against that package, in a throwaway worktree of each registered repo that pins a base. It exits 1 on any failure. Fix a failure before the release commit. The options are in [Testing an unreleased base](../pipeline/README.md#testing-an-unreleased-base).
3. If the release adds a migration, run the branch's binary against a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset, not the real home ([why](architecture.md#schema-compatibility)).

## Release commit

The last commit on the release branch is `release: X.Y.Z`, made with:

```bash
scripts/release/bump.sh X.Y.Z
```

It bumps the version in three places and refreshes the lockfile:

- `[workspace.package] version` in `Cargo.toml`;
- `version` in `plugin/.claude-plugin/plugin.json`, so the plugin and binary of one release agree on the hook contract (`conductor-cli/tests/plugin_tests.rs` fails when the two differ);
- `version` in `pipeline/base.toml`, the [pipeline base](../pipeline/README.md#release)'s version, and `min_conductor` with its comment line when the file asks for a raise (below);
- `Cargo.lock`, through `cargo update -w --offline`. The script fails if the lockfile changes anything beyond the workspace crates' own versions.

It then commits only those four files as `release: X.Y.Z`, checks the commit's subject and files, and prints `git push origin HEAD:release/X.Y.Z` without running it. It refuses to start when anything is staged, or when one of the files it edits has uncommitted changes. When a check fails, the edits stay in place for inspection and it prints the undo command.

- **Published crates only:** before it edits anything, it refuses a `[patch]` section in the root `Cargo.toml` or `.cargo/config.toml`, and a workspace crate's git dependency that follows a `branch` or names no `branch`, `tag` or `rev`. A branch moves, so a release built from one can't be rebuilt (#4068). A git dependency pinned with `tag` or `rev` is allowed, such as `runkon-test-support`, which isn't on crates.io. The message names each entry and its file; move onto published crates, then bump again. The `release` workflow stops with the same message.
- `--no-commit` stops before the commit and prints the commit command.
- **A change that must land after the release commit:** drop the release commit, keeping the change, and run `bump.sh` again. Then force-push the release branch, before its PR merges. A repo admin can, because the `release/**` ruleset lets admins bypass it. Running `bump.sh X.Y.Z` at the version the files already have prints the commands:

  ```bash
  git rebase --onto <release commit>~1 <release commit>
  scripts/release/bump.sh X.Y.Z
  git push --force-with-lease origin HEAD:release/X.Y.Z
  ```

  There is no empty re-stamp commit (`--remake` was removed in #3885). GitHub's rebase-merge drops empty commits, so `main` would end with the change and the Release workflow would skip.
- **`min_conductor`:** when the base's scripts start calling a `conductor` subcommand that only this release has, `pipeline/base.toml` carries a comment line `Raise it to "X.Y.Z" with the X.Y.Z release: <reason>`. `bump.sh X.Y.Z` makes the raise in the release commit: it sets `min_conductor = "X.Y.Z"` and rewords the phrase to `Set to "X.Y.Z" since the X.Y.Z release`, keeping the reason. Don't raise it by hand before the bump: the release tests package the base before the bump, and `package-base.sh` refuses a `min_conductor` above the base's `version`. A line naming another version is left as it is. `bump.sh` refuses a `min_conductor` already above X.Y.Z.
- **If the release commit isn't `main`'s head after the merge anyway,** the Release workflow skips. Run it by hand on `main`'s head: `gh workflow run release.yml -f version=X.Y.Z -f commit=<sha>`. `finish.sh` accepts a tag on a commit after the release commit, as long as no other `release:` commit lies between them.

When you need a worktree for the release commit, name it `chore-bump-XYZ`: a worktree named `release-X.Y.Z` maps to the `release/X.Y.Z` branch and collides with it.

## Release PR

Open `release/X.Y.Z` → `main`.

- **The description becomes the GitHub release notes**, so write it as the notes, following the previous release's format.
- **Text meant only for this PR** (the rebase-merge instruction and the like) goes between `<!-- release-pr-only -->` and `<!-- /release-pr-only -->`. `conductor pipeline bump` drops that section, and the known merge-instruction and footer lines, when it quotes the notes in another repo's PR.
- **Rebase-merge it**, so each issue's commit lands on `main` individually.

The Release workflow (`.github/workflows/release.yml`) runs when a `release: ` commit reaches `main`. It packages the pipeline base, tags `vX.Y.Z` and creates the GitHub release with the base's two files attached. It fails before tagging when `pipeline/base.toml`'s version isn't X.Y.Z.

## Finishing

After the release PR merges, run this from the main checkout, on `main`, with no uncommitted changes:

```bash
scripts/release/finish.sh X.Y.Z
```

It pulls main first and re-runs itself when the pull changed `finish.sh`, so the release's own script changes take effect. (When the previous release's script lacks this, run `git pull --ff-only origin main` first.) Then it:

1. waits for the Release workflow, verifies the `vX.Y.Z` tag (on the release commit, or on a later commit before the next `release:` commit) and the GitHub release, and checks the release has the pipeline base assets;
2. closes the `X.Y.Z` milestone, unless it still has open issues;
3. fast-forwards each later unreleased `release/*` branch that has no commits of its own, and says which ones need main merged in instead;
4. runs `./install-cli.sh`, then `./install-web.sh` (installs `conductor-web`);
5. reports each running `conductor-web` that predates the install (`conductor dev processes` marks it stale) with its PID, tmux pane or tty, and the reason. It signals nothing;
6. runs `conductor pipeline fetch X.Y.Z`;
7. updates the conductor plugin (`claude plugin marketplace update conductor-ai`, `claude plugin update conductor@conductor-ai`) and checks it is at `X.Y.Z`;
8. prints what is left by hand.

| Outcome | Examples | Exit status |
|---|---|---|
| Left over | open issues in the milestone, a `release/*` branch that needs main merged in, a failed `install-web.sh`, a missing base asset or failed fetch, a missing `claude` or failed plugin update | 1 |
| Manual step | restart Claude Code or run `/mcp`, restart a stale `conductor-web` | unchanged |

`--dry-run` shows the actions without taking them. A re-run skips what is already done.

Then, from the same machine, upgrade each other machine that runs conductor: `scripts/release/upgrade-remote.sh <host> X.Y.Z` for each one, or `scripts/release/upgrade-remote.sh --all X.Y.Z` ([Upgrading a remote machine](#upgrading-a-remote-machine)).

## Upgrading a remote machine

`scripts/release/upgrade-remote.sh [--dry-run] (<ssh-host> | --all) [<version>]` upgrades another machine over SSH to a release, restarts its conductor-web and queue runner, checks that it ended up on the new build, and smokes the repos registered on it against the new pipeline base (#4027). The version is `X.Y.Z` or `vX.Y.Z`; the default is the highest `v*` tag in this checkout after `git fetch --tags origin`. It needs `jq` here, and `git` and `curl` on the remote. Each remote command runs in a login `bash` with `~/.cargo/bin` first on `PATH`.

Each host may have a file, `~/.conductor/remotes/<host>.toml` (under `CONDUCTOR_HOME` when set), of flat `key = value` lines:

| Key | Default | Meaning |
|---|---|---|
| `host` | the file name | the `ssh` destination, when it differs from the file name |
| `checkout` | `~/conductor-ai` | the conductor-ai checkout on the remote |
| `web_port` | `3000` | the port its conductor-web listens on |
| `web_launchd_label` | none | restart conductor-web with `launchctl kickstart -k gui/<uid>/<label>` |
| `web_tmux_pane` | none | or restart it in this tmux pane: Ctrl-C, then `web_command` |
| `web_command` | `conductor-web` | what the pane runs, and what the manual step names |
| `runner_command` | `conductor queue run` | starts the queue runner |
| `stop_timeout_secs` | `120` | how long to wait for the runner to stop |

```toml
# ~/.conductor/remotes/studio.toml
host = "studio.tailnet.ts.net"
checkout = "~/Personal/conductor-ai"
web_tmux_pane = "conductor:web.0"
```

The steps, in order. A failure prints `error: <host>: step <step> failed: <reason>` and exits 1:

| Step | What it does | A failure means |
|---|---|---|
| `checkout` | `git fetch --tags origin`, then checks out `vX.Y.Z`, leaving a detached HEAD | uncommitted changes to tracked files (untracked files don't count), no such tag, or no checkout at `checkout` |
| `install` | `./install-cli.sh`, then `./install-web.sh` | an install script failed; the runner and web server are untouched |
| `stop-runner` | `conductor queue stop`, then waits until `conductor queue status --json` shows the runner stopped | the runner was still running after `stop_timeout_secs` |
| `restart-web` | the launchd label or the tmux pane, then waits up to 30s for `/health` | `launchctl` or `tmux` failed |
| `start-runner` | `runner_command` | the command failed |
| `verify-version` | `conductor --version` is `X.Y.Z` | the installed CLI is another build |
| `verify-health` | `curl http://127.0.0.1:<web_port>/health`, on the remote, reports the tag's commit | the running conductor-web is the old build, or it doesn't answer |
| `verify-runner` | `conductor queue status --json` shows a live runner | the runner didn't start |
| `smoke` | `conductor pipeline fetch X.Y.Z`, then `conductor pipeline smoke --base-dir <remote home>/pipeline-base/X.Y.Z --json` | a repo failed `workflow validate` or a dry-run smoke, the fetch failed, or the report couldn't be read |

The three verify checks all run, and the script reports each one that fails. The smoke runs only when they pass, so a smoke failure comes after the machine is upgraded, restarted and running. The smoke covers every repo registered on that machine except conductor-ai; it prints `smoke: N smoked, F failed, S skipped` and each failed repo (a repo that pins no base is skipped). Nothing in this repo names another machine's repos. `pipeline bump` in each repo stays the last check before that repo moves to the new base.

The script never signals a process. The runner is asked to stop with `conductor queue stop`; one that won't stop is reported, not killed, and runs already started carry on and are picked up by the next runner. conductor-web is restarted only through launchd or the tmux pane you name; with neither set, the script prints the restart as a manual step and carries on, and `verify-health` fails until the new server runs.

**From 0.34,** upgrade to 0.35.x first: 0.36.0 and later refuse a database that 0.35 never opened. For that upgrade, stop the queue runner on the remote with `conductor queue stop` and back up its database before you run the script. The script installs the new binaries before it stops the runner, and the new `conductor` refuses the database while a 0.34 runner is alive ([upgrading from 0.34](queue.md#upgrading-from-034)).

The checkout is left on a detached HEAD at the tag. Run `git switch main` there before a later `git pull`.

`--dry-run` prints every remote command and makes no SSH connection, so it changes nothing. `--all` upgrades every host with a file in `~/.conductor/remotes/`, carries on past a failed host, prints `<host>: ok` or `<host>: failed at <step>` for each, and exits 1 when any failed. After the upgrade, reconnect Claude Code's MCP server (`/mcp`) on that machine if a session is open there.

## After pulling a release

`finish.sh` does this for the release it finishes. For a machine you reach over SSH, run `scripts/release/upgrade-remote.sh` from this one ([Upgrading a remote machine](#upgrading-a-remote-machine)). On another checkout or machine, do it by hand:

1. Run `./install-cli.sh`. `./install-cli.sh --web` also installs `conductor-web`; restart a running web server afterwards (`conductor dev processes` flags it as stale).
2. Reconnect the conductor MCP server (`/mcp`) to pick up new MCP tools.

What runs which build:

- The installed `conductor` in `~/.cargo/bin` is also the MCP server.
- Runs started through MCP (`conductor_run_workflow`, `conductor_resume_run`) execute in their own process on the installed binary, so they use the new build without a reconnect and survive one.
- `./restart.sh` only rebuilds and launches the TUI. It warns when the installed CLI is stale.
- `conductor dev reinstall` does the same as `./install-cli.sh`, from an installed 0.17.1 or later.
- `conductor dev processes` lists running processes on an older build.

Upgrade every installed binary together when the release has a migration ([schema compatibility](architecture.md#schema-compatibility)). From 0.34, upgrade to 0.35.x first, and stop the queue runner and back up the database before that ([steps](queue.md#upgrading-from-034)).

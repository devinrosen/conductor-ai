# Releasing

How a conductor release is cut and finished, once its milestone is done. `CLAUDE.md` has the short list; this is the detail behind it.

Planning a milestone, starting it in the queue and merging its PRs are in [milestones.md](milestones.md).

## Release workflow

The `release` workflow runs steps 3 to 5 of [CLAUDE.md](../CLAUDE.md#steps) in order: the checks, the smokes, the release commit, the release PR with drafted notes, its CI, a person's approval, and the rebase-merge. Its steps, hooks and settings are in [pipeline/README.md](../pipeline/README.md#release-workflow). The sections below stay the manual steps, and the fallback when the workflow can't be used, for example when the release's own changes break it.

Start it from a worktree cut from the release branch, when the milestone is done:

```bash
conductor worktree create conductor-ai chore-release-X.Y.Z --from release/X.Y.Z
conductor workflow run release conductor-ai chore-release-X.Y.Z --wait --json
```

Or queue it, and the queue runner starts it in that worktree once the milestone is done and the release branch's items have merged ([Queueing the release itself](queue.md#queueing-the-release-itself), #4454):

```bash
conductor queue add conductor-ai --release X.Y.Z
```

A queued release's gate is a person's, in every watch mode. When a person approves the gate of conductor's own release, the runner pauses the queue until conductor X.Y.Z is installed: no item starts in any repo, and approved ones still merge ([the install pause](queue.md#pause-and-resume)). `finish.sh` keeps that pause, and the runner of the new build ends it: the one `finish.sh` starts again when it stopped one, or else `conductor queue run`.

- **Beside the milestone queue.** The run doesn't wait for an idle queue. `check-release-ready` refuses only while the queue holds an item of this repo on `release/X.Y.Z` that isn't merged, closed or cancelled: one not merged yet would be left out of the release, and one in flight would race the release commit. Merge it or remove it (`conductor queue remove`) and rerun. Items of other repos and other bases don't stop it. Like any run started outside the queue, its steps take their pools' places ahead of the queue's runs ([Runs outside the queue in a pool](queue.md#runs-outside-the-queue-in-a-pool)): its agent steps wait for an agent place rather than refusing when it is assigned one, and its `wait-for-release-checks` holds an [`external`](queue.md#the-external-pool) place. Its smoke and check steps (`release-test-smokes`, `release-ci-checks`) aren't among the [`compute`](queue.md#the-compute-pool) steps, so they take no `compute` place and add load beside up to two `compute` holders, unless the repo's `[step_pools]` names them. Only the local install needs a quiet machine, and `finish.sh` holds the queue for it ([Finishing](#finishing)).
- **What it checks first:** the `X.Y.Z` milestone has no open issues, no PR is open against the branch, the branch contains `main`, its checks aren't failing, and (conductor-ai's `hook-release-check`) a patch release adds no migration: no conductor migration file and no runkon schema raise. A conductor migration file is a file added since the previous release directly in `conductor-base/src/db_base/migrations/` and named `<number>_<name>.sql`; files under `fixtures/` or another subfolder don't count. It refuses with every reason it finds.
  - **Runkon schemas.** The database also holds runkon-queue's and runkon-pool's tables, with versions of their own, so `release-check-migration.sh` compares the runkon schema versions the release's build supports with those of the previous release (the build of `origin/main`), using `conductor pipeline schema-versions`, which opens no database. When the `runkon-*` entries of `Cargo.lock` are the same on both sides and all pinned, it builds and runs nothing. Otherwise the previous release's versions come from `PREVIOUS_CONDUCTOR` when set, else the installed `conductor` when its `--version` names the previous release's version and its commit (`origin/main`'s, or the `vX.Y.Z` tag's; the number alone isn't enough, since a build of the release branch reports it too), else a build of `origin/main` in a temporary worktree with its own target dir, removed afterwards. A version that can't be read (a binary without the command, a failed build, a dry run) gives `Migration: unknown (<reason>)`, never `no`; it doesn't refuse a patch release on its own.
- **What it runs before the push:** the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr` and `verify-and-merge` and of the workflows that call them, with the branch build (on a copy of the home when the release adds a migration; `ticket-to-pr` and `quick-fix-pr` get the repo's oldest open synced issue as `ticket_id`, since the release worktree has no linked ticket, and each skipped smoke shows its reason); and `smoke-downstream.sh` with the branch build. A failure stops the run before anything is pushed. The full test suite runs in the release PR's CI instead ([What runs where](#what-runs-where)).
- **Then:** `bump.sh X.Y.Z` (skipped when the release commit is already there), the [tests that depend on the version](development.md#tests-that-depend-on-the-version) at the new version (`release-version-checks`, also when the commit was already there, after the installed conductor [reads the release commit's settings](#release-commit)), the push to `release/X.Y.Z`, the notes from the merged PRs in the previous release's format, and the release PR with a `<!-- release-pr-only -->` block holding the rebase-merge instruction and the test results.
- **After the PR's CI,** `release-ci-checks` (conductor-ai's `hook-release-ci`) reads what CI ran on the release commit, runs the rest on the machine, and adds where each check ran, with a link to the CI job, to that block. A failed check, required or not, stops the run before the gate ([When CI fails on the release commit](#when-ci-fails-on-the-release-commit)).
- **The gate**, in the TUI, the iPhone app or the CLI, shows the version, the PR, its checks (failed or unfinished ones that aren't required are listed with links, [details](../pipeline/README.md#checks-at-the-release-gate)), the smoke results, where each check ran, whether there is a migration (each added conductor migration and each changed runkon schema with its old and new version, or `unknown` and why), and the breaking changes. Read the notes in the PR before approving; edit them there if needed. Approve to rebase-merge the PR at the head shown; a push after the approval stops the merge. Reject with a note to leave the PR open: the note is posted on it and the run stops.
- **After the merge** it runs `conductor tickets sync <repo>` (not in a dry run), once `hook-release-after-merge`, where a repo closes its milestone, has run. The sync also asks the API server to sync the repo's milestones, so the apps stop showing the released milestone as ready to release within seconds rather than after the server's 5-minute limit. A failed sync prints a warning and doesn't fail the release. Before that, `delete-release-branch` deletes `release/X.Y.Z` on origin, leased on the approved head, and the local `release/X.Y.Z` in the registered checkout (#4783). It keeps a branch whose tip moved after the merge, one that an open PR has as its base or head, a local one checked out in a worktree or with commits not in the approved head, and one origin refuses to delete: the "Protect release branches" rule lets only repo admins delete `release/**`, so the deletion works when an admin started the run ([CI and branch rules](development.md#ci-and-branch-rules)). Each branch it keeps becomes a step left by hand, with the reason and the command; the step never fails the release. `[release] deletes_branch = false` in `pipeline.toml` keeps both branches. Then it prints what is left: wait for the Release workflow to tag `vX.Y.Z`, then run `scripts/release/finish.sh X.Y.Z` from the main checkout ([Finishing](#finishing)). The run never runs `finish.sh` itself, because `finish.sh` reinstalls the `conductor` the run is using.
- **A resumed or repeated run** makes no second release commit and no second PR: it reuses the open PR, and its notes, as they are.
- **When a smoke fails** (or a test, with `local_suite`), fix the cause in a PR to `release/X.Y.Z` and merge it, fast-forward the release worktree (`git -C <worktree> merge --ff-only origin/release/X.Y.Z`), then resume the run (`conductor workflow resume <run_id>`). It resumes at `hook-release-test`, and `record-release-tested`, right after it, records the tip the tests ran on, so the push leases on the post-fix tip. A run that stopped because the release branch moved after the tests, or whose worktree can't be fast-forwarded, needs a new run.
- **When a version check fails,** the run stops before the push and names the test, for example because a command's help text holds the version being released. The release commit then exists only in the release worktree, so nothing needs a force-push:

  1. Fix the cause in a PR to `release/X.Y.Z` and merge it.
  2. Drop the local release commit and take the fix:

     ```bash
     git -C <worktree> fetch origin
     git -C <worktree> reset --hard origin/release/X.Y.Z
     ```
  3. Resume from the tests: `conductor workflow resume <run_id> --from-step workflow:hook-release-test`.

  `--from-step` is needed because the fix changes the tree: the smokes must run on it, `record-release-tested` must record the new tip for the push's lease, and `release-bump` must make the release commit again. A plain resume skips all three, and `release-version-checks` refuses it because the release commit is gone. Use a plain resume only when nothing in the tree changed, for example after a full disk. When the release commit is already on `release/X.Y.Z` (a repeated run), follow *A change that must land after the release commit* under [Release commit](#release-commit) instead; the message says which case it is.
- **The release worktree is cleaned up** by the first merged-PR cleanup after the run ends (the API server's background pass, the TUI's while no server runs, or `conductor worktree cleanup`), and recorded as `merged` with the release PR's number. It has no PR of its own, so the cleanup matches the release PR through its base branch: the worktree's HEAD is the PR's head commit, made after the worktree was created. Its own `chore/…` branch is deleted. `release/X.Y.Z` is deleted by the run's `delete-release-branch` step, and the cleanup doesn't need it: it matches the release PR's head commit, not a remote branch. A worktree with uncommitted or unpushed work is kept, and a delete by hand records `merged` the same way.

### What runs where

| Check | Before the push, on the machine | In the release PR's CI, on the release commit | After CI, on the machine |
|---|---|---|---|
| Migration check, smokes, downstream smokes | yes: they need a copy of the database and the registered repos | no | no |
| [Tests that depend on the version](development.md#tests-that-depend-on-the-version) | yes, on the release commit | yes, with the workspace tests | no |
| Workspace build, clippy, format, Pipeline Base | no | yes | each one without a passed [`ran:` step](development.md#ci-and-branch-rules) |
| Pipeline Scripts | no | yes | when the release runs on macOS, always; on Linux, only without a passed `ran:` step |
| Workspace tests | no | yes | the ones missing from CI's list of passed tests, such as those only macOS compiles |

- **CI must really have run a check.** A job that skipped its steps is green too, so `release-ci-checks` counts only a passed `ran:` step and the list of passed tests. When CI's report can't be read, every check runs on the machine. The log is `release-ci-checks.log` in the worktree's git directory.
- **It still builds the tests on the machine,** to list them and compare the list with CI's.
- **The build in CI is on Linux.** The smokes build conductor on macOS before the push.
- **On macOS the pipeline script tests run on the machine after CI, although CI ran them** (#4773). CI runs on Linux only, and `ticket-to-pr`'s first verify may run only the script tests near the change ([`script_tests_before_pr`](../pipeline/README.md#the-script-tests-before-the-pr-script_tests_before_pr)), so this is the one full run with macOS's bash 3.2 and BSD tools in a release. A release that runs on a Linux machine has no macOS run. With `local_suite` nothing runs again, as for the other checks.
- **`local_suite`:** for a release while CI is down, `--input local_suite=true` runs the full suite on the machine before the push, as `release-test-suite`:

  ```bash
  conductor workflow run release conductor-ai chore-release-X.Y.Z --input local_suite=true --wait --json
  ```

  `release-ci-checks` then runs nothing again; it lists what CI lacks as run before the push. The merge still needs CI's required checks: a failed or missing one stops the run.

### When CI fails on the release commit

The run stops before the gate and names the failed checks with links to their jobs. A check that isn't required stops it too, and so does a check that fails on the machine after CI.

- **A real failure.** The release commit is already on `release/X.Y.Z`, so it is dropped and made again:

  1. Fix the cause in a PR to `release/X.Y.Z` and merge it.
  2. In the release worktree, take the fix and make the release commit last again. The stop message has these commands with the real commit:

     ```bash
     git fetch origin && git merge --ff-only origin/release/X.Y.Z
     git rebase --onto <release commit>~1 <release commit>
     scripts/release/bump.sh X.Y.Z
     git push --force-with-lease origin HEAD:release/X.Y.Z
     ```
  3. Resume from the smokes: `conductor workflow resume <run_id> --from-step workflow:hook-release-test`. The release PR and its notes are reused.
- **A flaky job, or a required check that hadn't finished.** Rerun the job or wait for it, then `conductor workflow resume <run_id> --from-step wait-for-release-checks`. A plain resume skips the wait, whose old result would stop the run again.
- **A flaky check on the machine.** A plain resume runs it again.

## Paired release

A conductor milestone that [pairs with a runkon milestone](milestones.md#pairing-with-a-runkon-milestone) is released together with it by the `paired-release` workflow. Its counterpart at the start of the milestone is `paired-start`, which switches conductor to runkon's release branch ([Building on an unreleased runkon](development.md#building-on-an-unreleased-runkon)). Start it when the conductor milestone is done, from a worktree of its own (`chore-release-X.Y.Z` is the one its last step needs, so it refuses to run there):

```bash
conductor worktree create conductor-ai chore-paired-0.42.0 --from release/0.42.0
conductor workflow run paired-release conductor-ai chore-paired-0.42.0 \
  --input library_version=0.24.0-alpha --wait --json
```

| Input | Meaning |
|---|---|
| `library_version` | The runkon version to release. Always needed. |
| `host_version` | The conductor version. The base branch's by default, and must match it. |
| `library` | The library's repo slug in conductor and the prefix of its crates. `runkon` by default. |
| `allow_unvalidated` | runkon issue numbers to publish before conductor uses them ([pairing](milestones.md#pairing-with-a-runkon-milestone)). |
| `dry_run` | `true` runs the first two steps for real, then stops. Nothing is posted, pushed, merged or published; the commit status it would post is printed. |
| `local_suite` | `true` is passed on to conductor's release, which then runs its full suite before the push ([What runs where](#what-runs-where)). |

Its steps, all scripts in `.conductor/scripts/`:

1. **`paired-check`** checks the [pairing rule](milestones.md#pairing-with-a-runkon-milestone), and refuses while the conductor milestone has an open issue or a PR is open into its release branch. It reports every reason at once.
2. **`paired-integration`** builds `release/<host_version>` with `Cargo.lock` moved to runkon's release-branch head, in a temporary worktree with its own target directory. It runs the build, clippy, all the workspace tests, the migration and the [release smokes](#smoke-before-releasing). This full run stays on the machine: it must pass before runkon is published, and no CI runs that combination. The migration and the smokes use a copy of the database, and each test process makes its own temporary home, so the build never opens the real one. The result goes on that runkon commit as the status `conductor/paired-integration`, which runkon's release requires. It needs free disk space for a full build and two copies of the database, and refuses without it.
   - **On a failure** it lists what failed and looks for the runkon commit that brought it: up to 10 commits since the last one that passed, newest first, rerunning only what failed. Then either revert that commit in runkon and move its issue to a later milestone, or add a conductor ticket that adapts to it, and start a new run. The full log is `paired-integration.log` in the worktree's git directory.
3. **`paired-library-release`** starts runkon's own `release` workflow in runkon's `chore-release-<library_version>` worktree and waits for it. Its gate is the publish gate: read the notes there and approve. It is skipped when runkon's GitHub release for the version is already published.
4. **`paired-unpatch`** moves conductor to the published crates in the worktree `chore-runkon-<library_version>`: it removes `[patch.crates-io]`, raises every `runkon-*` requirement, pins `runkon-test-support` to the release tag and updates only runkon's crates. It refuses when another package moves in `Cargo.lock`, or a published runkon crate doesn't come from crates.io at the version. One exception: a runkon crate that `runkon-test-support` depends on by path, such as `runkon-sql-check`, may also be in `Cargo.lock` from the release tag, at the version and only beside its crates.io copy at the version; the PR names it. A copy from any other git source, tag or version is refused. It runs a build and clippy (log: `paired-unpatch.log` in that worktree's git directory) and opens the PR, whose CI runs the tests.
5. **`paired-unpatch-merge`** waits for the PR's CI and squash-merges it. When a required check fails or doesn't finish in time, nothing is merged: fix the cause and resume with `--from-step paired-unpatch`, which checks and pushes the new head. After rerunning a CI job alone, a plain resume is enough.
6. **`paired-host-release`** starts the [`release` workflow](#release-workflow) for conductor in `chore-release-<host_version>`, prints its run ID and ends. That run has its own gate.

**Resuming.** Fix the cause, then `conductor workflow resume <run_id>`: finished steps are skipped, and each step picks up what it had started (runkon's release run, the unpatch commit and PR, conductor's release run) instead of starting it twice. When runkon's release run failed, resume that run first and this one after it completes. When runkon's release branch moved after integration, start a new run: the status belongs to one commit.

**runkon's pipeline base must accept the version.** runkon runs the `release` workflow of the base it pins, and a base older than 0.42.0 refuses a pre-release version such as `0.24.0-alpha`. Until runkon pins 0.42.0 or later, `paired-library-release` therefore fails: publish runkon by hand ([its docs/releasing.md](https://github.com/runkon/runkon/blob/main/docs/releasing.md)), then resume.

**By hand,** as the fallback. Do step 4 right after step 3: once runkon's release commit is on its branch, the branch's crates no longer match conductor's requirements, and a `release/X.Y.Z` build that takes the branch's head quietly uses the older published runkon instead of the patch.

1. Check the pairing rule for each issue of the runkon milestone.
2. Move the lock to runkon's release-branch head (`cargo update -p runkon-flow --precise <sha>`), run the full suite, the release smokes and a migration in a scratch `CONDUCTOR_HOME` with `CONDUCTOR_DB_PATH` unset. Post the result on that commit:

   ```bash
   gh api -X POST repos/runkon/runkon/statuses/<sha> -f state=success \
     -f context=conductor/paired-integration -f description="<what passed>"
   ```

3. Release runkon, following its docs/releasing.md.
4. Move conductor to the published crates in a PR to `release/X.Y.Z` ([Building on an unreleased runkon](development.md#building-on-an-unreleased-runkon), "Ending it"), and squash-merge it when CI is green.
5. Run the [`release` workflow](#release-workflow).

## Smoke before releasing

Before the release commit, using the `conductor` binary built from the release branch:

1. Smoke-start `ticket-to-pr`, `iterate-pr` and `review-pr` on the release branch with `conductor workflow validate --dry-run <name>` (`--input ticket_id=…` as needed).
2. Smoke the downstream repos against the release branch's pipeline base:

   ```bash
   CONDUCTOR_BIN=<that binary> scripts/release/smoke-downstream.sh
   ```

   It packages the base from the branch, unpacks it and runs `conductor pipeline smoke`, which runs `validate --all` and the dry-run smokes against that package, in a throwaway worktree of each registered repo that pins a base. It exits 1 on any failure. Fix a failure before the release commit. The options are in [Testing an unreleased base](../pipeline/README.md#testing-an-unreleased-base).
3. If the release adds a migration, a raised runkon schema included, run the branch's binary against a scratch `CONDUCTOR_HOME`, with `CONDUCTOR_DB_PATH` unset, not the real home ([why](architecture.md#schema-compatibility)).

## Release commit

The last commit on the release branch is `release: X.Y.Z`, made with:

```bash
scripts/release/bump.sh X.Y.Z
```

It bumps the version in three places, turns on a waiting `verify.toml` line and refreshes the lockfile:

- `[workspace.package] version` in `Cargo.toml`;
- `version` in `plugin/.claude-plugin/plugin.json`, so the plugin and binary of one release agree on the hook contract (`conductor-cli/tests/all/plugin_tests.rs` fails when the two differ);
- `version` in `pipeline/base.toml`, the [pipeline base](../pipeline/README.md#release)'s version, and `min_conductor` with its comment line when the file asks for a raise (below);
- `.conductor/verify.toml`, only when it has a line to turn on with this release (below);
- `Cargo.lock`, through `cargo update -w --offline`. The script fails if the lockfile changes anything beyond the workspace crates' own versions.

It then commits only those files as `release: X.Y.Z`, checks the commit's subject and files, and prints `git push origin HEAD:release/X.Y.Z` without running it. It refuses to start when anything is staged, or when one of the files it edits has uncommitted changes. When a check fails, the edits stay in place for inspection and it prints the undo command.

- **Published crates only:** before it edits anything, it refuses a `[patch]` section in the root `Cargo.toml` or `.cargo/config.toml`, and a workspace crate's git dependency that follows a `branch` or names no `branch`, `tag` or `rev`. A branch moves, so a release built from one can't be rebuilt (#4068). A git dependency pinned with `tag` or `rev` is allowed, such as `runkon-test-support`, which isn't on crates.io. The message names each entry and its file; move onto published crates, then bump again. The `release` workflow stops with the same message.
- `--no-commit` stops before the commit and prints the commit command.
- **A change that must land after the release commit:** drop the release commit, keeping the change, and run `bump.sh` again. Then force-push the release branch, before its PR merges. A repo admin can, because the `release/**` ruleset lets admins bypass it. Running `bump.sh X.Y.Z` at the version the files already have prints the commands:

  ```bash
  git rebase --onto <release commit>~1 <release commit>
  scripts/release/bump.sh X.Y.Z
  git push --force-with-lease origin HEAD:release/X.Y.Z
  ```

  There is no empty re-stamp commit (`--remake` was removed in #3885). GitHub's rebase-merge drops empty commits, so `main` would end with the change and the Release workflow would skip.
- **`min_conductor`:** when the base's scripts start calling a `conductor` subcommand that only this release has, `pipeline/base.toml` carries a comment line `Raise it to "X.Y.Z" with the X.Y.Z release: <reason>`. `bump.sh X.Y.Z` makes the raise in the release commit: it sets `min_conductor = "X.Y.Z"` and rewords the phrase to `Set to "X.Y.Z" since the X.Y.Z release`, keeping the reason. Don't raise it by hand before the bump: the release tests package the base before the bump, and `package-base.sh` refuses a `min_conductor` above the base's `version`. A line naming another version is left as it is. `bump.sh` refuses a `min_conductor` already above X.Y.Z, by SemVer precedence on the whole version (`lib-version.sh`), so `0.24.0` is above `0.24.0-alpha`.
- **A `verify.toml` line that waits for the release:** an installed conductor refuses a key it doesn't know, so a new key goes in commented out, as `# Turn it on with the X.Y.Z release: <key> = <value>`. `bump.sh X.Y.Z` turns the line on in the release commit; a line naming another version is left as it is. If the milestone is renumbered, change the version in the line too.
- **A `verify.toml` or `pipeline.toml` setting that gets its new name with the release** (#4605, #4629): the same reason keeps the old name until then. Put `# Rename it with the X.Y.Z release: <new key> = <value>` directly above the lines with the old names. `bump.sh X.Y.Z` replaces the marker and every setting line under it, up to a blank line, a comment, a table header or the end of the file, with the setting in the release commit, so two old settings can become one (`fix_attempts` and `fix_hours` become `fixes` in `.conductor/pipeline.toml` with 0.52.0). It refuses before editing anything when no setting line follows the marker. In `pipeline.toml`, X.Y.Z must be a later release than the first one that reads the new name: the `release` workflow goes on under the installed conductor after the release commit, reads the file for each agent step, and stops there when it doesn't know the name. That stopped the 0.51.0 release. So `release-version-checks` first has the installed conductor read the release commit (`conductor workflow validate --path . release`, #4697) and, when it refuses the file, stops before the tests and the push with conductor's message and version. Then let the rename wait for the next release: change the marker's X.Y.Z to the next release in a PR to `release/X.Y.Z`, and go on as in *When a version check fails* under [Release workflow](#release-workflow) (drop the local release commit, take the fix, resume from `workflow:hook-release-test`). When the stop says the commit is already on the branch, follow *A change that must land after the release commit* above instead.
- **If the release commit isn't `main`'s head after the merge anyway,** the Release workflow skips. Run it by hand on `main`'s head: `gh workflow run release.yml -f version=X.Y.Z -f commit=<sha>`. `finish.sh` accepts a tag on a commit after the release commit, as long as no other `release:` commit lies between them.

When you need a worktree for the release commit, name it `chore-bump-XYZ`: a worktree named `release-X.Y.Z` maps to the `release/X.Y.Z` branch and collides with it. Once the release PR merges, that worktree is cleaned up like the `release` workflow's, as long as its HEAD is the commit pushed to `release/X.Y.Z` ([Release workflow](#release-workflow)).

## Release PR

Open `release/X.Y.Z` → `main`.

- **The description becomes the GitHub release notes**, so write it as the notes, following the previous release's format.
- **Text meant only for this PR** (the rebase-merge instruction and the like) goes between `<!-- release-pr-only -->` and `<!-- /release-pr-only -->`. `conductor pipeline bump` drops that section, and the known merge-instruction and footer lines, when it quotes the notes in another repo's PR.
- **Rebase-merge it**, so each issue's commit lands on `main` individually.

The Release workflow (`.github/workflows/release.yml`) runs when a `release: ` commit reaches `main`. It packages the pipeline base, tags `vX.Y.Z` and creates the GitHub release with the base's two files attached. It fails before tagging when `pipeline/base.toml`'s version isn't X.Y.Z.

## Finishing

After the release PR merges, run this from the main checkout, on `main`, with no uncommitted changes:

```bash
scripts/release/finish.sh X.Y.Z               # waits for the queue's runs in flight to end
scripts/release/finish.sh --in-flight X.Y.Z   # pauses them at their next step instead
scripts/release/finish.sh --no-backup X.Y.Z   # installs without the backup and the migration trial
```

It pulls main first and re-runs itself when the pull changed `finish.sh`, so the release's own script changes take effect. (When the previous release's script lacks this, run `git pull --ff-only origin main` first.) It then stops, before anything else, when `~/.conductor/config.toml` has settings in a `[web]` section, which is `[server]` since 0.43.0: the new conductor would refuse the file halfway through. The message names the line to rename, and 0.42 ignores `[server]`, so renaming it early is safe. Then it:

1. waits for the Release workflow, verifies the `vX.Y.Z` tag (on the release commit, or on a later commit before the next `release:` commit) and the GitHub release, and checks the release has the pipeline base assets;
2. closes the `X.Y.Z` milestone, unless it still has open issues, and right after closing it runs `conductor tickets sync <repo>`, which also asks the API server to sync the milestones, so the apps stop showing it as ready to release. A failed sync prints a warning and isn't left over: the server catches up within 5 minutes. It is the conductor installed before step 6 that runs it;
3. fast-forwards each later unreleased `release/*` branch that has no commits of its own, and says which ones need main merged in instead. Still before the pause, it reads the installed version (`conductor --version`; one it can't read stops the run) and, when there is a database, builds the new conductor into a scratch folder with `./install-cli.sh --root DIR`. The install in step 6 runs the same `cargo install` on the same `CARGO_TARGET_DIR`, so nothing is compiled twice, and the build no longer happens while the queue is held. A failed build stops the run with nothing paused. From the new build's `conductor pipeline schema-versions` it decides whether there will be a migration trial (step 5);
4. holds the milestone queue around the install, because the install replaces the `conductor` every run's script steps call, and a release with a migration locks out the old processes still running. It pauses the queue with `conductor queue pause --let-merges-finish --reason "installing X.Y.Z"`, unless it is paused already: a pause it didn't make is kept as it is, and never ended. That is the case after the approval of a queued release, whose install pause (#4454) the new build's runner ends. It waits until `in_flight` in `conductor queue status --json` is false (up to `FINISH_QUEUE_WAIT_SECS`, default 1800, polling every `FINISH_QUEUE_POLL_SECS`, default 10); the list of what it waits for names an item that is `preparing` its merge too. Then it looks at the live top-level runs of `conductor workflow active --json` that the queue doesn't count ([Runs outside the queue](#runs-outside-the-queue)). When a queue runner is up, it stops it with `conductor queue stop` and waits for it to exit (up to `FINISH_RUNNER_STOP_SECS`, default 120). With `--in-flight` it pauses with `conductor queue pause --in-flight --reason "installing X.Y.Z"` instead: the runs of the items under way pause at their next step rather than run to their end, and approved items wait. A paused item doesn't count as in flight, so the wait is only for the steps that run ([Pausing a run](queue.md#pausing-a-run)). On a queue paused before, `--in-flight` changes nothing;
5. backs up the installed conductor, and tries the migration on a copy of the database ([The backup](#the-backup-before-the-install));
6. reads the running MCP servers (`conductor dev processes --json`, kind `mcp`), each with the version its own file reports, and keeps the ones from before 0.52.1, or whose version can't be read: they won't switch to the new build by themselves, so the last step names them with their PID and folder. Then it runs `./install-cli.sh`, which installs the CLI with the MCP and API servers, and uninstalls `conductor-web`, the separate server of 0.42 and older. Right after it, `conductor queue status --json` opens the database with the new build, which migrates it. When a migration fails, it stops and says that the migration rolled back, so the database is unchanged, and how to go back to the version installed before: `git checkout v<previous> && ./install-cli.sh && git checkout main`, and it names the backup folder of step 5. The queue stays paused, as on any failure after the pause. After a clean install and database check, it removes the older backups (see [Which backups are kept](#which-backups-are-kept));
7. brings the server's launchd agent to the new build, when [one is installed](user-guides/getting-started-web.md#run-it-as-a-service): it runs `conductor server restart`, or, for an agent that still runs `conductor-web`, `conductor server install` with the host, port and `--allow-plain-http` the agent had. It then checks with `conductor server status --json` that the server runs the new build. A failure is left over with the command to run, and doesn't keep the queue paused. `conductor server status` and `restart` need launchd, so they stay macOS only;
8. restarts a stale server (kind `server`) that runs as a systemd **user** unit, on Linux. It finds the unit in `/proc/<pid>/cgroup`, and `systemctl --user show <unit> -p MainPID,KillMode` has to give the server's pid as the main process. Only with `KillMode=process` does it run `systemctl --user restart <unit>`; it then waits up to 30 seconds (`FINISH_UNIT_WAIT_SECS`) for a new main process that `conductor dev processes --json` lists as not stale, and prints its build and pid. A failure, or a new process still on an old build, is left over with the command, and doesn't keep the queue paused, as for the launchd agent. With another `KillMode`, a restart would also stop the workflow runs the server started, so it restarts nothing and the manual step gives that reason and the command to run once none is running. `--dry-run` prints the restart it would run and calls only `systemctl --user show`;
9. reports each other running server that predates the install (`conductor dev processes` marks it stale) with its PID, launchd job, systemd user or system unit, tmux pane or tty, and the reason. For an old `conductor-web` it says to stop it and start `conductor server run` there, or, for a launchd job, gives the command that changes the job ([Moving a launchd job](#moving-a-launchd-job-from-conductor-web)). It signals nothing and changes no launchd job;
10. starts the queue runner again with `conductor queue run` when it stopped one, then runs `conductor pipeline fetch X.Y.Z`. With the runner's launchd agent installed (`conductor queue service install`, [Start the runner after a reboot](queue.md#start-the-runner-after-a-reboot)), the stopped runner stays down until then, and `queue run` starts the agent, whose program is the installed `conductor`, so the runner comes back on the new build. Run `conductor queue service uninstall` before deleting a conductor home: launchd starts the runner again after an error;
11. resumes the queue with `conductor queue resume`, only when it made the pause and nothing in the hold failed. After an `--in-flight` pause it resumes the runs that pause paused first, on the new build, and prints the list;
12. updates the conductor plugin (`claude plugin marketplace update conductor-ai`, `claude plugin update conductor@conductor-ai`) and checks it is at `X.Y.Z`;
13. prints what is left by hand: restart Claude Code, which loads the updated plugin, and `/mcp reconnect conductor` in the session of each MCP server step 6 kept. With none, there is no reconnect step. When `conductor dev processes --json` couldn't be read, it prints the reconnect step for every session from before 0.52.1.

Steps 1 to 3 run before the pause, so the wait for the Release workflow holds nothing. A failure after the pause leaves the queue paused, and the script prints `conductor queue resume` (and `conductor queue run`, when it stopped the runner) to run once the cause is fixed.

| Outcome | Examples | Exit status |
|---|---|---|
| Stopped before step 1 | an old `[web]` section with settings in the config, a `FINISH_BACKUP_KEEP` under 1 | 1 |
| Stopped before the pause | the installed version can't be read, the new build (`./install-cli.sh --root`) fails or can't list its schema versions | 1 |
| Stopped, queue resumed | with a migration, runs outside the queue still going after `FINISH_RUNS_WAIT_SECS`, or live runs that can't be listed ([Runs outside the queue](#runs-outside-the-queue)); a queue paused before stays paused | 1 |
| Stopped, queue left paused | the queue doesn't drain in time (the message lists what is still in flight), the runner doesn't stop, the backup or its `quick_check` fails, too little free space for it, a folder without the mark at the backup's path, the migration trial fails, `install-cli.sh` fails | 1 |
| Left over, queue left paused | a failed runner start or fetch | 1 |
| Left over | open issues in the milestone, a `release/*` branch that needs main merged in, a missing base asset, a missing `claude` or failed plugin update, a server agent or a server unit that didn't restart on the new build | 1 |
| Manual step | restart Claude Code, which loads the updated plugin; `/mcp reconnect conductor` in the session of each MCP server from before 0.52.1, or whose version can't be read, named by its PID and folder; restart a stale server that isn't the launchd agent's, or a systemd user unit's with `KillMode=process` | unchanged |

`--dry-run` shows the actions without taking them: for the backup, the files it would copy with their sizes, the free space, a folder already there, and whether there would be a migration trial. When it predicts a migration (or with `--no-backup`), it names the runs outside the queue it would wait for, from one reading of the live runs, and waits for none. It creates no backup folder and builds nothing. A re-run skips what is already done.

### Runs outside the queue

A run the queue doesn't hold keeps running the old `conductor` through the install. After a release with a migration, that conductor can't open the database any more, and the run fails. So, once the queue is paused and has nothing in flight, and before the runner is stopped and anything is installed, `finish.sh` looks at the live top-level runs of `conductor workflow active --json`. An item's own run, its merge run, its merge preparation (`prepare_run_id`, the `prepare-merge` run) and its check are the queue's, and never called runs outside the queue.

When the new build's schema version (conductor's own, runkon-queue's or runkon-pool's) is higher than the database's, or the database lacks that schema's table, the release migrates the database, and `finish.sh` waits for the runs outside the queue. With `--no-backup` there is no new build to compare with, so it waits as for a migration, and says so. The queue stays paused through the wait, so it starts nothing new; the runs that already started go on.

- It waits for every top-level run that belongs to no queue item, also one that starts during the wait: it reads the runs again every `FINISH_QUEUE_POLL_SECS`. A run someone paused doesn't count: its engine has ended, and the new conductor resumes it.
- It waits up to `FINISH_RUNS_WAIT_SECS` (default 1800), printing what it waits for:

  ```
  waiting for runs outside the queue, because this release migrates the database: 01MB4GY1 (iterate-pr, at step run-tests)
  ```

- When the time runs out, it stops, and nothing is installed. It names each run with its workflow and the step or gate it is at:

  ```
  error: runs outside the queue are still going after 1800s: 01MB4GY1 (iterate-pr, at gate review-stop); nothing is installed (wait longer with FINISH_RUNS_WAIT_SECS)
  ```

- When the runs can't be listed, it stops too, because it can't know that none is going.
- On both stops it resumes the queue when it had paused it. A queue paused before `finish.sh` stays paused.

Without a newer schema, or with no database, nothing waits: a run outside the queue is a warning, and the install goes on. A run of a `gated` item is always a warning: it waits for a person, and the queue looks after it.

### The backup before the install

Once the queue is held (step 5 above), `finish.sh` copies, unless `--no-backup` is given:

- the installed `conductor`, and `conductor-tui` when it is installed;
- `config.toml`;
- the database, through sqlite3's online backup (`.backup`), not a file copy, so what is only in the WAL is in it.

They go to `~/.conductor/backups/<installed version>/` (`$CONDUCTOR_HOME/backups` when that is set), or to `$FINISH_BACKUP_DIR/<installed version>/` when `FINISH_BACKUP_DIR` is set, for example to another disk (an absolute path). The folder has mode 700, the binaries 700, and the config, the database and the mark 600, because the config can hold tokens.

The copy is made in `<installed version>.partial` beside it; a `.partial` folder of that version left by an earlier try is replaced. `PRAGMA quick_check` must say `ok` on the copied database. Then `finish.sh` writes `made-by-finish.json` (`{"version": …, "time": …}`) as the last file, and renames the folder to `<installed version>`. A failed copy or check stops before the install, with the queue left paused.

A folder that exists is never overwritten. With the mark, `finish.sh` ran before: it says so, keeps it (after a migration, the old copy is the one to keep) and goes on. Without the mark it stops before the install and names the folder, for a person to look at.

Before copying, it compares the free space with the size of what it copies (the database with its WAL), plus the trial's copy below when there is one, plus 10%. With too little it stops, before anything is copied or installed, and prints both numbers: point `FINISH_BACKUP_DIR` at another disk, or use `--no-backup`.

```
backup of conductor 0.52.0: /home/me/.conductor/backups/0.52.0 (443 MB)
the new build opened a copy of the database: conductor schema 125 -> 126
removed the backup of 0.50.1 (437 MB); kept 0.52.0 and 0.51.0
```

#### The migration trial

When a schema version the new build supports (conductor's own, runkon-queue's or runkon-pool's) differs from the database's, or the database lacks one, `finish.sh` tries the migration before the install:

1. it copies the backup's database (and the config) into a scratch `CONDUCTOR_HOME`, a `.trial-<version>.*` folder in the backups folder, so the backup stays at the old schema. When the backup folder was kept from an earlier run, it copies the database itself, through sqlite3's backup, and leaves the kept folder alone;
2. it opens that copy with the new build (`conductor queue status --json`, with `CONDUCTOR_DB_PATH` unset) and runs `PRAGMA quick_check` on it;
3. when either fails it stops, with the queue left paused: nothing is installed, the new build didn't open the real database, and it prints the error and the backup's folder;
4. it removes the scratch folder, also after a failure.

With the same versions there is no trial. `--no-backup` leaves out the trial too, and says so.

#### Which backups are kept

After the install and the database check succeeded, `finish.sh` keeps the newest two folders with its mark, by the time in the mark, and removes the older ones with the mark. `FINISH_BACKUP_KEEP` sets another number, at least 1. A folder without the mark, a `.partial` or a dot folder is never removed or counted, nor is anything outside the backups folder. When the install or the database check fails, nothing is removed.

#### Going back from a backup

To return to the version installed before, with the data as it was at the backup:

1. Stop every conductor process: the MCP server (quit Claude Code, or leave it disconnected), the TUI, the API server (`conductor server status`, or its systemd unit) and the queue runner (`conductor queue stop`).
2. Put the old binaries back: `git checkout v<previous> && ./install-cli.sh && git checkout main`, or copy them from the backup, `cp <backup>/conductor ~/.cargo/bin/conductor` (and `conductor-tui` when it is there).
3. When the new version migrated the database, the old one can't open it: put the backup's copy back. Remove `conductor.db-wal` and `conductor.db-shm` first, then `cp <backup>/conductor.db ~/.conductor/conductor.db`. Whatever was written to the database since the backup is lost. Without a migration, keep the database as it is.
4. When the config changed, `cp <backup>/config.toml ~/.conductor/config.toml`.
5. Start the processes again, and resume the queue (`conductor queue resume`).

The trial makes a migration that fails after the install rare, but when one does, the migration rolled back and the database is unchanged: only step 2 is needed.

Then, from the same machine, upgrade each other machine that runs conductor: `scripts/release/upgrade-remote.sh <host> X.Y.Z` for each one, or `scripts/release/upgrade-remote.sh --all X.Y.Z` ([Upgrading a remote machine](#upgrading-a-remote-machine)).

## Upgrading a remote machine

`scripts/release/upgrade-remote.sh [--dry-run] (<ssh-host> | --all) [<version>]` upgrades another machine over SSH to a release, restarts its API server and queue runner, checks that it ended up on the new build, and smokes the repos registered on it against the new pipeline base (#4027). The version is `X.Y.Z` or `vX.Y.Z`; the default is the highest `v*` tag in this checkout after `git fetch --tags origin`. It needs `jq` here, and `git` and `curl` on the remote, plus `python3` there when the server is a launchd job. Each remote command runs in a login `bash` with `~/.cargo/bin` first on `PATH`.

Each host may have a file, `~/.conductor/remotes/<host>.toml` (under `CONDUCTOR_HOME` when set), of flat `key = value` lines:

| Key | Default | Meaning |
|---|---|---|
| `host` | the file name | the `ssh` destination, when it differs from the file name |
| `checkout` | `~/conductor-ai` | the conductor-ai checkout on the remote |
| `web_port` | `3000` | the port its server listens on |
| `server_launchd_label` | none | restart the server with `launchctl kickstart -k gui/<uid>/<label>`. It is `com.devinrosen.conductor-server` for the agent that `conductor server install` makes |
| `web_tmux_pane` | none | or restart it in this tmux pane: Ctrl-C, then `web_command` |
| `web_command` | `conductor server run` | what the pane runs, and what the manual step names |
| `runner_command` | `conductor queue run` | starts the queue runner |
| `stop_timeout_secs` | `120` | how long to wait for the runner to stop |

```toml
# ~/.conductor/remotes/studio.toml
host = "studio.tailnet.ts.net"
checkout = "~/Personal/conductor-ai"
web_tmux_pane = "conductor:web.0"
```

Until 0.42 the label was `web_launchd_label`. That key, or a `web_command` that names `conductor-web` or `CONDUCTOR_WEB_TOKEN`, fails at the step `settings` with the new name, before any SSH call.

The steps, in order. A failure prints `error: <host>: step <step> failed: <reason>` and exits 1:

| Step | What it does | A failure means |
|---|---|---|
| `checkout` | `git fetch --tags origin`, then checks out `vX.Y.Z`, leaving a detached HEAD | uncommitted changes to tracked files (untracked files don't count), no such tag, or no checkout at `checkout` |
| `check-config` | `scripts/release/move-server.sh check`, from the new checkout | the remote's `config.toml` has settings in a `[web]` section, now `[server]`. The message names the line to rename. Nothing was stopped or installed |
| `stop-runner` | `conductor queue stop`, with the `conductor` still installed, then waits until `conductor queue status --json` shows the runner stopped | the runner was still running after `stop_timeout_secs`, or its status couldn't be read; nothing was installed, and after a stop request the message says how to start the runner once it has exited |
| `install` | `./install-cli.sh`, which uninstalls an old `conductor-web` too | the install failed. The running server is untouched. If the script stopped the runner, it starts it again with `runner_command` on whatever is installed, or, when that fails, says the runner is stopped and how to start it |
| `migrate` | `conductor queue status --json`, which opens the database with the new build and so migrates it | a migration failed: it rolled back, so the database is unchanged, and the message gives the command that goes back to the version installed before (`cd <checkout> && git checkout v<previous> && ./install-cli.sh`). If the script stopped the runner, it says the runner is stopped and how to start it |
| `restart-server` | the launchd label or the tmux pane, then waits up to 30s for `/health`. A launchd job that still runs `conductor-web` is [changed](#moving-a-launchd-job-from-conductor-web) and loaded again | `launchctl` or `tmux` failed, or the job's file has to be changed by hand |
| `start-runner` | `runner_command` | the command failed |
| `verify-version` | `conductor --version` is `X.Y.Z` | the installed CLI is another build |
| `verify-health` | `curl http://127.0.0.1:<web_port>/health`, on the remote, reports the tag's commit | the running server is the old build, or it doesn't answer |
| `verify-runner` | `conductor queue status --json` shows a live runner | the runner didn't start |
| `smoke` | `conductor pipeline fetch X.Y.Z`, then `conductor pipeline smoke --base-dir <remote home>/pipeline-base/X.Y.Z --json` | a repo failed `workflow validate` or a dry-run smoke, the fetch failed, or the report couldn't be read |

The three verify checks all run, and the script reports each one that fails. The smoke runs only when they pass, so a smoke failure comes after the machine is upgraded, restarted and running. The smoke covers every repo registered on that machine except conductor-ai; it prints `smoke: N smoked, F failed, S skipped` and each failed repo (a repo that pins no base is skipped). Nothing in this repo names another machine's repos. `pipeline bump` in each repo stays the last check before that repo moves to the new base.

The script never signals a process. The runner is asked to stop with `conductor queue stop`, before anything is installed, so the binary that started it stops it; one that won't stop is reported, not killed, and runs already started carry on and are picked up by the next runner. The server is restarted only through launchd or the tmux pane you name; with neither set, the script prints the restart as a manual step and carries on, and `verify-health` fails until the new server runs.

**From 0.34,** upgrade to 0.35.x first: 0.36.0 and later refuse a database that 0.35 never opened. For that upgrade, back up the remote's database before you run the script ([upgrading from 0.34](queue.md#upgrading-from-034)).

The checkout is left on a detached HEAD at the tag. Run `git switch main` there before a later `git pull`.

`--dry-run` prints every remote command and makes no SSH connection, so it changes nothing. `--all` upgrades every host with a file in `~/.conductor/remotes/`, carries on past a failed host, prints `<host>: ok` or `<host>: failed at <step>` for each, and exits 1 when any failed. After the upgrade, an MCP server from 0.52.1 on switches to the new build by itself ([How the MCP server picks up a new build](architecture.md#how-the-mcp-server-picks-up-a-new-build)); an older one on that machine needs `/mcp reconnect conductor` in its session once.

### Moving a launchd job from conductor-web

A launchd job that runs `conductor-web` can't be restarted once the install has removed that binary. `scripts/release/move-server.sh plist <label>`, run on the machine itself, changes `~/Library/LaunchAgents/<label>.plist`:

- the program becomes the installed `conductor` with `server run`, followed by the arguments the job had;
- `CONDUCTOR_WEB_TOKEN` in its environment becomes `CONDUCTOR_SERVER_TOKEN`;
- the old file is kept beside it as `<label>.plist.bak`. To go back, copy it over the plist and load the job again.

It then unloads the job and loads it again. `upgrade-remote.sh` runs it when a host has a `server_launchd_label`; `finish.sh` only prints the command, except for the agent `com.devinrosen.conductor-server`, which it replaces with `conductor server install`. A job that starts `conductor-web` through a shell or a wrapper script is left as it is, and the error names what to change by hand. When the job already runs `conductor server run`, nothing changes.

## After pulling a release

`finish.sh` does this for the release it finishes. For a machine you reach over SSH, run `scripts/release/upgrade-remote.sh` from this one ([Upgrading a remote machine](#upgrading-a-remote-machine)). On another checkout or machine, do it by hand:

1. Run `./install-cli.sh`. It covers the API server too; restart a running one afterwards (`conductor dev processes` flags it as stale). Coming from 0.42 or older, see [Moving from conductor-web](user-guides/getting-started-web.md#moving-from-conductor-web).
2. Nothing for an MCP server from 0.52.1 on: it goes on as the new build by itself and tells Claude Code to fetch the tools again ([How the MCP server picks up a new build](architecture.md#how-the-mcp-server-picks-up-a-new-build)). One from before 0.52.1 needs `/mcp reconnect conductor` in its session once; `conductor dev processes` lists it as stale.

When the release has a migration, run `./install-cli.sh` before `./restart.sh`: the TUI that `restart.sh` builds is a debug build, which refuses to migrate the real database ([schema compatibility](architecture.md#schema-compatibility)).

What runs which build:

- The installed `conductor` in `~/.cargo/bin` is also the MCP server and the API server.
- Runs started through MCP (`conductor_run_workflow`, `conductor_resume_run`) execute in their own process on the installed binary, so they use the new build without a reconnect and survive one.
- `./restart.sh` only rebuilds and launches the TUI. It warns when the installed CLI is stale.
- `conductor dev reinstall` does the same as `./install-cli.sh`, from an installed 0.17.1 or later.
- `conductor dev processes` lists running processes on an older build.

Upgrade every installed binary together when the release has a migration ([schema compatibility](architecture.md#schema-compatibility)). From 0.34, upgrade to 0.35.x first, and stop the queue runner and back up the database before that ([steps](queue.md#upgrading-from-034)).

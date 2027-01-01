# Milestones

How a conductor milestone is planned, started in the queue, changed along the way, and merged PR by PR. Cutting the release when it is done is in [releasing.md](releasing.md).

Each release has a GitHub milestone and a `release/X.Y.Z` branch.

## Naming a milestone

**A planned milestone has a name that says what it is about, and no version:** "Keys and roles", not "0.48.0". It gets its version when it is next to start. The version depends on what ends up in the milestone, and the order of later milestones changes often. With a number from the start, each change means renumbering the ones after it, and every text that names them.

- **Give it its version before anything uses it:** before cutting the release branch, queuing the tickets (also with `--after-release`) or pairing with a runkon milestone. The queue finds `release/X.Y.Z` by the milestone's title, and the release scripts, `Pairs with` and the pairing checks use the version too. Rename the milestone; its tickets, links and web address stay the same.
- **Point to tickets, not to milestones.** In issues, milestone descriptions and notes, write "waits for #123", and add the "blocked by" link. That stays true when the ticket moves to another milestone. To name a milestone anyway, as an `After:` line does, link its address (`https://github.com/<owner>/<repo>/milestone/<number>`), whose number doesn't change when it is renamed.
- **"Blocked by" links stay for tickets that need each other.** They are what the queue reads, and it holds an item until its blockers merge.
- **The owner's order of planned milestones goes in an `After:` line** in the description of the later one, with the address of the one before it:

  ```
  After: https://github.com/<owner>/<repo>/milestone/<number>
  ```

  The line stands alone, one address per line, and case and spaces around it don't matter. A milestone may have several, also to other repos. `conductor plan` and the MCP tool `conductor_plan` read them: the open milestones in that order, and what each waits for. A line they can't follow (a circle, text that isn't an address, a repo not registered here) is a warning. The order changes nothing in what the queue holds or starts.
- **Don't write a version or a title in prose**, such as "after X.Y.Z": it goes stale when the milestone is renamed, and nothing reads it.
- **A public repo's `After:` line names public repos only.** Descriptions are public.
- A milestone that is running, or queued behind the one that is, keeps its version.

## Choosing the version

The rule for a minor (0.X.0) or patch (0.X.Y) release is in [CLAUDE.md](../CLAUDE.md#choosing-the-version). The migration part was already the practice: from v0.16.0 to v0.29.2 the schema version changed only in 0.X.0 releases (0.17.0, 0.18.0, 0.23.0, 0.24.0 and 0.28.0).

## Starting a milestone

The steps that take a planned milestone into the queue. Each is a command, so a session can repeat them; improve this list when a start goes wrong.

Before queuing, write and check each ticket against [Writing tickets the pipeline can prove](../.conductor/prompts/writing-tickets.md): settled numbers, provable criteria, by-hand checks with a fallback, reversals cited and "blocked by" links. The ready check holds a ticket that misses one, and cites the guide's section.

For a milestone [paired with a runkon milestone](#pairing-with-a-runkon-milestone), after step 2 the `paired-start` workflow does steps 1 and 3 and what comes before queuing: it cuts both release branches, switches conductor to runkon's branch, proves and merges it, and prints the `conductor queue add … --base release/X.Y.Z` command for step 5 ([Building on an unreleased runkon](development.md#building-on-an-unreleased-runkon)). The steps below stay the fallback.

1. **Give the milestone its version** ([Naming a milestone](#naming-a-milestone)), if it still has only a name. Then **cut the release branch** from `main`, unless the milestone continues an open release (then from that branch). The version comes from [Choosing the version](#choosing-the-version).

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
5. **Queue the milestone.** It targets step 1's `release/X.Y.Z` by itself:

   ```bash
   conductor queue add conductor-ai --milestone X.Y.Z
   ```

   While the release before it is still finishing, queue the milestone behind it instead, without cutting step 1's branch: `conductor queue add conductor-ai --milestone X.Y.Z --after-release <the current version>`. Its items wait until that release ships, then the runner cuts `release/X.Y.Z` from the updated `main` and starts them ([Waiting for a release to ship](queue.md#waiting-for-a-release-to-ship)).

   It prints `base: release/X.Y.Z (the milestone's release branch)` first. Without step 1's branch on origin it refuses, adds nothing and names the `git push` that cuts it; `--base <branch>` chooses another base. `--base main` is refused while the release branch exists, unless `--force-base`. Check `base_branch` in the result. An item queued against the wrong base can be taken out with `conductor queue remove` before its check or run starts, and added again.
6. **Start the runner** (`conductor queue run`; it reports itself if it already runs), then watch with `conductor queue wait --repo conductor-ai --json`. Each ticket gets its ready check first: a ticket held as not ready lists its questions, answered with a comment on the issue.

## Pairing with a runkon milestone

A conductor milestone that uses unreleased runkon work is paired with the runkon milestone holding it, so that runkon publishes only what conductor has built and run. `paired-start` checks the pairing when the milestone starts, [`paired-release`](releasing.md#paired-release) checks it again before the release, and runkon's own release checks it a third time. Set it up when the milestones are planned:

- **The `Pairs with` line.** The conductor milestone's description says `Pairs with runkon X.Y.Z-alpha`, with exactly that wording and the whole version. Without it both checks refuse.
- **Every runkon issue is used.** Each issue in the runkon milestone, open or closed, blocks an issue in the paired conductor milestone, with GitHub's own "blocked by" link (step 2 above). An issue nobody here uses gets a conductor ticket that uses it, or moves to a later runkon milestone.
- **Issues that need no conductor issue.** Both checks let three kinds of runkon issue through without a link, and name each in their result with the reason:
  - one labelled **`no-host-use`**: it changes no published crate (CI, docs, release scripts);
  - one labelled **`umbrella`**: it has no code of its own, and its parts are checked themselves. It stays open until the release, so it can't be linked (the queue would hold any ticket it blocks), and it is still listed among the open issues that runkon's own release refuses;
  - one **closed as not planned**: nothing of it ships.

  An issue closed as completed needs a conductor issue as any other does.
- **Starting it** is the `paired-start` workflow, once both milestones and their links are set up and before any ticket that needs runkon's branch is queued: `conductor worktree create conductor-ai chore-paired-start-X.Y.Z --from main`, then `conductor workflow run paired-start conductor-ai chore-paired-start-X.Y.Z --input library_version=<runkon version> --input host_version=X.Y.Z`. It refuses while a runkon issue blocks no conductor issue, so a conductor ticket that needs runkon's branch can't start without it. What it does, and the steps by hand as the fallback: [Building on an unreleased runkon](development.md#building-on-an-unreleased-runkon).
- **`allow_unvalidated`** is an input of `paired-release`: the numbers of runkon issues a person lets through this once, for example `--input allow_unvalidated="12 13"`. It excuses only those. An open issue in the conductor milestone, or an open PR into its release branch, still refuses the release.

## Changing a milestone

A milestone's contents change as tickets are checked and split. Keep the version rule true while they do ([Choosing the version](#choosing-the-version)): a patch release takes fixes and small improvements, nothing that needs a migration or breaks something.

- **A ticket too big for one PR:** split it into numbered sub-tickets (`Part 1/3 of #N`), each with its own criteria and a "blocked by" link to the part before it. The original stays open as their umbrella, out of the queue, and is closed when the last part has merged and its own criteria are met. Mark it so that nobody takes it for a ticket the queue forgot:
  - give it the `umbrella` label, and take off `qualified` and `needs-work`;
  - put it in the milestone of its last part;
  - link each part as a GitHub sub-issue, so that the umbrella shows its progress ("1 of 2"). `sub_issue_id` is the part's REST id, not its number:

    ```bash
    gh api -X POST repos/<owner>/<repo>/issues/<umbrella>/sub_issues \
      -F sub_issue_id=$(gh api repos/<owner>/<repo>/issues/<part> --jq .id)
    ```

  The sub-issue link doesn't order the parts: they still need their "blocked by" links.
- **A new or changed `conductor pipeline` command, and the scripts that call it** (#4752): two tickets. The first adds the subcommand, or changes what it does, with its tests. The second, blocked by the first, makes the pipeline's scripts call it. The scripts of a run answer with the queue's build of the base branch, never with the PR's own code (#3755), so a script can only rely on a command that merged before it. Verify's `pipeline command order` check fails a PR whose scripts call a subcommand that is new in it, but it can't see a changed command, or one a script names through a variable: split those by this rule. The command's first use in a real run is in the second ticket. How the build works: [A build of the base branch](queue.md#a-build-of-the-base-branch).
- **A gap that belongs in runkon:** file it in runkon's next milestone and make the conductor ticket blocked by it, rather than adding a conductor-only version that would later be removed. The conductor ticket moves to the milestone paired with that runkon release. Until runkon publishes it, conductor can build on runkon's release branch ([Building on an unreleased runkon](development.md#building-on-an-unreleased-runkon)).
- **Work that a later milestone replaces:** move it to that milestone, blocked by what replaces it, and narrow it to what is left afterwards.
- **A follow-up release:** small improvements and fixes that don't need to ship with the milestone's main change go to `X.Y.Z+1`, its own milestone and release branch.
- **After moving or relinking a queued ticket:** remove the links that no longer apply, run a full ticket sync, and check the ticket again (`conductor queue recheck <repo>#<n>`, which works on any ticket that hasn't started, also one that passed). A ticket whose blockers aren't queued is held as not ready. Take a ticket out of the queue (`conductor queue remove`) while it waits on something the queue can't see, such as a crate that isn't published yet, and add it again afterwards.

## Per-issue PRs

Per-issue PRs target the release branch and are squash-merged, one issue per PR, with a written commit message (not the default list of commits). The `verify-and-merge` workflow verifies a reviewed PR against its issue and squash-merges it ([workflow/verify-and-merge.md](workflow/verify-and-merge.md)).

**Parallel PRs can conflict without a textual conflict.** GitHub's mergeability check doesn't compile anything. After one PR merges into the release branch, merge the release branch into the next PR, build and test it, and let CI run again before merging. For PRs in the milestone queue, the queue does the merge and the build itself, and parks a PR that conflicts or no longer builds ([docs/queue.md](queue.md#bringing-the-new-base-into-the-next-prs)); `verify-and-merge` still runs the tests at each PR's turn. Two examples that both show as cleanly mergeable:

- two PRs that each add the same constant;
- one PR that adds a struct field, and another whose test builds that struct without it.

A PR that changes a pipeline script, a workflow or a template has extra checks: see [Pipeline changes](development.md#pipeline-changes).

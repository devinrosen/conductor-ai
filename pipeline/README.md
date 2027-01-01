# Pipeline base

The generic part of conductor-ai's `.conductor/` (workflows, scripts, agents, prompts,
schemas and the fixture tests), packaged as a versioned **pipeline base** so other repos can
pin it instead of keeping hand-ported copies. Part 2 of #3088.

## What is in it

`base.toml` defines the base: a `version` kept equal to the workspace version, and an
`exclude` list of conductor-ai-specific paths. Everything else tracked under
`.conductor/{workflows,scripts,agents,prompts,schemas,tests}` is in the base. Top-level
`.conductor/*` files (`verify-recipe.md`, `ready-check.md`, `quality-config.toml`, `verify.toml`)
are per-repo configuration and are never in it.

Base overrides: `package-base.sh` also applies an overlay. A file at
`pipeline/base-overrides/<dir>/<path>` (`<dir>` one of the six above) replaces or adds
`.conductor/<dir>/<path>` in the package, after the excludes, read from the packaged ref like
everything else; a path outside the six directories fails the build. conductor-ai uses it for
`prompts/repo-context.md` and `prompts/developer-context.md`: its own tree keeps its own copies,
the base ships neutral ones. `conductor pipeline drift` lists those files as differences from
conductor-ai's copies; they are expected overrides.

Excluded, and why:

- the schema diagram script and its test (built from conductor-ai's SQLite migrations);
- the Doc Accuracy reviewer, its detect script and its test (it hardcodes `docs/workflow/**`).
  DB Migrations is in the base, generic (#4065): conductor-ai declares it in its `pipeline.toml`
  (`[[review.reviewers]]`) and gives it its rules through `repo-context.md`;
- conductor-ai's fillings of the hook points (`hook-before-push`, `hook-before-push-review`,
  `hook-after-rebase`, `hook-reviewers`);
- `cargo-audit.sh`, which hardcodes cargo, and the workflow that runs it, with the agent only
  that uses (#3567): `security-audit` (cargo audit, files RUSTSEC advisories; Rust only) with
  `file-vulnerability-issues`;
- the tests of conductor-ai's release scripts and of the packaging of the base;
- conductor-ai's fillings of the `release` workflow's hooks (`hook-release-check`,
  `hook-release-test`, `hook-release-version`, `hook-release-ci`, `hook-release-after-merge`), the
  `release-*.sh` scripts only they run and their tests (#3842, #4368);
- the test of conductor-ai's size check of its bash scripts (`test-script-size.sh`, #4426). The
  check and its list are in the root `scripts/` folder, which the base never holds:
  [Which language a piece belongs in](#which-language-a-piece-belongs-in);
- the test that conductor-ai's `developer-context.md` and `repo-context.md` name the rule for
  actions in its `docs/interfaces.md` (`test-action-rule.sh`, #4736). The base ships neutral
  prompts and no such doc.

**Adding a conductor-ai-specific file** under one of the six directories means adding it to
`exclude` in the same change, or it ships to every repo that pins the base. That includes a
conductor-ai-specific workflow, together with the agents and scripts only it uses. An `exclude`
entry that matches no file fails `package-base.sh`, so remove the entry when you delete the file.
A test that stays in the base must not exercise an excluded script, because the packaged base
runs its own tests without it.

Kept on purpose, because nothing in them is conductor-specific: `analyze-repo-for-agents`
(generic file-size script, multi-language examples), `generate-diagrams`, `update-diagrams`
and `analyze-ux` (they follow a generic `docs/diagrams/` + `personas.md` convention).

The base stays in conductor-ai and no file moved: conductor-ai's own pipeline runs from
`.conductor/` unchanged. A separate repo would add a second release cycle and split the
scripts from their tests. The base is the development pipeline for code repos that use
conductor; domain pipelines (communication, business processes) are separate.

The packaged base must pass its own fixture tests. `.conductor/tests/test-pipeline-base.sh`
packages `HEAD`, extracts it and, with `PIPELINE_BASE_FULL=1`, runs the extracted `tests/run.sh`
(the Pipeline Base CI parts and a release that runs it on the machine set it; otherwise the case prints a `SKIP`
line). With `PIPELINE_BASE_PART=I/N` as well, that nested run is `run.sh --part I/N`, one of N parts
(#4772). It always checks that no test kept in the base exercises an excluded path through
`$SCRIPTS/`, `$TESTS_DIR/`, `$REPO_ROOT/.conductor/` or `lib_path`; a line marked
`base-exclude-ok` (a reference guarded by an existence check) is skipped. It also checks that every
workflow in the extracted base refers only to scripts, agents, child workflows, prompt snippets
and schemas the base contains, except through an optional call, with fixture cases showing
the check reports a dangling reference. The CLI test
`workflow_validate_all_passes_in_a_repo_holding_only_the_pin_to_the_real_base` runs the
branch-built `conductor workflow validate --all` in a repo holding only `pipeline.toml`.

## Which language a piece belongs in

A new piece of the pipeline, or a part moved out of a long script, goes in the language its kind
picks (#4426):

| Kind | Test | Language |
|---|---|---|
| Mechanism | It just has to work, and no team would want it different | Rust: a `conductor pipeline` command |
| Policy, a choice | Another team may want another value | A setting in TOML |
| Policy, a rule | Another team may want to decide differently | Python 3.9 or later, standard library only |
| Glue | Runs a tool and reports the result | Bash, short |

A repo's override of a script may be in any language, as today
([Scripts and libraries in overrides](#scripts-and-libraries-in-overrides)).

**Short bash.** A bash script in `.conductor/scripts/` may have at most 200 lines of code.
Blank lines, whitespace-only lines and lines that are only a comment (the shebang too) don't
count; a heredoc line that starts with `#` doesn't either. `scripts/check-script-size.sh` checks
it, and a longer script fails with a message that names the file, its size and this rule. Test
scripts are not held to it.

**The longer scripts of today** are on a list, `scripts/script-size-limits.txt`, each with a
limit: its size when the check came in plus 20 lines, so that a small fix still fits.

- A limit is never raised. A script that needs more moves a part to Python, a TOML setting or a
  `conductor pipeline` command.
- No script is added to the list.
- A listed script at 200 or less, or one that is gone, must leave the list: the check fails until
  it does.

The check is about conductor-ai's own scripts, so it isn't in the base: the check and its list
are in the root `scripts/` folder, and its fixture test `tests/test-script-size.sh` is in
`exclude`. It runs in `.conductor/tests/run.sh` (so in CI's Pipeline Scripts job), and verify runs
it whenever a pipeline script changes (a `[[test_when]]` in `.conductor/verify.toml`).

## Release

`scripts/release/package-base.sh X.Y.Z <outdir>` builds, from the committed tree:

- `conductor-pipeline-base-X.Y.Z.tar.gz`: `.conductor/<dirs>/...` plus
  `.conductor/pipeline-base.toml`, a manifest stamped with `version`, the source `commit` and,
  when `pipeline/base.toml` sets one, `min_conductor` (see below).
- `conductor-pipeline-base-X.Y.Z.tar.gz.sha256`: its SHA-256 in `sha256sum` format.

### The oldest conductor a base runs on: `min_conductor`

A base's scripts may call `conductor` subcommands that older binaries lack. `pipeline/base.toml`
can say so with an optional top-level `min_conductor = "X.Y.Z"`; `package-base.sh` copies it
into the packaged manifest next to `version` and `commit`, and fails, writing nothing, when it
isn't X.Y.Z or is above the base's own `version` (#3704). A base without the field runs on any
conductor, as before.

The installed conductor refuses a base whose `min_conductor` is newer than itself, at:

- a workflow run's start, before the run row is created or any step runs, and a child run, a
  resume (against the run's recorded base) and a run following a newer pin in its worktree;
- `conductor workflow validate`, `--all` and its `--dry-run` smokes (and so `pipeline smoke`),
  before any check runs;
- `conductor pipeline fetch`, after it has downloaded, verified and cached the base, so the cache
  is ready once conductor is upgraded;
- `conductor pipeline bump`, before it fetches the repo's origin or creates the worktree.

The same check applies to an unreleased base from `CONDUCTOR_PIPELINE_BASE_DIR` / `--base-dir`.
Listings (TUI, web, `pipeline drift`) don't check. Every entry point gives one message:

```
pipeline base 0.30.0 needs conductor 0.30.0 or later, but this conductor is 0.29.1. Upgrade it:
run ./install-cli.sh in a conductor-ai checkout (or scripts/release/finish.sh when finishing a
release), then retry
```

There is no bash fallback for a subcommand the binary lacks: the refusal is the contract.

**conductor-ai itself (#4752).** conductor-ai's runs take their scripts from the branch they work
on, not from a released base, so `min_conductor` doesn't keep them together with the installed
binary. Two things do instead:

- **The queue keeps a build of each base branch** of a repo whose base branch's `verify.toml`
  has the key `conductor` in the form `cargo run [flags] --bin <bin> [--]`, and gives its path to
  the runs it starts and resumes as `CONDUCTOR_BRANCH_BUILD`. `lib-pipeline-conductor.sh` and
  `verify.sh` ask it first (**How scripts call `conductor pipeline`** under [Hooks](#hooks)),
  so a subcommand the base branch has answers as the base branch does, whether the installed
  conductor lacks it or answers differently. When, where and how it builds:
  [docs/queue.md](../docs/queue.md#a-build-of-the-base-branch).
- **A command merges before the scripts that call it.** The build is of the base branch, never of
  the PR: that is code under review (#3755). So one ticket adds a `conductor pipeline` subcommand
  or changes what it does, and a later one, blocked by it, makes the scripts call it
  ([docs/milestones.md](../docs/milestones.md)). Verify's check `pipeline command order` fails a
  PR whose changed `.conductor/scripts/*` file calls a subcommand that the PR's
  `docs/cli/pipeline.md` has and the merge base's lacks:

  ```
  pipeline command order: review-body is new in this PR and submit-review.sh already calls it. Merge the command first, and the scripts that call it in a ticket of their own.
  ```

  A repo without `docs/cli/pipeline.md` (every repo but conductor-ai) gets no such check. A
  changed command, or one a script names through a variable, isn't seen: the rule is for the
  person who splits the tickets.

Other repos keep `min_conductor`, and nothing changes for them: the queue builds nothing there,
and `CONDUCTOR_BRANCH_BUILD` is never set.

To ask for a raise with a release, add a comment line `Raise it to "X.Y.Z" with the X.Y.Z
release: <reason>` to `pipeline/base.toml` (the phrase on one line) and leave `min_conductor` as
it is. `scripts/release/bump.sh X.Y.Z` makes the raise in the release commit: it sets
`min_conductor = "X.Y.Z"` and rewords the phrase to `Set to "X.Y.Z" since the X.Y.Z release`,
keeping the reason. Raising it earlier would fail the release tests, which package the base
before the bump. `bump.sh` refuses a `min_conductor` above the release it bumps to (#4013).

`scripts/release/bump.sh` bumps `version` here with the crates, and the Release workflow
packages the base before it tags and attaches both files to the GitHub release. It fails, with no
tag pushed, when `version` in `pipeline/base.toml` isn't the release's X.Y.Z.
`scripts/release/finish.sh` checks the assets exist and runs `conductor pipeline fetch`.

## Pin and fetch

A repo pins a version in `.conductor/pipeline.toml`:

```toml
# .conductor/pipeline.toml
base = "0.24.0"
```

Unknown keys are refused, and a file without `base` is an error. `conductor pipeline fetch
[<version>]` downloads the asset into `~/.conductor/pipeline-base/<version>/` (the version
defaults to the repo's pin), verifies its SHA-256, refuses archive entries outside
`.conductor/<dirs>` (absolute paths, `..`, links), and moves the result into place only when
complete. A cached version is used with no network. `CONDUCTOR_PIPELINE_RELEASE_URL`
overrides the download location.

`conductor pipeline drift` compares with the pinned base by default (`--base <ref>` still
compares with a git ref). Pinning a version before its release exists fails with a 404 message.

`conductor pipeline drift --since <X.Y.Z>` (MCP `since`) also fetches that released base and
marks each override whose base copy changed between it and the reference ("base changed since
X.Y.Z", `base_changed: true` in the JSON), with the base's diff (capped at 80 lines or 4,000
characters) in `base_diff`, and lists those first. A file the base added since X.Y.Z counts as
changed. The marks don't change the exit code. Use it after a bump with the old pin, to see
which overrides may be missing a base fix.

The checksum comes from the same release as the tarball, so it guards against corrupt or
mismatched downloads, not against a compromised release. The trust root is GitHub's TLS and
the `v*` tag ruleset.

## Testing an unreleased base

A base problem used to show up only after a release, when a downstream repo moved to it
(#3567, #3586). To try a base built from a conductor-ai branch first (#3594):

- `CONDUCTOR_PIPELINE_BASE_DIR=<dir>`, where `<dir>` holds an unpacked `package-base.sh`
  tarball (`tar -xzf conductor-pipeline-base-X.Y.Z.tar.gz -C <dir>`, so
  `<dir>/.conductor/pipeline-base.toml` exists), makes that directory the base layer of every
  repo that pins a base, whatever version it pins: runs, child runs, resumes, listings,
  `workflow validate` and its `--dry-run` smokes. Nothing is downloaded and no release
  checksum is checked. A version that differs from the pin is logged. A repo that pins no
  base is unaffected, and a directory without the manifest is an error, never a silent
  fallback to the cached release.
- `conductor workflow validate --base-dir <dir>` sets the variable for that command (and its
  smoke runs and script steps) and prints which base it used (on stderr with `--json`).
- A run records the manifest's version and, as its checksum, a SHA-256 of the unpacked files
  (paths and contents), so a child run or a resume needs the variable set to the same,
  unchanged directory; without it, or after an edit, it refuses rather than switch bases. A
  run with a base doesn't follow a newer pin while the variable is set. It is for validation
  and smokes, not for real runs.
- `conductor pipeline smoke --base-dir <dir> [--repo <slug>]... [--ticket <id>]
  [--keep-worktrees] [--json]` checks every registered repo whose default branch pins a base
  (conductor-ai itself excluded), or each `--repo`: in a throwaway worktree
  `chore-base-smoke-<commit>` from the default branch it runs `workflow validate --all` and
  the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr`, `quick-fix-pr` and
  `verify-and-merge` with the variable set, like `pipeline bump`'s checks (the ticket smokes
  use the repo's most recent known ticket without `--ticket`), then deletes the worktree. It
  reports each repo (a repo without a pin is skipped) and exits 1 when any check failed.
- `scripts/release/smoke-downstream.sh [--ref <ref>] [--repo <slug>]... [--keep <dir>]`
  packages the base from `<ref>` (default `HEAD`) at the version `pipeline/base.toml` holds
  there, unpacks it into a temp dir and runs `pipeline smoke` against it, exiting with its
  status. `CONDUCTOR_BIN` names the conductor binary (default `conductor` on `PATH`); before
  a release, use the one built from the release branch. `--keep` leaves the package in
  `<dir>`. It is a step of the release checklist ([Smoke before releasing](../docs/releasing.md#smoke-before-releasing)).

The dry-run smokes record cancelled runs in the conductor database, like every smoke.
`conductor pipeline drift` still compares with the cached pinned base.

## Running the repo's fixture tests in CI

A repo's CI has no pipeline base, so its fixture tests can't load base libraries or the base's test helpers. The
`fetch-pipeline-base` action in this repo gives it the pinned one: it reads `base` from `.conductor/pipeline.toml`,
downloads `conductor-pipeline-base-<version>.tar.gz` and its `.sha256` from the conductor-ai release, and fails
the step on a checksum mismatch or an unsafe archive entry (absolute path, `..`, outside `.conductor/`, a link). It
then unpacks the base and exports `CONDUCTOR_PIPELINE_BASE` (the unpacked `.conductor` folder). Like
`conductor pipeline fetch`, the checksum comes from the same release, so it catches corruption, not a compromised release.

```yaml
- uses: actions/checkout@<sha>
- uses: devinrosen/conductor-ai/.github/actions/fetch-pipeline-base@v0.26.0   # a conductor release tag, or its commit SHA
- run: '"$CONDUCTOR_PIPELINE_BASE/tests/run.sh" --repo .'
```

Inputs: `pipeline-toml` (default `.conductor/pipeline.toml`), `version` (overrides the pin), `release-url`, `path`
(where to unpack) and `token` (for a private release). Outputs: `path` and `version`.

`run.sh --repo DIR` runs `DIR/.conductor/tests/test-*.sh` (or the named files) on the base's harness and sets
`CONDUCTOR_PIPELINE_BASE` (the base's `.conductor`) and `CONDUCTOR_PIPELINE_REPO` (`DIR/.conductor`). A repo test loads the
base's `lib.sh` with

```bash
source "$(d=$(dirname "$0"); [ -f "$d/lib.sh" ] && echo "$d/lib.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/tests/lib.sh")" || exit 1
```

and a repo script under test loads base libraries with the `lib_path` bootstrap ([above](#scripts-and-libraries-in-overrides)).
The `|| exit 1` stops a test file whose library didn't load, before it goes on in the wrong folder (#4784). run.sh fails
a file of its own `.conductor/tests` without it, and prints a `WARN` line for a repo test without it; a later minor
release will fail those too. `run.sh --case TEXT` runs only the cases whose name contains TEXT
([.conductor/tests/README.md](../.conductor/tests/README.md#running-some-cases---case)).
`--repo` needs a base of 0.26.0 or later; the action itself fetches any released base. Add `.conductor/pipeline.toml` to the
CI path filter, so a pin change re-runs the tests.

A repo test that runs a base script reading `.conductor/verify.toml` (verify, analyze-lint, fmt-fix and the
others, through `vc_load`) needs conductor 0.29.0 or later, because the file is parsed by `conductor pipeline
verify-config` (#3705): `run.sh --repo` takes `VERIFY_CONFIG_CONDUCTOR` when it is set, else the `conductor` on
`PATH`. The action doesn't install conductor, so such a repo's CI installs one first. Tests without a `verify.toml`
need none.

## Layered resolution

A run in a repo that pins a base looks each workflow (including `call workflow` children),
script, agent, prompt snippet and schema up in this order, first match wins:

1. the run's worktree,
2. the repo checkout,
3. the pinned base's cache (`~/.conductor/pipeline-base/<version>/`, laid out as `.conductor/...`).

In a worktree that has its own `.conductor/`, the worktree is the repo layer: the repo checkout
is not searched, so a PR that deletes an override falls back to the base instead of running the
checkout's stale copy (#3568). A run without a worktree, or in a worktree with no `.conductor/`
(a pipeline kept only in the checkout), still searches the checkout. A branch that tracks part
of `.conductor/` loses files kept only in the checkout.

A repo file shadows a base file with the same path, so a repo with only `pipeline.toml` runs
the base as is, and one extra file overrides one base file. `conductor pipeline drift` lists
the overrides, and no longer counts base files the repo doesn't copy as drift ("from base").
A hit in the base must stay inside the base (symlinks included). A repo without a pin
behaves as before.

**Scripts in any language (#4127).** Base workflows name their scripts without the ending:
`run = ".conductor/scripts/verify"`. The base's files keep their names (`verify.sh`). In each
layer a script named this way is the file `verify` when there is one, otherwise the one file
`verify.<ending>` whose ending is a script ending (`sh`, `bash`, `py`, `rb`, `js`, `ts` and
the rest of runkon's `SCRIPT_ENDINGS`, plus the ones the repo adds with
[`[scripts] extensions`](#more-script-extensions-scripts-extensions)), so backups and data files
(`verify.sh.bak`, `verify.md`) never match. The first layer with a match wins, so a repo's `verify.py` replaces
the base's `verify.sh`. Its first line picks the interpreter and it needs its executable bit,
like any script step.

- **An existing override keeps working.** A repo's `verify.sh` still replaces the base's
  `verify.sh`. A workflow that names an ending (`run = ".conductor/scripts/verify.sh"`, such as
  a repo's own copy of a base workflow) runs exactly that file, as before.
- **Two files for one script in one layer are an error that names both**: a repo with both
  `verify.sh` and `verify.py` under `.conductor/scripts/` fails the step that runs `verify` and
  `conductor workflow validate`, and stops `conductor pipeline drift` and `bump`. Keep one. A
  repo that already had two such files for other reasons gets this error once its base names
  the script without the ending.
- **Libraries keep their names.** A `lib-*.sh` file is sourced by its full name, so a repo's
  `lib-x.py` never replaces the base's `lib-x.sh`.
- **Drift and bump** list a repo's `scripts/verify.py` as the override of the base's
  `scripts/verify.sh` (`scripts/verify.py (overrides scripts/verify.sh)`, and `base_path` in
  the JSON), mark it when the base's `verify.sh` changed, and delete it as a stale copy when
  it equals the old base's `verify.sh`. The run's recorded overrides (`run-show`) name the
  repo's file.
- It needs conductor 0.37.1 or later (`min_conductor`).

- **Fetch on first use.** A run start, `conductor workflow run` and `conductor workflow
  validate` (including `--dry-run`) fetch the pinned version if it isn't cached. Listings
  (TUI, web, `workflow list`) read the cache only, never download, and skip the base's
  workflows with a warning when the pin isn't cached.
- **One resolution per run.** The run resolves its base once at start and records the base
  version, the base tarball's SHA-256 and the repo files shadowing base files on its
  `workflow_runs` row (`conductor workflow run-show` prints them).
- **Children and resumes use the recorded version.** A child run inherits its parent's base
  (a child retargeted to another repo resolves that repo's own pin); a resume rebuilds the
  roots from the row, not from `pipeline.toml`. A resume fetches the same version again if
  the cache was deleted and refuses a cached base whose checksum differs from the recorded
  one.
- **First pin.** A run that started with no base (a repo's first-pin PR) adopts the base its
  worktree pins the first time a lookup runs after the pin appears, fetching it if needed.
  It records the base on its row, and from then on behaves like any run with a base:
  children and resumes use the record. So the run that implements the adoption PR can add
  the pin, delete a repo override and then `call workflow` the base's copy (#3618).
- **A newer pin from the run's own worktree.** A run with a base re-reads its worktree's
  `pipeline.toml` at each lookup. When the pin names a newer version than the run's base (a
  pin-bump PR's implement step moved it), the run fetches that base if needed, records it
  on its row and logs `pipeline base 0.26.1 → 0.27.0 (pinned by this branch)`; later steps,
  their `CONDUCTOR_PIPELINE_BASE`, children and resumes use it, so the PR's own checks run
  on the base its config is written for (#3663). An older pin, or a pin change in the
  registered checkout (a pull on main, another branch), changes nothing for the run; an
  older pin is logged once. A newer pin that can't be fetched leaves the run on its base,
  with the cause in the warning and in a lookup miss.
- **Scripts from the base** run with the worktree as their working directory. A script finds
  its sibling libraries and scripts with `lib_path` (next section), not `$(dirname "$0")`.
- **Not frozen.** The worktree and repo layers are still read live at each step, so an edit
  to `.conductor/` that a step makes (an `implement` step editing a script) affects later
  steps. Only the base layer is fixed for the run. Freezing the rest is what #3145 keeps.

## Old setting names

Some settings of `.conductor/pipeline.toml` and `.conductor/verify.toml` got clearer names in
0.49.0 (#4605, #4606). The meaning and the default of each stay the same:

| File | Old name | New name |
|---|---|---|
| `pipeline.toml` | `[ci] pr_checks` | [`[ci] runs_on_prs`](#prs-that-run-no-ci) |
| `pipeline.toml` | `[resources]` | [`[step_pools]`](#a-pool-for-a-script-step-step_pools) |
| `pipeline.toml` | `base` in `[[queue.hold_merge]]` and `[[queue.finish_on_approve]]` | [`base_branch`](#prs-a-person-merges-queue-hold_merge) |
| `verify.toml` | `after_review = "quick"` / `"full"` | [`checks_after_review`](#a-quick-check-after-a-review-fix-checks_after_review), same values |
| `verify.toml` | `[review] code = "all-except"` / `"listed"` | [`[review] files_are_code = "unless-listed"` / `"if-listed"`](#repo-configuration-conductorverifytoml) |
| `verify.toml` | `[review] detect_diff = "full"` / `"scope"` | [`[review] pick_reviewers_from = "full-diff"` / `"review-scope"`](#repo-configuration-conductorverifytoml) |
| `verify.toml` | `[flaky] budget_secs = 120` (seconds) | [`[flaky] budget = "120s"`](#repo-configuration-conductorverifytoml), a duration |
| `pipeline.toml` | `[queue.agent] fix_attempts = 1` and `fix_hours = 1` (hours) | [`[queue.agent] fixes = { attempts = 1, longest = "1h" }`](#what-an-agent-may-do-queue-agent), with 0.51.0 |
| `config.toml` | `[queue.watch_modes.<name>] fix_attempts` and `fix_hours` | [`fixes`](#what-an-agent-may-do-queue-agent), same rules |

The top-level `base` of `pipeline.toml`, the pipeline base's version, keeps its name.

`fix_attempts` and `fix_hours` (#4629) are the two parts of `fixes`, which they are read as
together: a part left out is the one of what the table is laid over (`off`'s 0 for a repo's
policy), and a 0 in either means `fixes = "none"`. `[queue.watch_modes.<name>]` in `config.toml`
reads them the same way, a part left out being the built-in mode's, and `conductor queue
watch-mode` names the old ones it finds there. `config.toml` has no entry in the code's table of renames (`pipeline::setting_names`), which covers `pipeline.toml` and `verify.toml`; its two old names are `OLD_FIX_KEYS`, the same list the table's entries use. Upgrade to 0.51.0 before writing `fixes`.

A duration is written one way (#4606): a string with a whole number and `s`, `m` or `h`, such as
`"30m"`. `timeout` in `verify.toml` keeps its name and also takes a bare whole number, read as
seconds; that is no old name, so it keeps working and isn't listed.

- **The old names keep working,** in conductor and in the base's scripts, with no date for their
  removal. An old key takes only its old values, and a new key only its new ones:
  `code = "unless-listed"` is an error.
- **An old and a new name of the same setting in one file is an error** that names both.
- **`conductor pipeline drift` and `conductor workflow validate` list the old names a repo uses,**
  each with its new name, and still pass. A run doesn't warn about them.
- **Upgrade first, then rename.** An older conductor refuses a file with a key it doesn't know.
  Upgrade every installed binary (`./install-cli.sh` on each machine, the MCP server, the TUI and the
  API server) to 0.49.0 or later, and the pipeline base the repo pins, before the repo writes a new
  name.

## Editor completion: `#:schema`

conductor publishes a JSON Schema for `.conductor/pipeline.toml` and `.conductor/verify.toml`
(#4425, conductor 0.49.0+), made from the code that reads each file: every key with its
description, its default and its allowed values. With it an editor completes a key, shows what
it means and marks one the file can't have, or a value of the wrong type, before conductor reads
the file. Give the file this first line, with the version of the base the repo pins:

```toml
#:schema https://raw.githubusercontent.com/devinrosen/conductor-ai/v0.49.0/docs/schemas/pipeline.json
```

and in `verify.toml` the same line ending in `verify.json`. The TOML language server
[Taplo](https://taplo.tamasfe.dev/) reads it, and so do the editor extensions built on it, such
as Even Better TOML for VS Code. conductor-ai's own two files point to the schema in the repo,
`#:schema ../docs/schemas/pipeline.json`.

- **`conductor pipeline bump` moves the version** in the line when it moves `base`, in both files,
  and never adds one: a file without the line keeps none. A line with a path, another host or a
  branch is left as it is.
- **`conductor pipeline schema <pipeline|verify|config>` prints the schema** of the installed
  conductor, for an editor without the network or a conductor between releases. It reads no
  settings file, so it never prints a value from one.
- **The old setting names** ([above](#old-setting-names)) are in the schema, marked deprecated,
  and the schema refuses an old and a new name together, as conductor does.
- **Rules that go across keys stay in conductor:** cargo-only keys with `[commands]`, the allow
  and deny lists of `[review]`, a `[queue.branch_suites]` with both `merges_between_runs` and
  `runs_only_at_release = true`, the ranges of a duration. The schema's description says so where
  one applies, and `conductor pipeline verify-config` or any command that reads the file names
  the key.

## Per-agent model overrides

A repo can change the model one agent runs on without overriding its brief (#3646), so the
brief stays the base's and doesn't drift. From 0.27.0 the base runs `implement` on
`claude-opus-5-5`; this moves it back to Sonnet:

```toml
# .conductor/pipeline.toml
base = "0.27.0"

[models]
implement = "claude-sonnet-5-5"
```

For a local experiment that shouldn't be committed, set the same table per repo in
`~/.conductor/config.toml`:

```toml
[repos.conductor-ai.models]
implement = "claude-sonnet-5-5"
```

A key is the agent's name as the workflow calls it (`call implement`); a path call
(`call ".conductor/agents/plan.md"`) also matches its file stem (`plan`). A `pipeline.toml` with
only a `[models]` table (no `base`) is allowed, for a repo that isn't on the base. An empty
model, or one with whitespace, is an error naming the file.

The model an agent step runs on is, highest first:

1. the run-level model: `--model` on `workflow run` or resume, the TUI model picker, MCP `model`;
2. `[repos.<slug>.models]` in `~/.conductor/config.toml` (the local experiment beats the
   committed choice);
3. `[models]` in `.conductor/pipeline.toml`: the worktree's file if it exists, else the repo's
   (the same rule as the pin);
4. the brief's `model:` frontmatter (the brief resolves worktree, then repo, then base, as
   always);
5. the runtime's default model.

The TUI model picker pre-fills a run-level model from the worktree, repo or global
`defaults.model`; accepting one beats every per-agent override, as it beats every brief's
frontmatter. CLI, MCP and queue runs pass no run-level model unless asked.

- **Read live.** Unlike the pin, the tables aren't recorded at the run's start: each agent step
  reads them, so a `[models]` change in a PR's worktree applies to that PR's own run.
- **Recorded.** `agent_runs.model` holds the model the step ran on.
- **Checked.** `conductor workflow validate` warns (never fails) on a key that names no agent
  the repo's workflows call, in any layer, required or `optional`.
- **Listed.** `conductor pipeline drift` lists the active overrides under `Model overrides` (and
  `model_overrides` in `--json`), with the table each comes from. They are intended, so they
  never count as drift.
- `conductor pipeline bump` keeps `base` in the file's root table when it rewrites the pin.

## Agent isolation

Every headless agent run is launched isolated from the personal Claude setup of whoever runs
conductor (#3729), so a pipeline behaves the same on every machine and doesn't pay for tools
no agent uses:

- `--strict-mcp-config`: no MCP servers;
- `--setting-sources project`: the project's settings, skills and CLAUDE.md stay; user
  settings (`~/.claude/settings.json`, with its `env`, permission rules, hooks and any
  `apiKeyHelper`), user plugins and the user CLAUDE.md are dropped;
- `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1`: no auto-memory.

Every turn gets the same setup, feedback resumes included. `CLAUDE_CONFIG_DIR`, the step's
model and the workflow's explicit `--plugin-dir` arguments still apply. Interactive sessions
are not affected. The agent's stderr log says which applies (`[conductor] Agent isolation:
on` or `off (...)`).

Isolation is on by default. A repo whose agents need an MCP server or a user plugin turns it
off in `.conductor/pipeline.toml`:

```toml
# .conductor/pipeline.toml
base = "0.27.5"

[agents]
isolate = false
```

For a local override that shouldn't be committed (in either direction, for example to debug),
set it per repo in `~/.conductor/config.toml`:

```toml
[repos.conductor-ai]
isolate_agents = false
```

Whether a run is isolated is, highest first:

1. `[repos.<slug>] isolate_agents` in `~/.conductor/config.toml`;
2. `[agents] isolate` in the **registered checkout's** `.conductor/pipeline.toml`;
3. on.

- **The worktree's own file is not read.** Unlike `[models]`, a PR branch can't opt its own
  agents out: review, triage and address-reviews agents run with permissions skipped and read
  the PR's untrusted text, and with isolation off they would load the user's MCP servers and
  plugins. The trade-off: a change to `[agents]` takes effect once it is on the registered
  checkout (merged and pulled), not on the branch that makes it. Use `isolate_agents` in
  `~/.conductor/config.toml` to turn it off at once.
- **Read live** at each agent run, like `[models]`, and never recorded on the run.
- **Fails closed.** A `pipeline.toml` that can't be parsed logs a warning and keeps isolation
  on. `isolate` takes a TOML bool only; any other key in `[agents]` is an error.
- A `pipeline.toml` with only an `[agents]` table (no `base`) is allowed, for a repo that isn't
  on the base.
- A conductor older than 0.27.5 refuses a `pipeline.toml` with an `[agents]` table, as it
  would any unknown table, so upgrade every installed binary before committing one.

### Pushing to GitHub

By default an agent step can't push to GitHub (#4786). The workflow's script steps push, so an
agent that pushes does it by accident. It can still fetch, commit, push to a local folder, and
read and comment with `gh`. Script steps and interactive sessions are not affected.

- **git.** Every headless agent, whatever its runtime, starts with git settings in its
  environment (`GIT_CONFIG_COUNT` and its pairs) that send a push to `https://`, `ssh://` or
  `git@` to an address no git helper serves. It fails before any network call:

  ```text
  git: 'remote-agent-push-refused' is not a git command. See 'git --help'.
  ```

- **`gh` with a bot.** The agent's `GH_TOKEN` has `contents: read` and the app's other
  permissions unchanged, so it can't push, delete a branch or merge. When GitHub doesn't give
  such a token, the agent gets none and uses the person's `gh` login, with a warning in its log.

A repo whose own agent has to push names it in `.conductor/pipeline.toml`. That agent gets
neither the git settings nor the reduced token:

```toml
[agents]
can_push = ["sync-docs"]
```

- **Names** are those the workflow's `call` uses. `conductor pipeline verify-config` warns about
  a name without an agent file.
- **Only the registered checkout's file counts**, as for `isolate`: a PR can't allow its own
  agents. A change takes effect once it is merged and pulled. A file that can't be parsed
  refuses, with a warning.
- **The agent's stderr log** says which applies, after the line about isolation: `[conductor]
  Push to GitHub: refused` or `allowed ([agents] can_push)`.
- A conductor older than 0.55.0 refuses a `pipeline.toml` with `can_push`, as it would any
  unknown key, so upgrade every installed binary before committing it.

The limits:

- It stops accidents, not an agent that tries to get around it: the agent could change its own
  environment.
- Without a bot, `gh` has all the rights of the person's login, so `gh api` could still delete a
  branch. Only the git part applies there. The same goes for a runtime other than `claude`, which
  gets no bot token from conductor.
- Git prefers a remote's own push address (`remote.<name>.pushurl`) and a longer `pushInsteadOf`
  or an `insteadOf` alias of the person's over these settings. When such a remote points to a
  server, a push to it isn't refused, and the agent's log warns with the remote's name.
- `conductor` commands that push by themselves, such as `conductor worktree delete`, are refused
  too when an agent runs them.

## Prompt-cache lifetime

Claude Code writes its prompt cache with a one-hour lifetime, billed at 2× the input price.
Cache writes are most of what a pipeline spends, and most agent steps finish in a few minutes,
so they pay for an hour of cache they never use. A workflow agent step that is short and
never sits idle long between turns is launched with `FORCE_PROMPT_CACHING_5M=1`, which makes
Claude Code write the five-minute cache instead, billed at 1.25× (#3730). The variable reaches
every turn of the step, feedback resumes included.

A step that can idle longer than five minutes between turns keeps one hour: when the cache
expires mid-run, the next turn writes the whole context again, which costs more than the
short lifetime saves. Long builds or test runs, polls (verify-acceptance waits up to 9
minutes for CI) and human feedback are the usual causes.

The lifetime of an agent step is, highest first:

1. `[repos.<slug>] short_agent_cache` in `~/.conductor/config.toml`: `false` puts every agent
   step of the repo on one hour; `true` lets the layers below decide even when `pipeline.toml`
   turns them off;
2. `[agents] short_cache = false` in `.conductor/pipeline.toml`, the pipeline-wide switch:
   every agent step on one hour;
3. the agent's entry in `[cache_ttl]` in `.conductor/pipeline.toml`, `"5m"` or `"1h"`;
4. `cache_ttl: 5m` or `cache_ttl: 1h` in the brief's frontmatter;
5. the agent's role: `reviewer` five minutes, `actor` one hour.

```toml
# .conductor/pipeline.toml
base = "0.27.5"

[cache_ttl]
review-ios-build = "1h"   # a reviewer that runs a long build
label-ticket = "5m"

# [agents]
# short_cache = false     # every agent step on one hour
```

```toml
# ~/.conductor/config.toml
[repos.conductor-ai]
short_agent_cache = false
```

The base's briefs tag the actors that are short (`plan`, `triage-reviews`, `complete-plan`,
`refresh-summary`, `label-ticket`, `draft-gh-issue`) with `cache_ttl: 5m`, and tag the long ones
(`implement`, `verify-acceptance`, `fix-verify`, `fix-ci-failures`, `address-reviews` and the
other committing actors) with `cache_ttl: 1h`. Reviewers get five minutes by role.

- **Tune a base agent with `[cache_ttl]`**, not by overriding its brief. Keys match the way
  `[models]` keys do: the name the workflow calls, and a path call's file stem.
- **Check a repo's own reviewers.** An overriding reviewer brief gets five minutes by role. If it
  runs a long build or test command, tag it `cache_ttl: 1h` or add it to `[cache_ttl]`.
- **Read live** at each agent step, the worktree's `pipeline.toml` if it exists, else the
  repo's, like `[models]`. Only the price changes, so a PR branch may set it.
- **Falls back to one hour.** A brief whose `cache_ttl` isn't `5m` or `1h`, or a brief that
  can't be read, logs a warning and keeps one hour, Claude Code's default; the lifetime lookup
  never fails a step. In `pipeline.toml`, a `[cache_ttl]` value other than `"5m"` or `"1h"`,
  an empty agent name or a `short_cache` that isn't a TOML bool makes the file invalid, an
  error naming it, which fails the steps that read it as any invalid `pipeline.toml` does.
- **Only workflow agent steps.** `conductor agent run` launched by hand, the TUI and
  interactive sessions keep one hour.
- **Checking it.** The step's log line says which applies (`step '<name>': prompt cache 5m
  (<setting>)`). In a step's stream-json log, the final `result` event's
  `usage.cache_creation.ephemeral_5m_input_tokens` is above 0 and `ephemeral_1h_input_tokens`
  is 0 on a five-minute step. A step whose `cache_creation_input_tokens` go up after a move to
  five minutes is idling past the lifetime and belongs on one hour.
- A `pipeline.toml` with only a `[cache_ttl]` table (no `base`) is allowed. A conductor older
  than 0.27.5 refuses a `pipeline.toml` with a `[cache_ttl]` table or `[agents] short_cache`.

## PRs that run no CI

Right after a push GitHub hasn't registered a PR's checks yet, so verify-and-merge waits when none
are reported: about 2 minutes in `check-pr-ready.sh` and 5 in `wait-for-pr-checks.sh`. A repo whose
PRs run no CI can skip those waits (#3812):

```toml
# .conductor/pipeline.toml
[ci]
runs_on_prs = false   # true (the default): wait for checks to register
```

- **Read from the PR's base branch only** (`origin/<base>`, fetched first), never from the worktree,
  the registered checkout or the environment, so a PR can't change it for its own merge. The PR that
  adds the setting still waits.
- **Reported required checks always count.** verify-and-merge looks the setting up only when none are reported. A
  failing or running required check refuses the merge or is waited for as before, and so does a
  check that was named before a base merge. The "no checks reported" warning stays.
- **The release run doesn't wait for a check that isn't required** when the setting is there
  (#4105). The [release gate](#checks-at-the-release-gate) lists such a check as not finished.
- **Falls back to waiting.** `runs_on_prs` takes a bare TOML bool under a `[ci]` header. The scripts
  print a note and wait on any other value or when the base can't be fetched; conductor refuses a
  `pipeline.toml` with another value or an unknown `[ci]` key.
- **Not inferred from `.github/workflows`.** A repo can have workflows that never report on an open
  PR, and CI can come from a GitHub app, so an empty or non-empty folder says nothing. Remove the
  setting when the repo adds CI, or a PR can merge before its checks register.
- A `pipeline.toml` with only a `[ci]` table (no `base`) is allowed.
- `runs_on_prs` needs base 0.49.0 or later and the binary from the same release: older binaries
  refuse the key, so upgrade every installed binary, and the base, before committing it
  ([old setting names](#old-setting-names)).

## Rerunning a check that failed on infrastructure

verify-and-merge reruns a failing required check once when it failed on an infrastructure error
rather than on the PR (#4304). `check-pr-ready.sh` and `wait-for-pr-checks.sh` do it through
`lib-ci-rerun.sh`: they read the failed jobs of the check's GitHub Actions run, run
`gh run rerun <run> --failed` once that run has finished, and wait for the checks again.

Every failed job of the run, required or not, must have a line in its failed steps' log (or its
failure annotations) that matches `CI_INFRA_RE`, the one list of patterns in the library:

| Group | Examples |
|---|---|
| a failed or broken download | `failed to download`, `spurious network error`, `InvalidArchive`, `unexpected EOF`, curl's network exit codes |
| DNS | `could not resolve host`, `no such host`, `ENOTFOUND` |
| connection and TLS | connection reset, refused or timed out, `i/o timeout`, `TLS handshake` |
| HTTP 429 and 5xx | `HTTP 503`, `returned error: 502`, `429 Too Many Requests`; never a bare number |
| a lost runner | `lost communication with the server`, `received a shutdown signal` |

- **A test failure or a compile error always wins.** A log that matches `CI_REAL_FAILURE_RE` (rustc,
  cargo test, nextest, rustfmt, TypeScript, C-style compilers, Go, Xcode, jest, pytest) is never
  rerun, whatever else it holds. Lines about `localhost` don't count as infrastructure errors.
- **`needs`:** a job that failed only because a job it needs failed, such as one that collects the
  results of others, is judged by that job. The `needs` come from the workflow file at the head; a
  job of a reusable workflow isn't matched and stops the rerun.
- **Once per head commit:** a run above attempt 1 is never rerun, whoever reran it.
- **Never rerun:** a check that isn't a GitHub Actions job, a log that can't be read, and anything
  in a dry run. The check then refuses as it would without this.
- **Permission:** the `gh` login the steps run with needs write access to the repo's Actions
  (`actions: write` for a fine-grained token or an app). Without it GitHub refuses the rerun, and
  the check refuses with a note saying so.
- **No setting turns it off:** it acts only on a check that would have stopped the merge. The wait's
  45 minutes cover the first round and the rerun together.

## Workflow diagrams in the PR: `[pr_body] workflow_diagrams`

A PR the pipeline opens (`push-and-pr.sh`) gets a `## Workflow diagrams` section, after
`## Smokes` and before `## Risks and open questions`, when it changes a workflow
(`.conductor/workflows/*.wf`) or a workflow template (`conductor-core/templates/*.wft`) (#4283).
`pr-body.sh` adds it from `workflow-diagrams.sh`, which draws each file with
`conductor workflow diagram` ([language.md](../docs/workflow/language.md#drawing-a-workflow)):

- **Changed:** a collapsed `<details>` with the base branch's diagram and this PR's, each in a
  ```` ```mermaid ```` block GitHub renders. When both draw the same, one diagram and a line saying
  so. The PR's side is validated, so a step with an error is marked; the base's side isn't, since
  checking it against the PR's files would mark false errors.
- **Added:** this PR's diagram only. **Deleted:** one line. A rename is a delete and an add.
- **Not drawn:** a template whose body doesn't parse is listed as `template, not drawn`; a `.wf`
  that doesn't draw is listed with the first line of the error.
- **Size:** at most 5 diagrams and 60,000 characters, lowered to what GitHub's 65,536-character
  limit leaves after the rest of the body. The files past the cap are listed with the command that
  draws them.
- **When:** only when the PR is opened. iterate-pr's `update-pr-smokes.sh` doesn't refresh it, so a
  later change to a workflow leaves the first diagrams in the description.

A repo can turn it off:

```toml
# .conductor/pipeline.toml
[pr_body]
workflow_diagrams = false   # true (the default): add the section
```

- **Read from the working tree** of the PR's branch. `workflow_diagrams` takes a bare TOML bool;
  any other value leaves the section on, and conductor refuses a `pipeline.toml` with a non-bool
  value or an unknown `[pr_body]` key. A `pipeline.toml` with only a `[pr_body]` table is allowed.
- **An older conductor** without `workflow diagram` (before 0.41.0) leaves the section out, with a
  note on stderr, and never fails the PR. An older conductor also refuses a `pipeline.toml` with a
  `[pr_body]` table, so upgrade every installed binary before committing one.
- The fixture tests (`test-workflow-diagrams.sh`) draw with a stub set in
  `WORKFLOW_DIAGRAM_CONDUCTOR`, so they run on any conductor.

## PRs a person merges: `[queue] hold_merge`

Some PRs only a person merges: a release branch's user-facing PRs, say, that QA merges after testing
a build made from the PR's head. A repo lists them, and the milestone queue holds them instead of
running `verify-and-merge` on them (#3920):

```toml
# .conductor/pipeline.toml
[[queue.hold_merge]]
source_type = "jira"      # optional: the ticket tracker (github, jira, ...); unset means any
base_branch = "release/*" # a glob over the PR's base branch
reason = "QA merges this PR after TestFlight testing"
```

- **Matching.** An item matches a rule when its ticket's tracker is `source_type` (any tracker when
  unset) and its base branch matches `base_branch`. In `base_branch`, `*` is any run of characters, `/` included,
  `?` is one character, and everything else is literal. This is a glob over a branch name, not the
  [path glob rule](#path-globs) the path settings use. The first matching rule's `reason` is
  shown. Here a Jira PR into `release/2.9` is held, and one into `feat/tkt-796`, or a GitHub issue's
  PR into `release/2.9`, still merges.
- **Read from the registered checkout** (the repo's `local_path`) each time the queue decides, not
  from the PR or its base branch, so a PR can't lift its own hold. Commit the rules to the branch
  that checkout is on.
- **What the queue does.** When a matching item's ticket run finishes with an approved review, the
  item is parked as `held`, with the reason, instead of going to `approved`. It never goes to
  `merging`: no `verify-and-merge` run starts, and the queue pushes nothing to the PR's branch. An
  item already `approved` (by an older runner, a retry or `queue approve`) is held the same way
  before its merge launches. A held item needs no person: it sends no notification, isn't on the
  needs-you list and doesn't hold the next items for its base.
- **Leaving the queue.** When the PR merges, the item becomes `merged` and its dependents go on.
  Until then they stay `pending`, waiting on its PR. When the PR is closed without merging, the item
  is parked as failed ("PR #n was closed without merging"), which notifies and parks its
  dependents. `queue remove` takes a held item out at any time; `queue retry` and `queue approve`
  refuse one.
- **An invalid rule** (an empty `base` or `reason`, an unknown key) or an unreadable
  `pipeline.toml` parks the item as a failed merge, without merging it. Fix the file, then run
  `conductor queue retry`.
- A `pipeline.toml` with only a `[queue]` table (no `base`) is allowed.
- It needs conductor 0.33.1 or later: older binaries refuse a `pipeline.toml` with a `[queue]`
  table, so upgrade every installed binary before committing one. `base_branch` needs conductor
  0.49.0 or later ([old setting names](#old-setting-names)). No base script reads it.
- **For PRs whose queue work ends at the approved review**, so that the item leaves the active
  queue instead of waiting as `held`, use [`[queue] finish_on_approve`](#finishing-without-merging-queue-finish_on_approve).
  A PR may match a rule of only one of the two lists.

## Finishing without merging: `[queue] finish_on_approve`

For some PRs the queue's work is done when the ticket run ends with an approved review, and a
person merges the PR days later: QA, say, after testing a build of the PR's head. `hold_merge`
keeps such an item in the queue, `held`, all that time. A `finish_on_approve` rule hands it off
instead, optionally after a workflow of the repo's (#4076):

```toml
# .conductor/pipeline.toml
[[queue.finish_on_approve]]
source_type = "jira"      # optional: the ticket tracker (github, jira, ...); unset means any
base_branch = "release/*" # a glob over the PR's base branch
reason = "QA merges MOB ticket PRs after TestFlight testing"
workflow = "qa-handoff"   # optional: run this workflow on the item's worktree first
```

- **Matching** is that of [`hold_merge`](#prs-a-person-merges-queue-hold_merge): `source_type`
  and the `base_branch` glob, where `*` also matches `/`. The first matching rule applies. The rules are
  read from the registered checkout each time the queue decides.
- **What the queue does.** When a matching item's ticket run ends with an approved review, the
  queue doesn't prepare, merge or hold it: no `prepare-merge` or `verify-and-merge` run starts, and
  the queue pushes nothing to the PR's branch. Without a `workflow` the item is `handed_off` at
  once, with the PR open and the rule's `reason` shown.
- **With a `workflow`,** that workflow runs first, on the item's worktree, in the queue's
  `handoff` phase. It is admitted, and takes its places in the `agent` pool, as a ticket run does,
  so the usage limits and `max_concurrent` apply. It gets `ticket_id`, and `pr_number` when it
  declares that input. When it completes, the item is `handed_off`. When it fails, the item is
  parked as a failed run, which notifies as any run failure does; `conductor queue retry` resumes
  that run (`--from-step` included), or runs the workflow again, and never starts the ticket over.
- **`handed_off`** is a finished state: `queue status` lists the item with the merged and closed
  ones (shown with `--all`), with "Handed off: <reason>", and `queue wait` and `queue.empty` don't
  wait for it. It needs no person. `queue retry` and `queue approve` refuse it; `queue remove`
  takes it out.
- **Its dependents wait until its PR merges,** as they do behind a held item, because they may
  need its code: a handed-off item isn't done for them. `queue status` says which PR they wait for.
  A `queue retry --after` or `queue hold --after` that waits for it also lasts until that merge.
- **After the hand-off.** When a person merges the PR, the item becomes `merged` and its dependents
  go on. When the PR is closed without merging, the item is parked as a failed merge ("PR #n was
  closed without merging"), which parks its dependents; `queue retry` decides again how it ends.
- **A PR that a `hold_merge` rule and a `finish_on_approve` rule both match is refused:** the item
  is parked as a failed merge whose reason names both rules, and neither rule wins. Fix the file,
  then run `conductor queue retry`.
- **An invalid rule** (an empty `base` or `reason`, an unknown key, a bad `source_type`, an empty
  `workflow` or one that isn't a workflow name) or an unreadable `pipeline.toml` parks the item as a
  failed merge, as an invalid `hold_merge` rule does. So does a `workflow` that doesn't load from
  the item's worktree, the repo or its pipeline base.
- **It needs conductor 0.46.0 or later on every installed binary:** `[queue]` refuses an unknown
  key, so an older binary (the MCP server, the TUI, the API server, the `conductor` that script
  steps call) refuses a `pipeline.toml` that has `finish_on_approve`. Upgrade them all before
  committing a rule. No base script reads it.

## Device suites on the base branch: `[queue.branch_suites]`

A repo whose device suites (simulators, emulators, hardware) are too slow to run for every ticket
can have the queue run them on the base branch after every N merges it makes there (#4491):

```toml
# .conductor/pipeline.toml
[queue.branch_suites]
merges_between_runs = 5      # a whole number, 1 or more
base_branch = "release/*"    # a glob over the base branch, where `*` also matches `/`
```

- **Only at the release** (#4594, conductor 0.49.0). A repo whose release runs the device suites
  writes `runs_only_at_release = true` instead of `merges_between_runs`: the queue then never
  starts a run by itself, whatever the number of merges, and not after `--accept` either. It still
  counts the merges, `--run` still starts a run, and a merge may still leave the device suites to
  the base branch. The merge's note says the suites run on the base branch at the repo's release,
  with no number, and `queue status` shows `only at the release`. `runs_only_at_release = true`
  together with `merges_between_runs` is an error naming both keys; `false` is the same as leaving
  it out.
- **What runs.** The base workflow `branch-suites`, in a worktree of the base's newest commit. Its
  one step, `verify-device`, runs `.conductor/scripts/verify` with `VERIFY_STAGE=device` and the
  last good commit as `FEATURE_BASE_BRANCH`: the checks of `.conductor/verify.toml`'s device stage
  (`[commands] device`, and the `[[test_when]]` entries with `stage = "device"` whose `paths` match
  the changes since that commit). `[step_pools] verify-device` gives it its pool, as it does verify's
  own device step.
- **Failures.** A failure runs once more on the same commit. A second one holds the queue's merges
  into that base until `conductor queue branch-suites <repo> --base <branch> --run` passes or a
  person runs `--accept`. Tickets of other bases go on merging.
- **Read each time.** The table is read from the registered checkout at each decision, so a change
  to `merges_between_runs` takes effect without restarting the runner. Without the table, nothing
  is counted and nothing runs.
- **An invalid value** is refused with a message that names the key: a `merges_between_runs` that is
  missing (without `runs_only_at_release = true`), 0, negative, fractional or a string, both
  cadences at once, a missing or empty `base_branch`, or an unknown key.
  `[queue]` refuses it as it refuses any invalid key, so the ready check and every queue decision
  that reads `[queue]` report it.
- **It needs conductor 0.47.0 or later on every installed binary,** and a pipeline base with the
  `branch-suites` workflow (0.47.0 or later): an older binary refuses a `pipeline.toml` with the
  table, and with an older base the runner notes that the workflow isn't found and starts nothing.
- **At the merge** (#4492), a PR into a base the table matches doesn't run the device suites
  again around its own merge, as long as a full device run passed on its own changes: prepare-merge
  skips `device-pending` and the device part of the checks, and merge-prepared, after the base
  moved, skips the device-stage `[[test_when]]` entries of `merged-base-suites`, the device stage of
  `verify` and, with `checks_after_review = "quick"`, `merged-suites`. The build, lint, the other tests and
  suites, CI and the acceptance verification run as before. The step `device-on-base`
  (`device-on-base.sh`, which asks `conductor pipeline device-on-base`) decides, and runs the stage
  as before at any doubt: a commit since the last device pass that is more than a clean merge of the
  base and touches a path the device stage covers (a review fix, a conflict resolved by hand), an
  early check (`run_early`) as the only pass, or, in prepare-merge only, a proof test the PR lists
  in a covered file. merge-prepared (1.6.0, #4594) leaves that proof rule out: its step passes
  `PROOF_RULE = "false"`, because the proof tests were checked at the prepared head and it has no
  `check-proof`. A repo whose `[commands] device` commands run only part of its code names that
  part with `[commands] device_paths` in `verify.toml` ([below](#repo-configuration-conductorverifytoml)),
  so a proof test or a commit in other code doesn't keep the suites at the merge. The merge gate
  and both PR comments say that the device suites run on the base branch every N merges (or at the
  repo's release), with the commit they last passed on for the PR. The skip needs conductor 0.47.0 and a 0.47.0 base;
  an older one runs the stage at the merge as before. The rules are in
  [docs/workflow/verify-and-merge.md](../docs/workflow/verify-and-merge.md#device-suites-on-the-base-branch).

How the queue counts, runs and holds is in
[docs/queue.md](../docs/queue.md#device-suites-on-the-base-branch).

## What an agent may do: `[queue] agent`

`[queue.agent]` sets the most that any watch mode may let an agent do with the repo's queue items
(#3999). It needs conductor 0.46.0 or later: an older one refuses the unknown key.

```toml
# .conductor/pipeline.toml
[queue.agent]
answer_holds = true          # queue recheck
answer_gates = ["plan", "review_stop", "pipeline", "removed_tests"]  # the gates it may answer
retry = true                 # queue retry
fixes = { attempts = 1, longest = "1h" }  # queue fixing marks per item, and the longest one
cost_cap_usd = 20            # the most an item's runs may cost while a mode lasts
```

- **The watch mode** is picked on each machine with `conductor queue watch-mode`, from the built-in
  `off`, `day` and `night` or the machine's own (`[queue.watch_modes]` in `config.toml`). For each
  key the stricter of mode and policy applies: false over true, the gate kinds both list, no fixes
  when either has `fixes = "none"`, else the fewer attempts and the shorter `longest`. A key left
  out has `off`'s value, except that a policy without `cost_cap_usd` leaves the
  mode's cap.
- **A repo without `[queue.agent]` allows agents nothing**, in every mode, and so does one whose
  `pipeline.toml` can't be read. A person is never limited.
- **It is read from the repo's registered checkout** each time it is needed, never from an item's
  worktree, as `hold_merge` is, so a PR can't widen its own item's policy.
- **`fixes`** needs both parts: `attempts` of 1 or more, and `longest`, a duration of a minute or
  more. `"none"` lets an agent set no `queue fixing` mark. A missing part, 0 attempts, a `longest`
  under a minute or a bare number is an error that names the part. It needs conductor 0.51.0 or
  later; the older `fix_attempts` and `fix_hours` are in [Old setting names](#old-setting-names).
- An unknown key or gate kind, and a cap that isn't above 0, is an error that names it.

[Watch modes and the agent policy](../docs/queue.md#watch-modes-and-the-agent-policy) has the modes'
values, what each action needs, the gate kinds, the refusals (exit 74, `agent_not_allowed:` on MCP)
and the cost cap.

## Giving the agent slot back during long tool calls: `[queue] give_back_slot_after`

An agent step that runs a long test suite holds its slot in the agent pool while no model works. A
repo can let it give the slot back while its agent only waits on long tool calls, so that another
ticket's agent can work meanwhile (#4152). It is off by default:

```toml
# .conductor/pipeline.toml
[queue]
give_back_slot_after = "2m"   # a whole number and s, m or h; at least 10s
```

- **What counts as long.** Every open tool call of the step's agent has run longer than the
  setting, and none runs a subagent. The run takes its slot back the moment a call ends or a new
  one starts, also when the pool is full, so two agents can work at once for a while.
- **Which slot.** Only the place a run holds itself for one agent step: not a `parallel` block's, a
  parent's or the gate place.
- **Which file.** The worktree's `pipeline.toml` when it has one, else the repo's, as for
  [`[step_pools]`](#a-pool-for-a-script-step-step_pools). It is read when a run starts and at each
  resume. An invalid value is refused like any other `pipeline.toml` error; a file that can't be read
  at a resume is logged, and the run keeps its slot.
- More in [docs/queue.md](../docs/queue.md#giving-the-agent-slot-back-during-long-tool-calls).
- A `pipeline.toml` with only a `[queue]` table (no `base`) is allowed.
- It needs **conductor 0.37.0** or later: older binaries refuse a `pipeline.toml` with this key, so
  upgrade every installed binary before committing it. No base script reads it.

## Waiting for a check a criterion depends on: `[acceptance] max_check_wait`

When an acceptance criterion is only that a GitHub check passes, and the check is still running on
the head `verify-acceptance` verified, the agent answers `needs_check` with the check's name, and a
script step after it waits for the result instead of asking a person (#4521):
`wait-for-criterion-checks` in `prepare-merge` and `wait-for-fixed-criterion-checks` in
`reverify-acceptance-fix`, both in the `external` pool, so the wait holds no agent slot. A pass
makes the criterion `pass` and a failure `fail`, each with the job's link; a check still running at
the end, skipped or not on the head, or a PR head that moved meanwhile, asks a person with the
reason ([verify-and-merge](../docs/workflow/verify-and-merge.md#criteria-that-need-a-person)).

```toml
# .conductor/pipeline.toml
[acceptance]
max_check_wait = "30m"   # the default; a whole number and s, m or h; at most "45m"
```

- **All checks together.** The limit covers every check the step waits for, not each one.
- **`"0s"`** turns the wait off: each `needs_check` criterion asks a person at the gate.
- **Which file.** `wait-criterion-checks.sh` reads it from `.conductor/pipeline.toml` on
  `origin/<base branch>`, so a PR can't lengthen its own wait. An invalid value there, or a file that
  can't be read, is a note in the step's log, and the wait is 30m. The maximum keeps the wait
  inside the step's timeout; a longer value is cut to 45m.
- A `pipeline.toml` with only an `[acceptance]` table (no `base`) is allowed.
- It needs **conductor 0.49.0** or later: older binaries refuse a `pipeline.toml` with this table, so
  upgrade every installed binary before committing it. Without the table the default applies, and
  the base needs no `min_conductor` raise.

## A pool for a script step: `[step_pools]`

Some scripts can't run twice at once on a machine: tests that need the one simulator, for example. A
repo gives such a step a pool, and the milestone queue's runs take turns in it (#4094):

```toml
# .conductor/pipeline.toml
[step_pools]
verify-device = "simulator"
```

- **Matching.** The key is a step name. Every `script` step with that name, in any workflow the repo
  runs and in child workflows, takes a place in the pool. A `resource` written in a workflow file
  wins. Only `script` steps count: a `call workflow verify` isn't one, but the `script verify-device`
  inside that workflow is.
- **The device stage** (#4115). Since 0.39.0 the base `verify.wf` runs the checks in stage steps,
  `verify-build`, `verify-lint`, `verify-test` and `verify-device`, and its `verify` step only adds
  their results up. Give a simulator pool to `verify-device`, and name the checks that need it in
  `.conductor/verify.toml`: `[commands] device`, or `stage = "device"` on a `[[test_when]]` entry.
  Lint, the build and the other tests then hold no simulator. `device-pending` (#4117), which asks
  whether the device stage is still to run after review rounds deferred it, runs no device check
  and needs no pool. A pool on `verify` is held only while
  the stages' results are added up in `verify.wf`; `merge-prepared`'s `verify`, which runs every
  stage in one step, still holds it there. `conductor workflow validate` warns when `[step_pools]`
  names `verify` and not `verify-device` while the `verify` workflow that applies has a
  `verify-device` step.
- **The pool** is any name without whitespace, `*` or `{{…}}`. `check` and `merge` are the queue's own
  and are refused. `agent` is allowed, for a script that must not run beside an agent, and so is
  `external`, for a step that waits on something outside (`my-deploy-wait = "external"`): it has no
  limit, and shows the step as waiting
  ([docs/queue.md](../docs/queue.md#the-external-pool)). Any other pool's size is
  `[queue.pools]` in the user's `~/.conductor/config.toml`, one place by default
  ([docs/queue.md](../docs/queue.md#a-pool-for-a-repos-own-step)).
- **Which file.** The worktree's `pipeline.toml` when it has one, else the repo's, as for `[models]`:
  a PR that adds the table uses it in its own run. It is read when a run is created and stored in the
  run's definition, so a resume of a run from before the change goes on without it.
- **Checked by `conductor workflow validate`.** A name that an agent `call` has is an error, because
  that step would take no agent slot. A name that no `script` step of the repo's workflows has is a
  warning, as is `verify` without `verify-device` (above).
- **Runs outside the queue take their place here too,** as a queued run does, with a pool assigned for
  their agent steps or without; only one assigned to `none` takes none
  ([docs/queue.md](../docs/queue.md#runs-outside-the-queue-in-a-pool)). The `verify-acceptance` agent
  of a merge takes none, when it runs a single test for a criterion. For it, let the command take the
  place itself (below).
- A `pipeline.toml` with only a `[step_pools]` table (no `base`) is allowed.
- It needs conductor 0.49.0 or later: older binaries refuse a `pipeline.toml` with a `[step_pools]`
  table, so upgrade every installed binary before committing one
  ([old setting names](#old-setting-names)). No base script reads it.

**A place around a command** (#4153). A script that also runs outside a named step wraps the part that
needs the pool in `conductor queue pool run`. It then takes turns wherever it runs: in a step, in an
agent's tool call, in a merge or in a terminal. In a step that has the place already it starts at once.

```bash
#!/usr/bin/env bash
# .conductor/scripts/ui-test.sh: the UI tests, one at a time on this machine.
set -euo pipefail
exec conductor queue pool run simulator -- xcodebuild test -scheme App "$@"
```

- **The exit code is the command's own,** and so are its stdout and stderr. While it waits, stderr says
  who has the place. `--max-wait 10m` gives up with exit code 75.
- **Tell agents to start such a script in the background and to follow its output.** The wait can last
  longer than a tool call may, and the call's end would end the command.
- **The arguments don't show.** `conductor queue pool list` shows the program's name and its run. Say
  what the command is for with `--label "UI tests"` (conductor 0.45.0 or later), which everyone who sees
  the list can read. Outside a run, a command without a label shows its worktree.
- It needs **conductor 0.42.0** or later. No base script calls it.
- More, with every exit code and limit:
  [docs/queue.md](../docs/queue.md#a-pool-place-around-a-command).

**The base's defaults** (#4189). Without a `[step_pools]` entry, the base's CPU-heavy script steps
take a place in the queue's `compute` pool, which has 2 places unless `[queue.pools] compute` says
otherwise: `quick-check`, `verify`, `verify-build`, `verify-lint`, `verify-test`, `verify-device`, `analyze-lint`,
`reanalyze-lint`, `precheck-tests` (kept for runs started before 0.39.0), `acceptance-checks`,
`fixed-checks` (#4400), `approval-checks` and `merged-checks` with `SPLIT = "run"` (#4617),
`merged-build`, `merged-base-suites` (#4617), `merged-suites`, `synced-suites`, `fixed-suites` and
`resolved-suites` ([docs/queue.md](../docs/queue.md#the-compute-pool)).

The base's steps that wait for CI checks take a place in the `external` pool, which has no limit
(#4274): `wait-for-merged-checks`, `wait-for-ci-merged-checks`, `wait-for-refused-checks`,
`wait-for-pending-checks`, `wait-for-device-checks`, `wait-for-approval-checks`, `wait-for-fix-checks`,
`wait-for-note-fix-checks`, `wait-for-rereview-checks`,
`wait-for-acceptance-checks`, `wait-for-fixed-checks` (#4400), `wait-for-approval-results`,
`wait-for-merged-results` (#4617), `wait-for-criterion-checks`,
`wait-for-fixed-criterion-checks` (#4521) and `wait-for-release-checks`
([docs/queue.md](../docs/queue.md#the-external-pool)).

- **Overriding.** A repo's `[step_pools]` entry wins over a default, and a workflow file's own
  `resource` wins over both. A repo whose tests need the simulator sets `verify-device = "simulator"`. To
  let a step run with no place at all, rename the step in an override; a step can't be given "no
  pool" in `[step_pools]`.
- **Not in the base files.** The defaults live in conductor (0.37.3 or later, and 0.42.0 or later for
  `external`), not in the `.wf` files, so that a repo's `[step_pools]` can still win. An older
  conductor takes no such place,
  and no `min_conductor` raise is needed.
- **The checks of verify.toml** ([What CI already ran](#what-ci-already-ran)) wait for CI in a
  step of their own (#4400, #4617): `wait-for-acceptance-checks`, `wait-for-fixed-checks`,
  `wait-for-approval-results` (ci-at-approval) and `wait-for-merged-results` (merge-prepared) are
  in `external`, and `acceptance-checks`, `fixed-checks`, `approval-checks` and `merged-checks`,
  which run what is left without waiting, in `compute`. A repo's `[step_pools]` can move any of
  them. The device checks those steps leave run in `merged-suites` and `fixed-suites`, which start
  only when one is left. So a repo with a simulator sets `merged-suites = "simulator"` and
  `fixed-suites = "simulator"`, and no other check holds the simulator.
- **The unsplit steps of an older base:** a pipeline base older than 0.49.0 runs `approval-checks`
  and `merged-checks` without `SPLIT`, and they wait for CI in the same step. A step of those names
  gets its default `compute` place only when it sets `SPLIT = "run"`, so these hold no place under
  a newer conductor, as before. A repo's `[step_pools]` entry for either still wins, on both shapes.
- **An older conductor with this base** runs the split steps with no place, as above. Its
  `pr-body` doesn't know `wait-for-approval-results`, so when CI left nothing for `approval-checks`
  to run, `## Verification` shows verify's section instead of the approval's table until conductor
  is upgraded. Nothing else changes, and no `min_conductor` raise is needed.
- **Checks.** `conductor workflow validate` warns only about the repo's own `[step_pools]` names: a
  repo without those steps gets no warning for the defaults.

## More script extensions: `[scripts] extensions`

A repo can override a base script in any language on runkon's list of script endings (*Scripts in any
language* in [Layered resolution](#layered-resolution)). A repo that uses another language adds its
extension (#4162):

```toml
# .conductor/pipeline.toml
[scripts]
extensions = ["kts"]
```

The repo's `pr-body.kts` then replaces the base's `pr-body.sh`, both for a workflow's
`run = ".conductor/scripts/pr-body"` and for a script that runs `lib_path pr-body`. Its first line
picks the interpreter and it needs its executable bit, like any script step.

- **It only adds.** The default list always applies, and the key can't remove from it. The list stays
  an allowlist so that a stray file, such as the `verify.sh-E` that `sed -i -E` leaves behind on
  macOS, never counts as a script.
- **What an extension looks like.** Without its dot (`kts`, not `.kts`), and only ASCII letters, digits,
  `_` and `-`. Case doesn't matter, and one that is on the default list already is accepted. Any other
  value is refused with an error that names it, as an invalid `pipeline.toml` is.
- **Where it applies.** Runs, `conductor workflow validate` (the detect script of
  `[[review.reviewers]]` included), `conductor pipeline drift` and `bump`, the run's recorded
  overrides, and `lib_path`. Two files for one script in one layer are an error, also when one has an
  added extension.
- **Which file.** The worktree's `pipeline.toml` when it has one, else the repo's, as for `[models]`.
- **When it is read.** When a run, a child run or a resume starts. A key that a run's own step adds
  applies to child runs started after it and to a resume, not to later steps of that same run. An
  invalid file refuses the start, the child run or the resume.
- **Script steps get the whole list** in `RUNKON_SCRIPT_EXTENSIONS`, separated by spaces. A script run
  by hand, or a repo's own fixture test, uses the default list unless it sets the variable.
- A `pipeline.toml` with only a `[scripts]` table (no `base`) is allowed.
- It needs conductor 0.43.0 or later: older binaries refuse a `pipeline.toml` with a `[scripts]`
  table, so upgrade every installed binary before committing one. No base script depends on it.

## Review delivery

`submit-review.sh` posts the review swarm's verdict as a formal PR review by default: APPROVE,
REQUEST_CHANGES or COMMENT, with earlier conductor reviews dismissed after the new one is posted
(#4213). The whole review body is checked for private repo names before it is posted
([docs/private-names.md](../docs/private-names.md)), so a refused body, a check that fails
closed or a failed post leaves the earlier review standing.

The review is recorded against the commit the reviewers read, not the PR head at submit time
(#3860). `review-scope.sh` captures it as `review_head` before any reviewer runs, and
`review-pr` passes it to `submit-review` as `REVIEW_HEAD`. A formal review is posted through the
reviews API with `commit_id` set to that commit; the `<!-- conductor-review-commit: SHA -->`
marker and the step's `reviewed_sha` carry it too. When the PR head moved while the reviewers
ran, or can't be read when the review is posted, the review is **stale**: it is still posted,
anchored to the reviewed commit, with a "Stale review" section, never as an approval, and the
step's output has `stale: true`. The readers that compare a review's commit with HEAD
(`review-scope.sh`, `check-pr-ready.sh`) then don't count it for the newer commits, and the next
round reviews them. A reviewed commit that was never pushed, one the PR head is an ancestor
of, fails the step before it dismisses, files or posts anything, and says the reviewed commit
was never pushed (#4170): GitHub rejects a `commit_id` that isn't on the PR. An overriding `review-pr.wf` or `review-scope.sh` that doesn't
pass `review_head` keeps the old behaviour, the PR head read at submit time, with a warning. A repo whose reviews are
posted under the PR author's own identity, where GitHub refuses an approval or a change request
on your own PR, can post it as a marked PR issue comment instead (#3626):

```toml
# .conductor/pipeline.toml
base = "0.27.0"

[review]
delivery = "comment"   # "review" (the default) or "comment"
```

With `delivery = "comment"`:

- the review body goes out with `gh pr comment`, carrying the same `<!-- conductor-review -->`
  marker and data payload as a formal review, and the step records `event: COMMENT` with the
  comment's id and URL;
- after the new comment is posted, the earlier conductor review comments by a trusted author are
  folded (GraphQL `minimizeComment`, classifier `OUTDATED`), not deleted; a failed fold is a
  warning;
- the scripts that read the last review back (`fetch-previous-round.sh`, `fetch-pr-replies.sh`,
  `pushback-disputed.sh`, `review-scope.sh`, `reuse-review.sh`, `select-reviewers.sh`,
  `check-pr-ready.sh`) see a folded comment as dismissed, and take its commit from the
  `<!-- conductor-review-commit: SHA -->` marker every review body carries;
- `fetch-pr-replies.sh` leaves out only the conductor reviews themselves, with either delivery,
  never every post by the reviewer's login, since that login is often the person whose replies
  the step collects (#4164).

With either delivery those scripts read the reviews with `lib-review-delivery.sh`'s
`posted_reviews`, which runs `conductor pipeline posted-reviews` (#4125). That command owns the
format of a posted review: its markers, its data and whose reviews count. A review by anyone but an
`OWNER`, `MEMBER` or `COLLABORATOR`, or a bot named in `TRUSTED_REVIEW_BOTS`, is ignored. The bots
are named with their `[bot]` suffix with either delivery, though GraphQL leaves it out (#3779).
`review-scope.sh` also asks `conductor pipeline review-scope` what the next review covers. For a
repo that overrides these pieces:

- an override that calls `lib-review-delivery.sh`'s former functions `conductor_reviews`,
  `conductor_review_by_id`, `review_data_jq` or `review_payload_jq` must call `posted_reviews`
  instead, and a copy of the library must take it over;
- a repo's own `iterate-pr.wf` or `quick-fix-pr.wf` must pass `TRUSTED_REVIEW_BOTS` to its
  `pushback-disputed` step. Without it the reviewer app's reviews are ignored there, and the gate
  has no link to the review and lists the pushback of every round.

The worktree's `pipeline.toml` wins over the repo's, as for the pin; an invalid value is an
error naming the file. Switching the setting on an open PR makes the next round a full review,
since the readers only look where the current setting posts. The setting needs base 0.27.0 or
later, and the binary from the same release: older binaries refuse a `pipeline.toml` with a
`[review]` table. Say how reviews are posted in your `developer-context.md` `### Reviews`
section too, so `address-reviews` and `triage-reviews` read the right description.

### Building the review: `conductor pipeline review-body`

`submit-review.sh` asks GitHub, runs the repo's hook, checks for private names, files and posts. What
the review says and how it is posted comes from `conductor pipeline review-body` (#4729, conductor
0.53.0 or later), which a repo's own `submit-review` can call too, in any language. It reads one
JSON object from stdin and git's history in the current directory, calls no GitHub, and prints one
line of JSON. Its input:

| Field | Value |
|---|---|
| `aggregate` | `review-aggregator`'s output |
| `delivery` | `review` or `comment` |
| `own_pr` | whether the account that posts opened the PR |
| `base` | the PR's base branch; null: no finding is dropped for being outside the diff |
| `reviewed_commit` | the commit the reviewers read (`REVIEW_HEAD`) |
| `pr_head` | the PR's head now; null when it couldn't be read, which counts as moved |
| `scope` | `{"kind": "full"}`, or `{"kind": "incremental", "since": "<commit>", "paths": null}`, with `paths` a list when only those files were covered |
| `previous_round` | `fetch-previous-round`'s output, or null |
| `detected` | `code`, `security` and `workflow`: whether the PR changes such files, null when the detector failed; `context`: `detect-file-types`' own words, which the skipped-reviewers section quotes (may be left out) |
| `sections` | `skipped_reviewers`, `coverage` and `since_last_review`: the `[review]` [switches](#review-body-sections) |
| `pipeline_notice` | `text` and `withhold_approval`: the [self-review notice](#the-self-review-notice-in-an-overriding-submit-reviewsh), or null |
| `repo_sections` | what the repo's [own sections](#adding-a-repos-own-sections-review-body-sectionssh) say, or null |
| `file_issues` | whether off-diff findings and warnings are filed as issues |
| `filed` | `key`, `number` and `url` of each issue filed so far (may be left out) |

A value that isn't known is null, not left out: a missing field is an error (exit 1, the reason on
stderr), so a forgotten commit or notice never ends in an approval. The answer:

| Field | Value |
|---|---|
| `body` | the text to post, with its markers and data. Post it whole; text added to it goes before the first marker |
| `event` | `approve`, `request_changes` or `comment` |
| `overall_approved` | the verdict, whatever the event |
| `comment_reasons` | every reason the event is `comment`, the main one first: `delivery`, `pipeline_changed`, `stale`, `incomplete`, `needs_sign_off`, `own_pr` |
| `issues` | the issues to file: `key` (`file:line`), `title`, `body` and `labels` |
| `dropped` | the findings left out: `file`, `line`, `reviewer`, `severity`, `title`, `message` and `why` (`outside_diff`, or `already_blocking` for an off-diff finding that a blocking one covers) |
| `has_data` | false when the body had no room for the data; the next round then reviews the whole PR |
| `aggregate` | the aggregate without the dropped findings, which the `review-body-sections` hook gets |
| `incomplete` | whether a reviewer that should have run didn't |
| `stale` | whether the PR has commits the reviewers didn't read, or its head is unknown |

Messages for the log go to stderr. After filing `issues`, call it again with `filed` to get the body
that links them. The first of an issue's `labels` is conductor's own. The others come from a reviewer
that read the PR, so they are **untrusted**: apply only labels you know, as `submit-review.sh` does.
Check `body` and the issues for private names (`conductor github check-text`) before posting.

**What the step prints.** `review-stop.sh` records the review from the step's `FLOW_OUTPUT`, and an
acceptance at its gate counts only for that review and commit. The object must fit
[`review-result.schema.json`](review-result.schema.json), and `review-stop.sh` checks it with
`conductor pipeline review-result`:

| Field | Needed | Value |
|---|---|---|
| `review_id` | yes | the id of the review or comment, a whole number; null when it couldn't be looked up |
| `review_url` | no | its URL, or null |
| `event` | no | `APPROVE`, `REQUEST_CHANGES` or `COMMENT` |
| `reviewed_sha` | yes | the 40-character commit the reviewers read |
| `incomplete` | yes | `true` or `false` |
| `stale` | no | `true` or `false` |
| `overall_approved` | no | `true` or `false` |

**From 0.53.0 an override's result needs `review_id`, `reviewed_sha` and `incomplete`.** Before,
without them an approval at the review stop accepted nothing, without a word. Now `review-stop` fails and names
the script, its layer and the field:

```
submit-review.py (repo): `reviewed_sha`: expected a 40-character commit, got ""
```

A field that isn't needed is checked when it is there, and other fields are allowed. An output with
none of the seven fields, as after a dry run or without a PR, isn't checked. An older conductor
can't check, so the step warns and goes on.

### Warnings that don't block

`aggregate-reviews.sh` blocks the review on any critical or warning finding. A repo that would
rather take warnings as follow-ups than spend a review round on each can turn that off (#3722):

```toml
# .conductor/pipeline.toml
[review]
warnings_block = false   # true (the default): warnings block, as before
```

With `warnings_block = false`:

- after duplicate findings are merged, every finding of warning severity moves from
  `blocking_findings` to a new `nonblocking_warnings` list, so the review approves (or reads All
  Clear) when only warnings remain, and the iterate loops, which follow `has_blocking_findings`,
  stop;
- `submit-review.sh` lists them in a "Warnings (not blocking)" section and carries them in the
  review data payload; unless `FILE_OFF_DIFF` is `false`, each is also filed as a follow-up issue
  labelled `conductor-review-warning` (plus its reviewer's labels), titled from the message's first
  sentence and deduplicated like off-diff findings, on the `(file:line)` title suffix, so a warning
  whose line moves between rounds can be filed again; with `FILE_OFF_DIFF=false` they are listed
  only;
- `check-pr-ready.sh` accepts the review like any All Clear review.

What still blocks: every critical finding, a merged group with a critical member, and the
aggregator's own findings for a reviewer whose output couldn't be read or that didn't approve but
listed no finding. A warning that several reviewers raise stays one warning, and doesn't block.

The value must be a bare TOML bool. The scripts take `REVIEW_WARNINGS_BLOCK` from the environment
first, then the worktree's `pipeline.toml`, then the repo's; any other value is a warning on
stderr and keeps warnings blocking, and `pipeline drift` and `workflow validate` refuse it. The
setting needs base 0.27.4 or later and the binary from the same release: older binaries refuse the
unknown `[review]` key.

### Re-review after a conflict

When `verify-and-merge` (its first part, `prepare-merge`) finds that the PR conflicts with its
base, an agent resolves the conflict, the merge is pushed and the PR is reviewed again
(`resolve-base-conflict.wf`). A repo picks what that review covers (#4211):

```toml
# .conductor/pipeline.toml
[review]
rereview_after_conflict = "full"   # "resolution" (the default): only what changed since the last review
```

- **`resolution`** (the default) reviews the commits since the last conductor review (or, without
  one in the head's history, the PR head before the merge), limited to the PR's files: the files
  the PR changes now, the files it changed at that review (so a change the resolution dropped by
  taking the base's side is still reviewed) and any file a merge since then changed by hand
  (different from every parent). Only the ones that changed since that review are kept. So the
  review sees the resolved conflicts and the PR files the base also changed; a PR file the base
  didn't touch shows no change and isn't reopened, and files only the base changed are left out.
  When the files can't be listed (no usable commit, no base ref, a git error) or none is left, it
  falls back to the full review. review-pr's `resolve-scope` step (`review-scope.sh`, scope
  `resolution`) works this out and passes the list on as `scope_paths`: the detect steps, the
  reviewer prompt (`review-diff-scope.md`), `submit-review.sh` (its **Scope:** line reads "the
  base merge and its resolution since `abc1234` (N PR files)", and its review data records the
  `paths`) and `hook-reviewers` honour it.
- **`full`** reviews the whole PR, the resolution and everything the base brought in, as before
  0.40.0. The re-review after a sign-off reply (#4141) is always full.

Either way the reviewers also get `push-base-merge`'s `outside_conflicts`: the files the resolution
changed outside the conflicts git reported, which they check change by change. A resolution that
loses more than 20 such lines in one file, or deletes a file outside a conflict, is refused before
the review (#4407). A file the branch added that the resolution renames within its folder, a
renumbered migration, is not a deletion: it is listed as `<old> (renamed to <new>)` and refused
only when more than 20 lines are lost between the two (#4539).

**One fix round.** When that review has a blocking finding, `prepare-merge` calls `iterate-pr` once
(`skip_start_hook = "true"`), as after any other new review
([The way back to a clean review](../docs/workflow/verify-and-merge.md#the-way-back-to-a-clean-review),
#4655). It reuses the review just posted, fixes the findings and reviews the fix; its re-reviews keep
the file limit through `review-scope.sh`'s `review_paths`. The run then waits for the checks and
rechecks. An All Clear review on the new head goes on to merge, and so does one whose findings a
person accepted at iterate-pr's review stop. A finding still open stops the run. Findings accepted
before the conflict hold while the resolution leaves their files alone; a sign-off given before it
doesn't cover the resolution.

The scripts take `REVIEW_REREVIEW_AFTER_CONFLICT` from the environment first, then the worktree's
`pipeline.toml`, then the repo's. Any other value fails `check-pr-ready` with an error naming
`[review] rereview_after_conflict`, and `pipeline drift` and `workflow validate` refuse it. The
setting needs base 0.40.0 or later and the binary from the same release: older binaries refuse the
unknown `[review]` key. A repo that overrides `review-scope.sh` must take the new `resolution`
scope (and emit `scope_paths`), or set `rereview_after_conflict = "full"`: an override that doesn't
know the scope fails the review step. An override that leaves `scope_paths` out reviews the
incremental diff without a limit, which includes the base's changes.

### Removed and flipped tests

A PR can delete a test, or rewrite it to assert the opposite, while every reviewer checks it
against the ticket that asked for the change (runkon#274 turned `resume_re_runs_…` tests into
`resume_refuses_…` and reversed runkon#256's rule). review-pr's `detect-removed-tests` step lists
those tests without a model call, and a person must sign off on each one (#3986).

**What is listed.** `conductor pipeline removed-tests` compares the test names in each changed
file at the merge base with the base branch and at HEAD, always over the whole PR diff (an
incremental review still sees a removal from an earlier commit). It recognises Rust (a `fn` under
`#[test]`, `#[tokio::test]`, `#[sqlx::test]`, `#[rstest]`, `#[test_case]`, `#[wasm_bindgen_test]`
or any attribute ending in `test`, and `fn test_*` in a file under `tests/`; a plain helper there
doesn't count), Swift (`func test…` and `@Test func …`), JS/TS (`it(`, `test(` and their `.only`
and `.skip` forms with a literal string name) and the repo's
[`[[test_pattern]]`](#more-test-declarations-for-the-removed-tests-check-test_pattern) entries.
Names are compared per file, a renamed file by its old path, so editing a test's body or adding
tests lists nothing. Then:

- **Moved:** a name gone from one file that appears in another. Listed, never blocks.
- **Renamed:** a gone name paired with a new name in the same file whose words mostly match
  (stemmed-word Jaccard similarity of 0.4 or more, best pairs first). Listed, never blocks.
- **Flipped:** a renamed pair whose names suggest the opposite expectation: one side has a word
  and the other its opposite (`re_runs`/`retries` and `refuses`, `accepts`/`rejects`,
  `allows`/`denies`/`blocks`/`forbids`, `ok`/`err`, `succeeds`/`passes` and `fails`,
  `enables`/`disables`, `includes`/`excludes`, `keeps`/`drops`/`removes`, `shows`/`hides`,
  `valid`/`invalid`, `true`/`false`, `some`/`none`), or only one side has a negation (`not`,
  `never`, `no`, `doesn't`, `cannot`, `without`, …).
- **Removed:** a gone name with no move and no rename.

The detection reads names only. A flip whose names share none of those words reads as a
non-blocking rename (the Test Coverage reviewer's weakened-test rule still applies), and a rename
to a very different name reads as removed, which a person then clears.

**Where the list goes.** The step keeps a `## Removed or changed tests` section in the PR body,
listing each test with its file and old and new name (`pr-body --section removed-tests`, placed
before `## Risks and open questions`), and takes it out when the list is empty. It doesn't touch
the body in a dry run. It also passes the list to the Test Coverage reviewer as
`{{removed_tests}}`, with the ticket number.

**Who judges a citation.** For each removed or flipped test, `review-test-coverage` looks in the PR
description (not the generated section) and the ticket for a cited decision: an issue or commit
that exists and decided the behaviour goes. It checks the citation with `gh issue view`,
`git show` or `gh api …/commits/<sha>`; one it can't read doesn't count. The ticket being
implemented counts on its own only when it says the behaviour is reversed and cites where it came
from. No fixed format is required. Each test without a citation is a `critical` finding with
`sign_off: true`.

**Who clears it: a person only.** A sign-off finding is critical, so only a person's reply
answers it, and it is never a plan decision. It counts only from Test Coverage and never merges
with another finding. With one open, `submit-review.sh` adds a "Needs a person's sign-off" section,
and posts the review as a COMMENT when nothing else blocks (other blocking findings still request
changes). A
person clears it by citing the decision in the PR description and re-running review-pr (the
reviewer judges the whole list again every round, and a previous-round sign-off finding it
doesn't raise again is set aside, but only in a round where the step made a complete list), by
replying on the PR naming the test file, at iterate-pr's
review gate, or in a queued merge at the merge's own gate (#4301). `review-stop.sh` stops iterate-pr there with reason `sign_off` (joined with `+` to
`repeat` or `cap`) once every blocking finding is a sign-off one: approving accepts the removal,
and rejecting with feedback such as "restore `X`" sends the developer back. The triage,
address-reviews, implement, implement-ticket and plan briefs forbid the agents to add or invent a
citation; they may only restore a test that was deleted or flipped by mistake.

**An acceptance holds for the rest of the PR (#4312).** A person decides once per test, not once
per commit. The acceptance is recorded for each test (file, name, removed or flipped, and a flipped
test's new name) with who gave it, when, how and at which commit, and later reviews don't ask
again:

- **At a gate** (iterate-pr's review stop, its [pushback gate](#pushback-gate), or `prepare-merge`'s
  merge gate, #4381), approving accepts the tests that the sign-off findings the gate showed are
  about. The gate's other findings are accepted too, and hold while the files they are about stay the
  same ([below](#other-accepted-findings)). A rejection accepts nothing, and
  neither does approving a merge gate that asked about something else, such as a pipeline sign-off.
- **With a reply** that `review-reply-check` judges to answer a sign-off finding, by a person with
  write access, naming the test file: it accepts every test of that file that was listed at the last
  review's commit. A test removed after that review isn't covered, whatever the reply says, and a
  reply to an ordinary finding accepts nothing.

It ends when the test is restored: `conductor pipeline accepted-tests` checks the PR's commits in
git, so a test that is restored and removed again needs a new decision, even with no review in
between. So does a removed test that comes back flipped, and a second test of the same name in the
same file. A merge of the base, new commits elsewhere and a rebase keep it. When git can't answer, or
more than 200 commits would have to be checked, the test is asked about again.

review-pr's `accepted-tests` step, right before the aggregator, makes the list. The aggregator moves
a sign-off finding whose tests are all accepted, a new one or one of the previous round, to
`accepted_sign_offs`; the review shows it under "Accepted by a person" and it doesn't block. A
finding that matches no listed test, or one that isn't accepted, blocks as before. The PR body's
section names who accepted each test, how (`merge gate`, say) and at which commit, and the Test
Coverage reviewer gets the accepted tests under a heading of their own.

The proof is in conductor's database: the row of the script step that recorded the acceptance (the
gate's `record-review-acceptance`, `record-pushback-acceptance` or, for the merge gate,
`record-approval`, or `accepted-tests` for a reply), never a comment or the PR body, which only show
it. So it is known on the machine that ran the review; on another one, or after the runs are
deleted, the tests are asked about again. A later rejection at the same commit voids a gate's
acceptance. It needs conductor 0.44.0 or later, and 0.45.0 or later for the merge gate; with an
older one every review asks again. A repo with its own `review-pr` adds the `accepted-tests` step
under that name and passes `WORKFLOW_RUN_ID` to it, to `detect-removed-tests` and to `review-scope`.

**In the milestone queue** the merge asks. When the review of the head is blocked only by sign-off
findings that each name a file, `check-pr-ready` lets it pass and `prepare-merge`'s `human_review`
gate lists them, with any earlier acceptance of the same test (#4301,
[verify-and-merge](../docs/workflow/verify-and-merge.md#removed-or-flipped-tests-at-the-gate)).
Approving accepts the findings for that head and the tests for the rest of the PR, as above, and
posts both on the PR; rejecting with a note such as "restore `X`" fails the item, and
`conductor queue retry <ticket> --fix-from-note` makes the change. It needs `prepare-merge` 1.5.0 with
`ask_sign_off`, which the queue passes. A merge run by hand without it refuses.

For a PR in the milestone queue, a reply naming each test file followed by a retry of the merge
(`conductor queue retry <ticket>`, action `merge_again`) makes verify-and-merge's `check-pr-ready`
start a full review-pr, and the merge goes on once that review is All Clear (#4141,
[verify-and-merge](../docs/workflow/verify-and-merge.md#a-sign-off-finding-a-person-answered)). A
reply from a bot or an agent (a `[Pushback on`/`[Clarify on` comment, or one conductor posted with
its `<!-- conductor-` marker) doesn't count, and neither does one naming another file.

**Limits.** The reviewer runs only when `detect-file-types` finds code changes. A repo whose test
files don't count as code (Swift without `code_extensions = ["swift"]`, say) gets the PR body
section but no judgement. The step never fails the review: with a conductor older than 0.34.0, or
a git error, the reviewer is told no list could be made and applies its weakened-test rule by
hand.

#### Other accepted findings

A finding that isn't about a removed or flipped test, accepted at one of those gates, holds for later
commits while its file, and every file its text names, stay the same (#4520, conductor 0.53.0 or
later). The `accepted-tests` step lists the ones that hold in `accepted_findings`. The aggregator
sets a finding of the previous round, or a new one with the same reviewer, file, line, severity and
message, aside in its own `accepted_findings`: the review shows it under "Accepted by a person" and
it doesn't block, whatever the reviewer's ruling says. The posted review carries the list, so the
next round judges the finding again once its file changed. A finding without a file is accepted at
its commit only. Full rule and the merge gate's part:
[Accepted findings](../docs/workflow/verify-and-merge.md#accepted-findings).

A repo with its own `review-pr` needs no change beyond the `accepted-tests` step. One with its own
`merge-gate.sh` should take `lib-gate-findings.sh` and the new version, or its prompt shows such a
finding as a removed test.

### The self-review notice in an overriding `submit-review.sh`

A PR that changes the review pipeline (`lib-review-pipeline.sh`'s list: every file that can change
which reviewers run, what they are told or the verdict, including `pipeline.toml`, the scripts that
pick the reviewers and the diff they read (`select-reviewers`, `review-scope`, the `detect-*`
scripts and `lib-verify-config.sh`), the scripts that fill their prompts (`fetch-previous-round`,
`fetch-plan-decisions`), the shared review prompts (`review-diff-scope.md`, `off-diff-findings.md`,
`repo-context.md`) and a repo's `hook-before-review.wf` and `hook-reviewers.wf`; the header of
`lib-review-pipeline.sh` gives the full list, the files that stay off it and why, and
`tests/test-review-pipeline-files.sh` fails when review-pr starts using a file that is on neither,
#4082; a listed script counts under any one ending,
so a repo's `submit-review.py` counts like `submit-review.sh`, #4127; a `verify.toml` change counts
only when its `[review]` table changed, [below](#repo-configuration-conductorverifytoml)) was reviewed by its own changes, so its review carries a warning, plus the
pin-change section on a pin bump ([below](#moving-to-a-new-base-version)), and must not
approve. review-pr's `pipeline-notice` step (`review-notice.sh`, with the logic in
`lib-review-notice.sh`) computes both early in the run and passes them to `submit-review` as
two env vars (#3641):

- `REVIEW_NOTICE`: markdown starting with a `> [!WARNING]` block, or empty;
- `REVIEW_NOTICE_WITHHOLD`: `"true"` when the review must not approve (the pipeline changed, or
  the check couldn't run), else `"false"`.

A repo's own `submit-review.sh` (posting a comment, say) keeps the notice by appending
`REVIEW_NOTICE` to its body and posting a comment instead of an approval while
`REVIEW_NOTICE_WITHHOLD` is `"true"`, or by passing both as `pipeline_notice` to
[`review-body`](#building-the-review-conductor-pipeline-review-body), which does the two. Keep the notice's
wording: `check-pr-ready.sh` matches it in a posted review. The base `submit-review.sh` computes
both itself when the flag isn't `"true"` or `"false"`, for a repo that overrides `review-pr.wf`
without passing them.

### Review body sections

`conductor pipeline review-body`, which the base `submit-review.sh` calls, writes these sections
into the review body (#3665, #4729), so a repo doesn't need its own copy for them.
`lib-review-sections.sh` has some of them in bash, only for an older override that loads it. Three can be switched off in `[review]`; each defaults to
`true`, and a value other than `true` or `false` is a warning that keeps the default:

```toml
# .conductor/pipeline.toml
[review]
skipped_reviewers = true   # the "Skipped reviewers" section and the partial / Incomplete heading
since_last_review = true   # how each blocking finding of the previous round ended
coverage          = true   # the **Scope:** line
```

- **Skipped reviewers.** `submit-review.sh` runs `detect-file-types.sh` and
  `detect-workflow-changes.sh` again and compares their markers with the reviewers that
  reported. Architecture and DRY Abstraction always run. Security (`has_security_changes`),
  Performance, Error Handling and Test Coverage (`has_code_changes`) are conditional. A
  conditional reviewer the diff didn't need makes the heading
  `All Clear (partial: N of 6 reviewers skipped)`, and the section names each one and the
  detector's reason. One that should have run and didn't, including Workflow Semantics on a
  workflow change, or one whose condition couldn't be checked because a detector failed, makes
  the review **Incomplete**. An Incomplete review never posts an approval, its data payload has
  `incomplete: true`, and `check-pr-ready.sh` refuses it. Re-run review-pr to replace it.
  Reviewers a repo's hooks add aren't on the roster. A repo whose own detectors emit other
  markers turns this off.
- **Scope.** `**Scope:** the full PR (N files)`, or
  ``**Scope:** N commits since the last review (`abc1234`, M files)`` for an incremental round.
- **Since the last review.** One line for each blocking finding of the previous round
  (fetch-previous-round's `previous_blocking`, which review-pr passes to `submit-review` in
  `PRIOR_CONTEXTS`). Each line says **Still open**, **Answered** (the aggregator's
  `answered_findings`, under its trusted-author rules), **Decided at the plan gate**
  (`decided_findings`), **Accepted by a person** (`accepted_findings`,
  [above](#other-accepted-findings)), **Possibly fixed, not re-raised** (`unverified_findings`, see below),
  **Fixed** in another file (`fixed_elsewhere_findings`, see below) or in the commit that
  changed the finding's line (`git blame --reverse`), or
  **Resolved**, with the reviewer's reason when it ruled so (`resolved_findings`, see below).
  Without a previous round, the section is left out.
- <a id="rulings"></a>**The reviewer's ruling (#4689).** The reviewer that raised a blocking
  finding decides in the next round whether it is resolved. It gets the finding under *Previous
  review round* and returns one entry for it in the optional `previous` list of its
  `review-findings` output: `file` and `line` copied exactly, `status` (`resolved` or `open`) and
  `reason`. The aggregator decides each finding of the previous round in this order:
  1. The reviewer raised it again in `findings`: that finding blocks, once.
  2. It ruled `resolved`: the finding is settled and listed in `resolved_findings`. This needs a
     change since the review that raised it, in the cited file or another one. A Security or
     `critical` finding also needs reply-check's `fixed`. Otherwise the ruling doesn't count and
     rule 4 applies, where a person's reply can still answer the finding.
  3. It ruled `open`: the finding blocks with the reviewer's reason ("the reviewer says it is still
     there"), whatever reply-check says. A trusted reply on the PR can still answer it.
  4. There is no ruling, because the reviewer gave none, didn't run, was carried by a
     disputed-only re-review or its output is unreadable: `review-reply-check` decides, as
     described under the next point.

  A finding that several reviewers raised (`also_raised_by`) stays open when any of them rules
  `open`. A ruling never settles a removed or flipped test that needs a sign-off, and an `open` one
  keeps it. What a person answers when rejecting the review gate is shown next to the previous
  findings in the next round of the same `iterate-pr` run, to the reviewers and to reply-check
  (`gate_feedback`), so an agreed end state isn't called open again. It is guidance and settles
  nothing by itself.
- **Possibly fixed, not re-raised.** This and the next paragraphs apply only without a
  [ruling](#rulings). A blocking finding of the previous round that no
  reviewer raises again is carried over as blocking unless `review-reply-check` says it was
  fixed or a reply answered it. When the fix is out of its sight (the cited file's diff was cut
  off, or the code moved into another file), reply-check says `unverified` instead (#3749). The
  aggregator then lists the finding here, "may be fixed in <sha>; not re-raised", without
  blocking, when the file changed since the review that raised it, the reviewer that raised it
  ran again this round with readable output (not carried by a disputed-only re-review) and didn't
  raise it, not even as an off-diff finding, and it is neither a Security nor a `critical` finding. Otherwise it keeps blocking, worded "not
  confirmed fixed" instead of "neither fixed nor answered". It isn't carried into the next
  round.

  The right fix can also be in another file while the cited one doesn't change, such as a new
  test file for a missing-test finding (#3783). Reply-check may then say `fixed`, or
  `unverified` when the fix is plausibly there but cut off. The aggregator accepts either only
  under the same conditions, with git showing that other files changed since the review that raised
  the finding (`other_files_changed`). A `fixed` one is output in `fixed_elsewhere_findings` and listed as
  **Fixed** "in another file" under **Since the last review**; an `unverified` one is listed
  here. Otherwise the finding keeps blocking. When git can't compare the cited file
  (`file_changed: null`), neither ever counts.

  Reply-check can also say `open` when the fix is merely outside the evidence it got (#3866).
  So when it says `open` because it sees the problem, it copies the line that shows it into
  `quote` (and the file into `quote_file` when it isn't the cited one), and the aggregator
  looks for that line in the file at HEAD. An `open` finding whose evidence was incomplete
  (`evidence_complete: false`) and that has no quote found at HEAD is treated as `unverified`,
  under the conditions above, and listed here with a reason that says so. A quote found at HEAD
  keeps it blocking, as do complete evidence and a file git can't read.

  To give reply-check the evidence, `fetch-previous-round.sh` sends each changed
  finding's file diff (up to 16 KB), `diff_truncated`, the last commit that touched the file, a
  `git diff --stat` of the PR's other changed files and their diffs (test files first for a Test
  Coverage finding, added files first otherwise), all within a 60 KB total budget. A finding
  whose cited file didn't change gets the last two when other files changed. Each related file's
  diff is shown once per base commit: a later finding refers to the finding that showed it. Each
  finding also says what was left out: `related_diff_truncated`, `files_not_shown` (capped at 20
  names) and `evidence_complete`. Reply-check runs when there are replies or any file changed
  since a previous finding was raised.
- **Notes on code this PR added.** This one is always on. An incremental round sees only the
  new commits, so a reviewer can report code that an earlier commit of the same PR added as
  off-diff. Such a finding is listed as a note instead of being filed as an issue. One on the
  same file as a blocking finding, at its line or from its reviewer, is dropped as a duplicate.

#### Adding a repo's own sections: `review-body-sections.sh`

For a section only the repo can produce, such as the result of its own `hook-before-review`
check, add `.conductor/scripts/review-body-sections.sh` to the repo. The base ships none.
`submit-review.sh` finds it through `lib_path`, runs it with `bash` in the worktree, and puts
its stdout in the body after the skipped-reviewers section and the self-review notice, before
the findings. The hook gets these env vars:

| Variable | Value |
|---|---|
| `PR_NUMBER`, `BASE_BRANCH` | the PR and its base branch |
| `SCOPE`, `SINCE` | the scope this round ran with (`full` / `incremental`) |
| `REVIEWED_SHA` | the commit the review covers: the one the reviewers read (#3860) |
| `OVERALL_APPROVED` | `true` or `false` |
| `DELIVERY` | `review` or `comment` |
| `REVIEW_DATA_FILE` | a file holding the final aggregate JSON (blocking, answered, decided and off-diff findings) |

`<!--` is defused to `&lt;!--` in the whole visible body, the hook's output included, so neither a
hook nor text from an agent or a PR reply can plant a conductor marker (#3787). Output past 20000
characters is cut. A non-zero exit is a warning on stderr: the review goes out without the
hook's sections. So are two files for the hook (`review-body-sections.sh` and `.py`): neither
runs, and the warning names both. For example, the base-merge section a downstream iOS repo
writes from its `hook-before-review` result:

```bash
#!/usr/bin/env bash
# .conductor/scripts/review-body-sections.sh
f="$(git rev-parse --git-dir)/conductor-review-base-merge.json"
[ -r "$f" ] && [ "$(jq -r .head "$f")" = "$(git rev-parse HEAD)" ] || {
  printf '### Base branch\n**Not checked:** no result from the base-branch check for this commit.\n'
  exit 0
}
case "$(jq -r .status "$f")" in
  clean) ;;
  behind) printf '### Base branch\n**Warning:** %s\n' "$(jq -r .summary "$f")" ;;
  *) printf '### Base branch\n%s\n' "$(jq -r .summary "$f")" ;;
esac
```

A change to a repo's `review-body-sections.sh` (or the same hook in another language, such as
`review-body-sections.py`, which `submit-review.sh` finds by its name without the ending)
counts as a review-pipeline change (`lib-review-pipeline.sh`), like a change to
`submit-review.sh`. A change that needs a person's approval this way also does at merge
(`check-pr-ready.sh`), whatever the script's ending. So does a change to a repo's
`hook-reviewers.wf` ([Hooks](#hooks)), which adds reviewers and sets when they run, and to its
`hook-before-review.wf`, whose `review-*` steps join the verdict (#4082).

## Hooks

The base workflows have named extension points, so a repo changes what happens at one place
without owning a copy of the whole workflow. A hook is an ordinary workflow called with
`call workflow <hook> { optional = true }`: when neither the repo nor the pinned base has the
file, the step is recorded `skipped`; when one does, it runs with inputs, gates, resume,
validation and smokes like any child workflow. The base ships no hook. `conductor workflow
validate` lists an unfilled hook as info.

| Hook | Where it runs | Inputs |
|---|---|---|
| `hook-before-push` | `ticket-to-pr`, `iterate-pr` and `quick-fix-pr`'s first push, after `verify` and `fmt-fix`, just before the push; `iterate-pr` also calls it after the `lint-fix` that follows a rebase that pulled commits, when that left commits unpushed, through `push-after-lint-fix`, before its `push-lint-fix` step (#4170); and `verify-at-approval` before it pushes a device fix (#4117), with the values its caller's `hook-context-device` step (iterate-pr, quick-fix-pr) computed, or none in prepare-merge | the [caller values](#caller-values) (host variables such as `{{feature_base_branch}}` are available too) |
| `hook-before-push-review` | `quick-fix-pr`'s second push (the review-fix block); its own name because two same-named calls in one workflow collide | the [caller values](#caller-values) |
| `hook-after-rebase` | `rebase-worktree`, when the branch took in new base commits: after `sync-with-base` (and `resolve-conflicts`), just before the `push`. A failing hook fails `rebase-worktree` before the push (#4547) | none: no caller values, only the host variables such as `{{feature_base_branch}}` |
| `hook-after-pr` | end of `ticket-to-pr`, after `iterate-pr` (and the merge, with `auto_merge`) | the [caller values](#caller-values) |
| `hook-after-pr-opened` | `ticket-to-pr` and `quick-fix-pr`, right after `push-and-pr` opens the PR and before the first review | the [caller values](#caller-values), including `pr_number`, `pr_url` and `pr_created` |
| `hook-after-iterate` | end of `iterate-pr`, after the review loop settles; end of `quick-fix-pr`'s review handling | the [caller values](#caller-values) |
| `hook-at-start` | `ticket-to-pr`, once, after `qualify-ticket` and before `plan`; the start of a hand-run `iterate-pr`, before the review loop (not in an `iterate-pr` that `ticket-to-pr` or `verify-and-merge` calls). Called with `on_fail = continue` | the [caller values](#caller-values), plus `ticket_id`, `ticket_source_type`, `ticket_source_id`, `base_branch`, `caller` (`ticket-to-pr` or `iterate-pr`) and the run's inputs (`qualify` and `auto_merge`; `force_review`, `plan_decisions` and `max_review_rounds`) |
| `hook-before-review` | `review-pr`, after the setup and detect steps and just before the base reviewers | `base_branch`, `scope`, `since`, `scope_paths` |
| `hook-reviewers` | `review-pr`, after the base reviewers and before `fetch-pr-replies`; skipped in a disputed-only re-review that selects none of its reviewers | `base_branch`, `scope`, `since`, `scope_paths`, `previous_round`, `user_decisions`, `only_reviewers` |
| `hook-release-check`, `hook-release-test`, `hook-release-version`, `hook-release-ci`, `hook-release-after-merge` | `release`: see [Release workflow](#release-workflow) | the release values |

To replace a whole stage instead of adding steps around it, see [Replaceable workflows](#replaceable-workflows). To fill a hook, add `.conductor/workflows/<hook>.wf` to the repo. A child sees only the inputs it
is passed and the host variables, so `hook-reviewers` declares all seven inputs (and `hook-before-review` its four) with
`default = ""`. `scope_paths` (0.40.0, a JSON array of the files an incremental review is limited to, see
[Re-review after a conflict](#re-review-after-a-conflict)) goes to the detect scripts as `SCOPE_PATHS`; a hook that
doesn't declare it still runs, and its reviewers then see the incremental diff without the limit. conductor-ai itself fills `hook-before-push` (its schema diagram), `hook-before-push-review` (which calls it), `hook-after-rebase` (the schema diagram again, after a base taken in) and
`hook-reviewers` (the base's DB Migrations reviewer, declared in `[[review.reviewers]]` and given conductor-ai's `### Database migrations` rules with `with = ["repo-context"]`, and Doc Accuracy with its detect script);
those files are in `base.toml`'s `exclude`, so conductor-ai's `ticket-to-pr`, `iterate-pr`, `quick-fix-pr` and `review-pr` are
the base's, unmodified. `test-pipeline-base.sh` fails if any base workflow refers to a file the base lacks outside
an optional hook call, so a repo with only `pipeline.toml` can run them all.
A change to a repo's `hook-before-review.wf` or `hook-reviewers.wf` is a review-pipeline change: the review of
that PR is posted as a comment, not an approval, and a person signs off
([self-review notice](#the-self-review-notice-in-an-overriding-submit-reviewsh), #4082).

**`hook-after-pr-opened` vs `hook-after-pr`.** `hook-after-pr-opened` runs as soon as the PR
exists, before any review, in `ticket-to-pr` and `quick-fix-pr` (post the PR link to a tracker,
screenshots). `hook-after-pr` runs at the end of `ticket-to-pr` only, after `iterate-pr` and any
auto-merge, possibly hours later; `quick-fix-pr` has no `hook-after-pr`.
`pr_created` lets a `hook-after-pr-opened` act only on a new PR, for example to stamp the PR body
once: it is `true` when this run's `push-and-pr` created the PR and `false` when the PR was
already open (a resumed run that re-runs `push-and-pr` after the PR exists reports `false`). In a
workflow override, `push-and-pr`'s `pr_created` marker gives the same answer to
`if push-and-pr.pr_created`.

**`hook-after-iterate`** runs every time `iterate-pr` runs, including a hand-run `iterate-pr` and
the second `iterate-pr` in `ticket-to-pr`'s `auto_merge` path, so it can run twice in one
`ticket-to-pr` run: make a hook that must run once idempotent. Anything it commits it must push
itself, and that commit is not reviewed. In `quick-fix-pr` it is not reached when the run fails or
a gate is rejected.

**`hook-at-start`** (#3879) is for telling a tracker the work has started: moving the ticket to
In Progress, or assigning it. It runs once per run, before `ticket-to-pr`'s plan (after
`qualify-ticket`, so a ticket `qualify` refuses isn't moved), and at the start of a hand-run
`iterate-pr`, for example a ticket back from QA. An `iterate-pr` that `ticket-to-pr` or
`verify-and-merge` calls passes `skip_start_hook = "true"` and doesn't run it, so `ticket-to-pr`
never runs it twice and a merge never sends a ticket back to In Progress. A repo with its own
`verify-and-merge.wf`, or its own workflow that calls `iterate-pr`, should pass
`skip_start_hook = "true"` there too where the call isn't a restart.

- Values a run doesn't have (no linked ticket, no PR yet) arrive as `""`, never as a literal
  placeholder. `ticket_source_type` and `ticket_source_id` name the ticket in its tracker
  (`github` and the issue number, for example); `base_branch` is the PR's base.
- The call is `on_fail = continue`: a failing hook is recorded `failed` and the run goes on, so
  tracker hygiene never blocks the work. To block the run instead, end the hook with a script
  that writes `FLOW_STOP: <reason>` as its last stderr line and exits non-zero: the run stops,
  and the milestone queue parks the item with the reason.
- A completed hook isn't run again on resume. A failed or skipped one is tried again when the run
  is resumed, so make the hook idempotent.
- It also runs on a run whose plan then finds the ticket already fixed.

**Reviewers.** `aggregate-reviews.sh` finds reviewers by name: every step named `review-*`
except `review-reply-check` and `review-aggregator`, plus `validate-workflows`. A reviewer a
hook adds is named `review-<something>`, emits the `review-findings` schema and runs inside
`hook-reviewers`' own `parallel`; its output reaches the aggregator through the parent's
`prior_contexts`. Unreadable reviewer output still blocks, so a malformed hook reviewer fails
the review closed instead of being dropped. A reviewer the aggregator's table doesn't list gets
a name derived from its step name (`review-db-migrations` is "DB Migrations", words of two
letters or fewer upper-cased) and the `enhancement` label for its off-diff findings. The schema's
`previous` list is optional: a hook reviewer that sends none works as before, with
`review-reply-check` deciding about its earlier findings ([rulings](#rulings)). Never
name a step that isn't a reviewer `review-*` in `review-pr` or a reviewer hook. For a reviewer
that should run when certain files change, declare its paths
([below](#reviewers-triggered-by-paths-reviewreviewers)) instead of writing a detect script.

**Where the aggregate is decided (#3707).** `aggregate-reviews.sh` is a wrapper: it reads
`[review] warnings_block`, runs `conductor pipeline review-state --warnings-block <bool> --format
json` (conductor-core's `pipeline::review_state`, which reads `PRIOR_CONTEXTS` from the
environment, or [`PRIOR_CONTEXTS_FILE`](#large-step-values-prior_contexts_file), or `--input FILE|-`) and passes its one line of JSON through as the step's
FLOW_OUTPUT, with the same fields and exit status as before. The command exits 1 with a
fail-closed aggregate when the prior contexts aren't a JSON array or hold no reviewer output. It
needs conductor 0.29.0 or later: with an older one (or none) the script fails the review closed,
naming `./install-cli.sh`. The reviewer table lives in `lib-reviewers.sh` and in that module; a
Rust test keeps them equal. A repo can still override `aggregate-reviews.sh`, as long as it emits
the same fields.

**Where the commit message and PR body are built (#3708).** The text the pipeline writes onto
GitHub is built in conductor-core, and the scripts keep every `gh` call:

- `pr-body.sh` (ticket-to-pr, iterate-pr and quick-fix-pr's PR description) runs `conductor
  pipeline pr-body` (`pipeline::pr_body`), which reads `PRIOR_CONTEXTS` (or
  [`PRIOR_CONTEXTS_FILE`](#large-step-values-prior_contexts_file)), `PLAN_GATE_FEEDBACK` and
  `PR_BODY_SECTION` from the environment, with the same output and exit status as before. With an
  older conductor it exits 1 with one line on stderr, so `push-and-pr.sh` falls back to `--fill`.
- `pr-body.sh` builds the `## Proof of the criteria` section itself, with `lib-criteria-proof.sh`
  (shell and jq), so it doesn't depend on the installed conductor, and `update-pr-smokes.sh` puts an
  updated one in the body the same way ([The proof of each
  criterion](#the-proof-of-each-criterion)).
- `pr-body.sh` builds the `## Measurements` section the same way, with `lib-measurements.sh`, and
  puts it above `## Proof of the criteria` ([Measurements a criterion asks
  for](#measurements-a-criterion-asks-for)).
- `update-pr-smokes.sh` renders the `## Smokes` and `## Verification` sections through
  `pr-body.sh` (so an override of it still decides the text) and splices them into the PR body
  with `conductor pipeline pr-body --section smokes|verification --replace-in <body file>
  --section-file <section file>`, in one `gh pr edit`; every other line of the body is kept. A
  failure warns and leaves the PR alone, as before; a failed verification splice (a conductor
  older than 0.34.1) still lets the smokes through. See [The verified
  SHA](#skipping-a-repeated-suite-at-merge-the-verified-sha).
- `pr-body.sh` also adds the `## Workflow diagrams` section for the whole body when
  `PR_BODY_BASE` is set (`push-and-pr.sh` sets it to `origin/<base>`): `workflow-diagrams.sh`
  draws the workflows and templates the PR changes with `conductor workflow diagram`, and
  `pr-body.sh` splices its output in before `## Risks and open questions`. See [Workflow diagrams
  in the PR](#workflow-diagrams-in-the-pr-pr_body-workflow_diagrams).
- `squash-merge.sh` (verify-and-merge) reads the PR, then gets the subject and body from
  `conductor pipeline commit-message --pr-json <file> --pr-number N --issues "…"`
  (`pipeline::commit_message`) as one line of JSON. When the command can't build it (an older
  conductor), nothing is merged.

The Rust tests replay the old scripts' recorded outputs byte for byte, including one quirk kept
for the same output: a multi-paragraph Summary loses its blank lines in the squash commit.

**The merge check (#4730, #4126).** `check-pr-ready.sh` gets its facts from `conductor pipeline
pr-facts --input <file>` (`pipeline::pr_facts`), lets `pr-ready-rules` decide on them, and holds the
decision against the floor with `conductor pipeline pr-ready-check` (`pipeline::pr_ready`). See [The
merge check's rules](#the-merge-checks-rules).

**How scripts call `conductor pipeline`.** Script calls to the `verify-config`, `verify-plan`,
`changed`, `review-state`, `posted-reviews`, `review-scope`, `pr-facts`, `pr-ready-check`, `review-body`, `review-result`,
`hook-context`, `commit-message`, `pr-body`, `review-acceptance`, `removed-tests` and `accepted-tests` subcommands go through
`pipeline_conductor` in `lib-pipeline-conductor.sh`. It runs `VERIFY_CONFIG_CONDUCTOR`
(word-split) when that is set. Else, for a `pipeline` subcommand, it asks `CONDUCTOR_BRANCH_BUILD`
first when that is set and executable: the queue's build of the run's base branch (#4752), which
conductor sets on a run's script steps. When that binary can't be started (exit 126 or 127) or
has no such subcommand, the installed `conductor` answers, and then the
`VERIFY_CONFIG_CONDUCTOR_FALLBACK` binaries as before. With `CONDUCTOR_BRANCH_BUILD` set, one
stderr line in the step's log names the binary that answered (`pipeline-conductor: pipeline
review-body answered by /home/me/.conductor/branch-builds/conductor-ai/1a2b3c4…/conductor`). It
never runs the `conductor` key of `verify.toml`, which a PR can edit. `pipeline_conductor_unavailable` tells a caller that the
subcommand is missing (an older conductor, or none), so it can fail closed or fall back as
described above. One exception is `lib-pin-change.sh`, which runs `conductor pipeline fetch`
directly with the installed `conductor`, so `VERIFY_CONFIG_CONDUCTOR` doesn't apply to it.
`lib-branch-home.sh` is another: it asks the branch's own build for `schema-versions`, since the
question is what that build would do to the database, and only in a conductor checkout. A base
script that starts calling a new subcommand also needs `min_conductor` raised with the next
release: add the `Raise it to` line ([above](#the-oldest-conductor-a-base-runs-on-min_conductor)).

**Disputed-only re-review (#3720).** After a pushback-only cycle (triage pushed back on every
remaining finding, nothing to address), `iterate-pr` and `quick-fix-pr` re-run `review-pr` so the
aggregator sees the replies. Their `disputed-reviewers` step passes it `only_reviewers`: the step
names of every reviewer with a blocking finding in the review being disputed (with
`also_raised_by`) and every reviewer triage pushed back on or asked to clarify. `review-pr`'s
`select-reviewers` step then checks that the latest conductor review can be carried: not
dismissed, from a trusted author, readable, not Incomplete, and on HEAD (carried results count
only on the commit they reviewed; a pushback-only cycle pushes nothing). If so, only the selected
reviewers run, plus any reviewer still blocking in that review, and the aggregator adds the others
as carried approvals, so `reviewed_by` still names every reviewer and the posted review marks the
carried ones "(carried)" with a "Carried from the previous review" line. If any check fails, or
`only_reviewers` is empty, the full review runs as before. `hook-reviewers` receives the selection
as `only_reviewers` ("" for a full review) and is skipped when every selected reviewer is a base
one. A repo hook honours it by running `select-reviewers.sh` in hook mode (no `CARRY`;
`ONLY_REVIEWERS = "{{only_reviewers}}"`, `PRIOR_CONTEXTS`, and `REVIEWERS` listing its reviewer
steps as `step` or `step:detect-step.marker`) under a name other than `select-reviewers`, and
gating each call on its `run_<step>` marker, as conductor-ai's `hook-reviewers.wf` does for Doc Accuracy.
`detect-declared-reviewers.sh` honours it itself, given `ONLY_REVIEWERS`. A hook
that ignores the input still runs all its reviewers; their fresh results win over carried ones.
The reviewer table and naming rules the scripts share are in `lib-reviewers.sh`. When the re-review
still blocks, a person decides at the [pushback gate](#pushback-gate).

**Review stop (#3721).** After each cycle's review and before triage, `iterate-pr`'s
`review-stop` step (`review-stop.sh`: it reads only the run's contexts, and fails when `submit-review`'s
result [doesn't fit](#building-the-review-conductor-pipeline-review-body), #4729) stops at the
`human_approval` gate (the pushback gate keeps `human_review`, so their names and feedback stay apart) instead of starting another round in two cases. **A repeat:** a blocking
finding matches one that an earlier round's triage pushed back on, asked to clarify or addressed:
the same reviewer (its `reviewer` or `also_raised_by`), the same file, and a line within 10 of the
earlier one (or either line is 0), or any line when the aggregator carried it (`carried_from`).
Change requests don't count. **The round cap:** the `max_review_rounds` input (default `"3"`,
counting the first review; every `review-aggregator` of the run counts, reused reviews and
pushback re-reviews included, as `review_rounds` does) is reached and blocking findings remain.
Besides its markers and context, the step outputs `review_stop_reason`, `review_stop_prompt`,
`review_rounds`, `review_blocking` (blocking findings in the latest review), `review_repeated`
(how many of them are repeats) and `review_max_rounds` (the cap in effect). All are strings. The
last three are set whenever a review was read, stop or no stop (`"0"` for no findings), and are
`""` when none was (#3833). On a stop it also records what the gate is about, for the acceptance
below: `review_stop_pr`, `review_stop_head` (the reviewed commit), `review_stop_review_id`,
`review_stop_incomplete`, `review_stop_findings` (an array of every open blocking finding,
all of which the prompt lists) and `review_stop_sign_offs` (those about a removed or flipped test,
whose acceptance [holds for the rest of the PR](#removed-and-flipped-tests), #4312).
The gate prompt lists each repeated finding with the triage outcome and reason that came before
it and the rounds it appeared in, then the other open blocking findings; at the cap it lists every
open blocking finding. It also says what approving leads to. The gate has
`on_reject = continue` (#3724), so its three answers are: **approve** (with or without a note)
accepts the listed findings at the reviewed commit (#3853): triage is skipped, nothing is pushed
and the loop ends, and a note is not sent to the developer. `record-review-acceptance`
(`record-review-acceptance.sh`) posts who accepted which findings, with the note, on the PR; a
failed post fails the run, and a resume tries again. The queue and verify-and-merge then take the
acceptance for the missing All Clear, until a commit other than a plain merge of the base lands
([Accepted findings](../docs/workflow/verify-and-merge.md#accepted-findings)). The proof is the
gate's row in conductor's database, read by `conductor pipeline review-acceptance`, not the
comment. Where nothing can be accepted (an Incomplete review, or no reviewed commit), approving only
ends the loop, and the prompt says so. The pushback gate (`human_review`) accepts findings the same way ([below](#pushback-gate)). **Reject** runs another round: a
`stop-gate-rejected` step records the rejection where `needs-triage` can read it, and triage
runs, with the rejection's feedback, if any, exported as `review_gate_feedback` and treated as
authoritative for the findings it names: a finding it dismisses becomes pushback citing it, and
anything else it asks for becomes an `address` entry. The next round's review shows it next to the
previous findings too ([rulings](#rulings), #4689). The feedback adds to the review and doesn't
replace it: a finding it doesn't name is triaged as usual. A `triage-coverage` step
(`triage-coverage.sh`, pure, #3737) after every `triage-reviews` checks that each blocking finding
of the round has a finding entry (the same file and reviewer, or one of its `also_raised_by`, and
a line within 10), runs triage once more with the missing ones listed (`triage_missing`), and
fails the run if some are still unclassified; resume it with `--from-step triage-reviews`. Then
the round goes on as usual; a later round past the cap or
with a repeat stops at the gate again. **Cancel** the run to stop it.
The do-while's `max_iterations = 10` stays only as a backstop. A findings set that changes every
round and resolves within the cap never stops. Each `iterate-pr` call counts its own rounds, so
`ticket-to-pr`'s second call on the `auto_merge` path starts again at 1.

<a id="pushback-gate"></a>
**Pushback gate (#3865).** When the re-review after a pushback-only cycle still blocks, `iterate-pr`
stops at its `human_review` gate. `pushback-disputed` (`pushback-disputed.sh`) first records the
same `review_stop_pr`, `review_stop_head`, `review_stop_review_id`, `review_stop_incomplete`,
`review_stop_findings` and `review_stop_sign_offs` as the review stop, from the run's contexts (`PRIOR_CONTEXTS`) and never from
comment text, and builds the gate's prompt, `pushback_gate_prompt`: every open blocking finding and
what each answer does. **Approve** accepts those findings at the reviewed commit, posted by
`record-pushback-acceptance` (the same script as `record-review-acceptance`), with the same limits as at the review stop. **Reject** stops the run and
accepts nothing: there is no `on_reject` here. In `quick-fix-pr`, whose gate has a fixed prompt, an
approval accepts nothing. A repo that overrides `pushback-disputed.sh` must emit these fields too: with
an older copy the gate shows a literal `{{pushback_gate_prompt}}`, and an approval is not accepted.

**review-pr's scope.** `review-pr`'s `scope` input takes `auto` (the default), `full` or
`incremental` (with a commit in `since`). `auto`, which a review started by hand gets, reviews the
commits since the last conductor review, or the whole PR when there is none, after a rebase or
force-push, or when HEAD hasn't moved since it; `incremental` with no `since` is chosen the same
way, and any other value fails the run. `iterate-pr`, `quick-fix-pr` and `verify-and-merge` pass an
explicit scope, which passes through unchanged. The `resolve-scope` step, right after
`resolve-pr-base`, runs `review-scope.sh` with `SCOPE` and `SINCE` and exports `scope` and
`since`, which overwrite the inputs, so the detect scripts, both review hooks, `submit-review` and
the shared reviewer prompt receive `full` or `incremental`, never `auto` (#3627). A repo's own
`review-scope.sh` must keep this contract: when `SCOPE` is set, honour `SCOPE`/`SINCE` and emit
`scope` and `since` (as well as `review_scope`/`review_since`/`reuse_review_id`, which
`iterate-pr` and `quick-fix-pr` read when they call it without `SCOPE`). An override without it
leaves `scope` as `auto`, which the scripts treat as a full review but the reviewers' prompt shows
as `auto`. With `SCOPE` set it should also emit `review_head`, the local HEAD the reviewers diff,
which `submit-review` records as the reviewed commit; without it, `submit-review` falls back to the
PR head at submit time and warns ([Review delivery](#review-delivery), #3860).

**Making the verdict depend on `hook-before-review`.** No engine change is needed: a child's step
contexts reach `review-pr`'s `prior_contexts`, so a step the hook names `review-<name>` (a script
or an agent) that emits the `review-findings` shape (`approved`, `summary`, `findings`,
`off_diff_findings`, and optionally `previous`, its [rulings](#rulings) on its own earlier findings)
is read as a reviewer and a blocking finding blocks the verdict. Give such a
finding `file: ""` (whole PR): the aggregator doesn't carry a file-less finding over to the next
round, so it clears once the check passes. Weaker routes: a hook step's exported top-level string
fields become `{{var}}`s in `review-pr` (only a repo override of a script can read them), and its
markers are visible to `if <step>.<marker>`. `conductor workflow validate` checks reviewer naming in
`hook-before-review` as in `review-pr` and `hook-reviewers`.

Hooks need a base that contains them (0.24.0 or later) and a conductor that implements
runkon's existence checks (0.24.0 or later). An older binary can't run any optional call, even
an unfilled one. The caller values need base 0.26.1 or later; on an older base a hook that
declares them sees its defaults. `hook-at-start` needs base 0.32.0 or later.

### Reviewers triggered by paths: `[[review.reviewers]]`

Most reviewers a repo adds run when the reviewed change touches certain files. Declare those
paths in `pipeline.toml` (#3899), and the base's `detect-declared-reviewers.sh` decides which
reviewers run, so the repo needs no detect script of its own:

```toml
# .conductor/pipeline.toml
[[review.reviewers]]
agent = "review-db-schema"
paths = ["db/migrations/**", "db/schema.sql"]

[[review.reviewers]]
agent = "review-ui-copy"
paths = ["app/strings/"]
```

- `agent` is the reviewer's agent, found in the usual layers (the worktree, the repo, the pinned
  base). It must be named `review-<name>`, because the aggregator finds reviewers by that name; it
  is also the step name, so there is no separate name key.
- `paths` are globs on the repo-relative path, matched by the [path glob rule](#path-globs), as
  in [`[[test_when]]`](#a-slow-suite-that-runs-only-when-the-pr-changes-it-test_when).

The declaration is only the trigger. The calls stay in the repo's `hook-reviewers.wf`, which runs
the script once and guards each declared reviewer with its marker, `run_` plus the agent's name
with each `-` as `_`:

```
workflow hook-reviewers {
  meta {
    trigger = "manual"
    targets = ["pr", "worktree"]
  }
  inputs {
    base_branch default = ""
    scope default = "full"
    since default = ""
    previous_round default = ""
    user_decisions default = ""
    only_reviewers default = ""
  }

  script detect-declared-reviewers {
    run = ".conductor/scripts/detect-declared-reviewers"
    env = {
      BASE_BRANCH    = "{{base_branch}}"
      SCOPE          = "{{scope}}"
      SINCE          = "{{since}}"
      ONLY_REVIEWERS = "{{only_reviewers}}"
    }
  }
  // A reviewer whose trigger needs code keeps its own detect script.
  script detect-api-break {
    run = ".conductor/scripts/detect-api-break.sh"
    env = { BASE_BRANCH = "{{base_branch}}" }
  }

  parallel {
    output    = "review-findings"
    with      = ["review-diff-scope", "off-diff-findings"]
    fail_fast = false
    call review-db-schema { retries = 1  if = "detect-declared-reviewers.run_review_db_schema" }
    call review-ui-copy   { retries = 1  if = "detect-declared-reviewers.run_review_ui_copy" }
    call review-api-break { retries = 1  if = "detect-api-break.has_api_break" }
  }
}
```

**When a declared reviewer runs.**

- In a full review, when the PR changes a file matching its `paths`; in an incremental one, when
  the commits since the last review do.
- In a [disputed-only re-review](#hooks), when it is selected, whether or not its paths match.
- When the changed files can't be listed (a failed `git diff`), always: every declared reviewer
  runs, as every `[[test_when]]` suite does then.
- When the declarations can't be read (an invalid `pipeline.toml`, a conductor without `pipeline
  changed`), the step fails, and with it the review.

With no declarations the script sets no marker and succeeds. A repo that declares nothing and
doesn't run the script sees no change.

**Errors.** An entry without `agent`, an `agent` not named `review-<name>` or with characters
other than letters, digits, `-` and `_`, missing or empty `paths`, a blank or absolute path, a base
reviewer (`review-security`, for example), `review-reply-check` or `review-aggregator`, two entries
with the same marker, and an unknown key are all refused, naming the file and, except for an
unknown key, the entry and its agent.

`conductor workflow validate` also checks the declarations against `hook-reviewers`, both ways:
every declared reviewer needs a call guarded by its own marker (the call's `if`, or an `if` block
around it), and every call guarded by one of the script's markers must be declared. Either
mismatch is an error naming the agent, since the reviewer would silently never run. The error is
reported on `hook-reviewers`, or on `review-pr` when only that one is validated or the repo has no
`hook-reviewers`.

**`conductor pipeline changed`** does the matching, and any hook can use it to gate a step on
paths. It reads the changed paths, one per line, from `--paths FILE` (`-` for stdin), matches
each `--glob` by the [path glob rule](#path-globs), and prints one line of JSON:

```bash
git diff --name-only origin/main...HEAD | conductor pipeline changed --paths - --glob 'ui/**' --glob '*.css'
# {"matched":true,"files":["ui/home.ts"]}
conductor pipeline changed --paths changed.txt --reviewers   # --repo DIR picks the pipeline.toml
# {"reviewers":[{"agent":"review-db-schema","marker":"run_review_db_schema","matched":false,"files":[]}]}
```

It exits 0 whether or not anything matched, and 1 with a message for an invalid `pipeline.toml`,
an unreadable paths file or a blank or absolute glob. A path containing a newline is read as two.

**The base's migration reviewer.** The base ships one reviewer to declare, `review-db-migrations`
(#4065). It names no path, language or database: it reviews the files its declaration's `paths`
matched, as migrations, for irreversible changes, data loss, locking on large tables, changes that
break older binaries reading the same database, new non-null columns without a default and code
that still reads a dropped or renamed column. Declare it with the repo's migration paths, call it in
`hook-reviewers` with the repo context, and put the stack's rules (the database, where the
migrations live, the tables that must never go) under `### Database migrations` in
`repo-context.md` ([Repository context for reviewers](#repository-context-for-reviewers)):

```toml
# .conductor/pipeline.toml
[[review.reviewers]]
agent = "review-db-migrations"
paths = ["db/migrations/**"]
```

```
    call review-db-migrations { retries = 1  with = ["repo-context"]  if = "detect-declared-reviewers.run_review_db_migrations" }
```

A repo's own `agents/review-db-migrations.md` still wins over the base's, by the usual
[lookup order](#layered-resolution).

**Upgrade first, then declare.** This needs conductor and base 0.35.0 or later. An older conductor
refuses a `pipeline.toml` with `[[review.reviewers]]`, and every agent step reads that file, so
declaring a reviewer before every machine that runs the repo's workflows is upgraded breaks its
runs.

### Caller values

A hook is a child workflow: it starts with no prior contexts, so it can't see the caller's
steps (#3620). Before each non-review hook call (`hook-before-push`, `hook-before-push-review`,
`hook-after-pr-opened`, `hook-after-iterate`, `hook-after-pr`, `hook-at-start`), a script step named
`hook-context` (`hook-context.sh`) reads the calling workflow's `prior_contexts`, the PR and
HEAD, and the call passes the same fixed set of values as inputs:

| Input | Value | Empty when |
|---|---|---|
| `pr_number` | the PR number | no PR yet (`hook-before-push` in `ticket-to-pr` and `quick-fix-pr`) |
| `pr_url` | the PR URL | no PR yet, or `gh` couldn't resolve it |
| `head_sha` | `git rev-parse HEAD` at the hook point | not in a git worktree |
| `verify_result` | `passed` or `failed`, from the last `verify` step with structured output (`passed`) | no verify in this workflow's contexts |
| `verify_failures` | that verify's `failure_count` (or its number of failing `checks`) | same |
| `verify_runs` | the number of `verify` runs (1 = passed first time, 2–3 = the fix loop ran) | same |
| `review_verdict` | `approved` or `changes_requested`, from the last `review-aggregator` (`overall_approved`), or from a called `iterate-pr`'s final `hook-context` when that came later (see below) | no review yet |
| `review_rounds` | the number of `review-aggregator` results, reused reviews included, plus the rounds of each called `iterate-pr` (summed across calls) | same |
| `review_blocking` | that review's number of `blocking_findings` | same |
| `review_summary` | that review's one-line `summary` | same |
| `pr_created` | `true` when this run's last `push-and-pr` created the PR (its `pr_created` marker), `false` when it found the PR already open or had no changes (#3629) | no `push-and-pr` in this workflow's contexts (`iterate-pr`, and `hook-before-push` in `ticket-to-pr` and `quick-fix-pr`) |

- Every value is always passed, as a string, and `""` when it isn't known; a hook never gets a
  literal `{{name}}`. A script, the base's or a repo's own, reads an empty value as "not set" and
  doesn't check for `{{` ([Template variables](../docs/workflow/language.md#template-variables)):
  since conductor 0.51.0 the engine never passes the text of a variable without a value, so a
  repo's own script that still checks for `{{` keeps working, the check just never matches. A hook declares the ones it reads with `default = ""`, so a
  hand run of the hook works, and ignores the rest (undeclared inputs are accepted).
- A hook reads them like any input: `{{verify_result}}` in a script's `env`, or in an agent's
  prompt.
- Before `hook-at-start` the step is named `hook-context-start`, not `hook-context`. It runs the
  same script and exports the same values, but a new first `hook-context` at the top of
  `ticket-to-pr` would shift resume's occurrence matching of the existing ones in a run resumed
  across the upgrade, and `iterate-pr`'s final `hook-context`, which a caller reads for the review
  values, must stay the one before `hook-after-iterate`. `hook-at-start` also receives the ticket
  values and the run's inputs ([Hooks](#hooks)). Before `iterate-pr`'s call of
  `push-after-lint-fix`, which passes the values on to `hook-before-push`, it is named
  `hook-context-lint-fix` for the same reason (#4170), and before `iterate-pr`'s and
  `quick-fix-pr`'s call of `verify-at-approval-review` it is named `hook-context-device` (#4117).
- The values come from the **calling workflow's** contexts. An `iterate-pr` run in which no cycle
  ran `address-reviews` has no verify, so `verify_result` is empty in its `hook-after-iterate`, and
  so has one whose fixes passed the [quick check](#a-quick-check-after-a-review-fix-checks_after_review):
  `ticket-to-pr`'s verify is in the parent run. Only a child's own steps reach its parent, one
  level, followed by the call's summary entry: `iterate-pr`'s reviews run in `review-pr`, two
  levels below `ticket-to-pr`, so `hook-context` reads them through `iterate-pr`'s final
  `hook-context`, the last one before each `iterate-pr` entry, which already holds that call's
  review values (#3681). In `ticket-to-pr`'s `hook-after-pr` the review values therefore cover
  `iterate-pr`'s reviews, with `review_rounds` summed over both `iterate-pr` calls of
  `auto_merge`; the verify values still come from `ticket-to-pr`'s own verify only, not the
  verifies run inside `iterate-pr`.
- `review_summary` is the aggregator's one-line summary, not the findings; those stay in the PR
  review. To pass more (the `blocking_findings`, `reviewed_by` of the `review-aggregator`
  structured output), a repo overrides `hook-context.sh` (layered resolution) to export more
  `hook_*` fields, and the calling workflow to pass them: the base calls pass only the eleven above. A repo that overrides `hook-context.sh` must export
  every key the base calls pass (now including `hook_pr_created`), or the hook gets its declared
  default (`""`) for it.
- `hook-context.sh` resolves the PR (gh) and HEAD (git) and gets the rest from `conductor
  pipeline hook-context --pr-number … --pr-url … --head-sha … --format json` (conductor-core's
  `pipeline::hook_context`, conductor 0.29.0 or later, #3707), which reads `PRIOR_CONTEXTS` from
  the environment (or [`PRIOR_CONTEXTS_FILE`](#large-step-values-prior_contexts_file)) and
  always exits 0. When the command can't run (an older conductor), every
  value is empty and stderr says why, so the hook still runs on its defaults.
- Dry-run smokes skip script steps, so in a smoke `hook-context` exports nothing and a filled
  hook gets its defaults (`""`): the engine leaves an input whose variable has no value out
  (conductor 0.51.0 or later; an older one passed the literal `{{hook_*}}` text). The smoke also
  skips the hook's scripts and stops at its first agent step.
- `hook-before-review` and `hook-reviewers` keep their own inputs (above): they run inside
  `review-pr`, which can't see its caller's verify.

### Scripts and libraries in overrides

Every script step gets four variables. `CONDUCTOR_PIPELINE_REPO` is the repo's `.conductor`
folder (the worktree's when it has its own), and `CONDUCTOR_PIPELINE_BASE` the pinned base
cache's `.conductor` folder (set only when the repo pins a base). They come from the run, so
a resume or child run gets the base version recorded on the run. `CONDUCTOR_WORKFLOW_RUN_ID`
and `CONDUCTOR_STEP` name the run and the step (conductor 0.42.0 or later, #4153); agent steps
get these two as well.

`lib-path.sh` defines `lib_path NAME`, which prints the first existing file among the
calling file's own folder, `$CONDUCTOR_PIPELINE_REPO/scripts` and
`$CONDUCTOR_PIPELINE_BASE/scripts`, and fails with a message when none has it (one exception
to this order, for sibling scripts that base scripts run, is below). Every base
script loads its libraries and sibling scripts this way, after a one-line bootstrap that
loads `lib-path.sh` from its own folder or the base:

```bash
# shellcheck source=lib-path.sh
source "$(d=$(dirname "${BASH_SOURCE[0]}"); [ -f "$d/lib-path.sh" ] && echo "$d/lib-path.sh" \
  || echo "${CONDUCTOR_PIPELINE_BASE:-/nonexistent}/scripts/lib-path.sh")"
# shellcheck source=lib-gh-retry.sh
source "$(lib_path lib-gh-retry.sh)"
```

A sibling script is looked up by its name without the ending, the way a workflow's `run`
finds a script (see *Scripts in any language* above), and run with `lib_run`, which runs a
`.sh` file through `bash` (an override without its executable bit keeps working) and any other
file directly, by its first line:

```bash
lib_run "$(lib_path pr-body)"
```

`lib_path NAME` with no `.` in NAME takes, in each folder, the file NAME when there is one,
otherwise the one `NAME.<ending>` with a script ending; two in one folder are an error that
names both, and the first folder with a match wins. A NAME with an ending (`lib-gh-retry.sh`,
`pr-body.sh`) is found by that exact name. When a base script looks up a name without an
ending, the repo's folder is searched before the base script's own, so a repo's `pr-body.py`
(or `pr-body.sh`) replaces the base's `pr-body.sh` for every base script that runs it, as it
does for a `run` step. The script endings are the run's, which `lib_path` reads from
`$RUNKON_SCRIPT_EXTENSIONS`: runkon's `SCRIPT_ENDINGS` plus the repo's
[`[scripts] extensions`](#more-script-extensions-scripts-extensions). When the variable is unset (an
older engine, or a script run by hand) it uses its own copy of `SCRIPT_ENDINGS`.

A repo override of a script then needs no copies of the libraries it loads: use the same
bootstrap and `lib_path`. A library the repo does keep overrides the base's only for scripts
in the repo layer; a base script keeps loading its own folder's copy, since it asks for a
library by its full name. Notes:

- It needs conductor 0.25.0 or later; an older binary doesn't export the variables.
- A workflow input named `pipeline_base` or `pipeline_repo` would shadow the variable
  (inputs become `CONDUCTOR_<NAME>` after the provider's env): don't declare one.
- `test-pipeline-base.sh` checks that every `lib_path NAME` a base script uses ships in the
  base; a NAME without an ending must match exactly one file.
- Looking a sibling script up without its ending, and `lib_run`, come with the 0.37.1 base's
  `lib-path.sh`: a repo override that uses them needs that base or later. An older base's
  scripts look up `pr-body.sh` by its full name.

### Large step values: `PRIOR_CONTEXTS_FILE`

On Linux one environment string (`NAME=value`) may be at most 131,072 bytes, whatever the
total. `PRIOR_CONTEXTS = "{{prior_contexts}}"` grows with each review round and can pass that.
The engine (conductor 0.45.0 or later, runkon/runkon#469) then leaves `NAME` unset and sets
`NAME_FILE` to the absolute path of a private file holding exactly the value's bytes, removed
when the step ends. On other systems, and for any value under the limit, nothing changes. In
practice the variable is `PRIOR_CONTEXTS`, which arrives as `PRIOR_CONTEXTS_FILE` (#4413).

A repo's own script that reads only `PRIOR_CONTEXTS` finds it unset then, and sees an empty
history. Read it with `env_value` from `lib-env-value.sh` instead: the file's contents when
`NAME_FILE` is set and not empty, otherwise `NAME`; a file that can't be read is an error
naming it, never an empty value.

```bash
# shellcheck source=lib-env-value.sh
source "$(lib_path lib-env-value.sh)"
PRIOR_CONTEXTS=$(env_value PRIOR_CONTEXTS) || exit 1
```

- **Never put the value back into the environment or onto a command line**: that hits the same
  limit. Don't `export` it, don't pass it to `jq --arg`/`--argjson` or read it as
  `env.PRIOR_CONTEXTS`, and don't give it as an argument to `gh`, `git` or `conductor`. Feed it
  on stdin (`jq … <<< "$PRIOR_CONTEXTS"`). The assignment above makes a plain shell variable
  when the value came from the file, so child processes don't inherit it.
- **The conductor commands read `PRIOR_CONTEXTS_FILE` themselves**, by the same rule: `pipeline
  review-state`, `hook-context`, `pr-body`, `accepted-tests --for-run` and `verify --summary`. A
  wrapper exports the value only when it didn't come from a file:
  `[ -n "${PRIOR_CONTEXTS_FILE-}" ] || export PRIOR_CONTEXTS`. To hide the history from such a
  command, clear both: `PRIOR_CONTEXTS="" PRIOR_CONTEXTS_FILE="" cmd`.
- `lib-criteria-proof.sh`'s `proof_from_contexts` reads the history on stdin
  (`proof_from_contexts <<< "$PRIOR_CONTEXTS"`), no longer from the environment.
- `.conductor/tests/test-prior-contexts-reads.sh` checks that every base script reads it this
  way; `big_compare` in `.conductor/tests/lib.sh` runs a script with a 300,000-byte history in
  `PRIOR_CONTEXTS_FILE` (see [the tests' README](../.conductor/tests/README.md)).

### The merge check's rules

`check-pr-ready.sh` decides whether a PR may merge in three parts (#4126, conductor 0.53.0 or later):

1. `conductor pipeline pr-facts` collects **the facts** from what GitHub answered, the git history and
   conductor's database, as one JSON document ([`pr-facts.schema.json`](pr-facts.schema.json)).
2. **The rules**, `pr-ready-rules.py`, read the facts on stdin and print one decision
   ([`pr-ready-decision.schema.json`](pr-ready-decision.schema.json)). They call no command and change
   nothing.
3. `conductor pipeline pr-ready-check` holds the decision against **the floor**, which no repo can
   change. Then the script acts on it.

A repo replaces the rules with a `pr-ready-rules` of its own in `.conductor/scripts/`, in any language
([above](#scripts-and-libraries-in-overrides)). A Python file runs as `python3 -I -B`, any other by its
shebang, so it needs `+x`.

**The facts.** A fact that can't be read is null, and `unreadable` names it with the reason. A null
fact that isn't named there means that there is none: no review, no acceptance.

| Field | Value |
|---|---|
| `pr` | `number`, `title`, `url`, `state`, `draft`, `base`, `head`, `head_branch`, `release_pr`, `linked_issues`, and `mergeable`, GitHub's own report of a conflict, which can lag behind a push |
| `local_head` | the commit checked out |
| `verify_recipe`, `verify_recipe_path` | `present`, `missing` or `arrives_with_base`, and where the recipe belongs |
| `review` | the newest trusted review: `id`, `commit`, `covers_head`, `overall_approved`, `incomplete`, `data`, `blocking_findings`, and `approval_withheld`: `pipeline_changed`, `unchecked` or null |
| `acceptance`, `acceptance_gap` | a person's acceptance of that review's findings, or why there is none |
| `sign_off`, `gate_sign_off` | a person's sign-off of a review pipeline change: at an earlier run's merge gate, and at this run's |
| `github_approval` | a person's approval on GitHub |
| `answered_by` | who replied to every removed-test finding since the review |
| `earlier_acceptances` | for each blocking finding, an acceptance of the same test at an earlier commit, only to show |
| `ended_acceptances` | for each blocking finding, a person's acceptance that ended because the finding's files changed since: `commit`, `accepted_by`, `accepted_at`, `changed_files` and `diff` (at most 3,000 characters). Null for any other finding, and when the gate can't ask |
| `checks` | `none_expected`, or the required checks as `passed`, `running` and `failed` |
| `pipeline_files` | the review-pipeline files the PR changes |
| `base` | `contained`, `behind` or `conflicts` |
| `request` | the step's inputs, such as `confirm`, `auto_rereview` and `dry_run` |

`covers_head` says what came after a commit: `exact`, `plain_base_merges`,
`hand_changed_base_merges` (with `files` and `pipeline_files`), `new_commits` (with `count` and
`pipeline_files`) or `not_an_ancestor`.

**The decision.**

| Field | Value |
|---|---|
| `decision` | one of the five below. When rules disagree, the first in this order wins |
| `reasons` | at least one, each with `rule` and `text`. The first is what a person reads, and the others are notes |
| `ask` | what the merge gate asks a person: `pipeline_change` with its `files`, `removed_test` with its `finding` and `earlier`, or `accepted_finding` with its `finding` and `earlier`, the entry of `ended_acceptances` |
| `review` | the review that follows, `kind` (`full`, `incremental` or `resolution`) and `since`. `review_again` needs one |

| Decision | What the script does |
|---|---|
| `refuse` | ends the run as stopped, and the PR stays as it is |
| `bring_in_base` | merges the base in and has the new head reviewed. A null `review` means that accepted findings still cover it, so only its checks are awaited. When the branch has its base already, nothing is merged, and the head is reviewed as after a merge |
| `review_again` | runs `review-pr` |
| `wait_for_checks` | waits for the required checks, then checks again |
| `ready` | goes on to verify and merge |

- A refusal whose first reason has the rule `fact_unreadable` or `verify_recipe` ends the run as
  **failed** instead of stopped: something is broken.
- A first reason with the rule `required_checks` has the script look at why the checks failed. It reruns
  one that an infrastructure error failed.
- The queue parks an item for a sign-off when the first reason says "a person must approve". Use those
  words only when `conductor queue approve` would help.

**The base's rules**, in their order: `pr_open`, `release_pr`, `verify_recipe`, `head_pushed`,
`review_present`, `review_covers_head`, `review_complete`, `review_all_clear`, `pipeline_sign_off`,
`required_checks` and `base_contained`. Each is one function in `pr-ready-rules.py`.

**The floor.** A `ready` becomes a refusal, whatever the rules say, when

- the PR isn't open, or is a draft
- its head isn't the commit checked out
- neither a trusted review nor a person's recorded answer covers the head
- a required check failed
- it changes the review pipeline, nobody approved that, and the merge gate isn't going to ask
- a fact that one of these needs can't be read

Rules that crash, print nothing or print no valid decision refuse too. The message names the file, its
layer and the field:

```
pr-ready-rules.py (repo) printed no valid decision: `decision` must be one of refuse, bring_in_base, review_again, wait_for_checks, ready, got "merge"
```

**Adding a rule to the base's.** These rules take the base's answer, and refuse a PR without the label
`ready to merge`. The label isn't a fact, so they ask GitHub themselves:

```python
#!/usr/bin/env python3
# .conductor/scripts/pr-ready-rules.py
import json, os, subprocess, sys

facts = sys.stdin.read()
base = os.path.join(os.environ["CONDUCTOR_PIPELINE_BASE"], "scripts", "pr-ready-rules.py")
decision = json.loads(
    subprocess.run([sys.executable, "-I", "-B", base], input=facts, text=True, check=True,
                   stdout=subprocess.PIPE).stdout)
pr = json.loads(facts)["pr"]
if pr is not None and decision["decision"] != "refuse":
    labels = subprocess.run(["gh", "pr", "view", str(pr["number"]), "--json", "labels",
                             "--jq", ".labels[].name"], text=True, check=True,
                            stdout=subprocess.PIPE).stdout.splitlines()
    if "ready to merge" not in labels:
        reason = {"rule": "label", "text": "the PR has no label `ready to merge`"}
        decision = {"decision": "refuse", "reasons": [reason]}
print(json.dumps(decision))
```

When `gh` fails here, the rules crash, so the PR isn't merged.

### Path globs

Every setting that takes globs on a file's path uses one rule: `[[test_when]] paths`,
`[[review.reviewers]] paths`, `[[test_pattern]] paths` and `[review] not_code_globs`. A glob is
matched against the whole repo-relative path, case-sensitively:

- `**` as a whole segment matches any number of folders, none included: `a/**` is everything
  under `a/`, and `**/*.swift` is any Swift file.
- `*` matches within one segment, never across a `/`, and `?` matches one character other than
  `/`.
- A trailing `/` means `/**`: `app/strings/` is the same as `app/strings/**`.
- Everything else is literal. There are no character classes: `[ab]` matches the text `[ab]`.
- A glob must not be empty or start with `/`.

| Glob | Matches | Doesn't match |
|---|---|---|
| `docs/*` | `docs/a.md` | `docs/sub/b.md` |
| `docs/**` | `docs/a.md`, `docs/sub/b.md` | `src/docs/a.md` |
| `*.md` | `NOTES.md` | `Sources/notes.md` |
| `**/*.md` | `NOTES.md`, `Sources/notes.md` | `NOTES.markdown` |

A pattern without a leading `**/` matches from the repo root only. `conductor pipeline changed
--glob` applies the same rule, so a hook can use it to test a glob against a list of paths
([`conductor pipeline changed`](#reviewers-triggered-by-paths-reviewreviewers)).

`[[queue.hold_merge]] base_branch` and `[[queue.finish_on_approve]] base_branch` are globs over a branch name,
not a path, and have their own rule: there `*` also matches `/` ([PRs a person
merges](#prs-a-person-merges-queue-hold_merge), [finishing without
merging](#finishing-without-merging-queue-finish_on_approve)).

### Repo configuration: `.conductor/verify.toml`

`verify.sh`, `validate-workflows.sh`, `smoke-workflows.sh`, `analyze-lint.sh`, `fmt-fix.sh`,
`precheck-tests.sh` and `detect-workflow-changes.sh` read the repo's crates (or, for another
toolchain, its commands), conductor command and templates from `.conductor/verify.toml`
(#3569), through `lib-verify-config.sh`, and `detect-file-types.sh` reads which files count as
code from its `[review]` table (#3628), so a repo doesn't override the scripts. Every key is
optional; without the file the scripts check the cargo workspace members with the installed
`conductor` and no templates.

```toml
# .conductor/verify.toml
conductor = "cargo run -q --bin conductor --"   # default: conductor (word-split, no shell)
crates = ["core", "cli"]        # default: every member from `cargo metadata --no-deps`
clippy_args = ["--all-features"] # default: none. Extra cargo args for every clippy run in verify and
                                # analyze-lint, inserted before the `--` (an element `--` is an error)
templates = "path/to/templates" # default: none. Adds --templates (validates the templates embedded in the
                                # conductor binary; the flag takes no path) and makes changes under the
                                # directory trigger validate and smokes

checks_after_review = "quick"   # default: "full"; conductor 0.49.0+. After a review fix or a base
                                # merge run a quick check here and leave the full tests to CI (below)
script_tests_before_pr = "near" # default: "affected"; conductor 0.53.2+. Before the PR opens, run only
                                # the pipeline script tests near the change; CI runs the rest (below).
                                # Needs checks_after_review = "quick"

[prebuild]                      # analyze-lint only: run `command` (bash -c) when `creates` is missing
command = "cd web && npm run build"
creates = "web/dist"            # the crates below are skipped (or --excluded) while it is missing
requires_tool = "npm"           # optional: skip the pre-build when the tool is not on PATH
crates = ["web"]

[features]                      # extra cargo features per crate for nextest and its reruns
core = ["test-helpers"]

[smoke_inputs]                  # extra --input k=v per workflow for the dry-run smokes
analyze-ux = ["repo=my-repo"]

[path_crates]                   # default: empty. A change under a path runs these crates' tests too
".conductor/" = ["core", "cli"] # the key is a quoted, repo-relative directory or file

[path_tests]                    # default: empty; conductor 0.39.0+. A change under a path runs only
"pipeline/" = { cli = "binary(cli_tests)" } # this nextest filter for the crate, and no clippy

[review]                        # detect-file-types.sh only
code_extensions = ["swift", "py"] # default: rs ts tsx js css. Extensions without the dot; replaces the default
code_names = ["Package.resolved"] # default: the root Cargo.toml and Cargo.lock. Exact file names, any directory
pick_reviewers_from = "full-diff" # default: "review-scope". "full-diff" decides from the PR's full diff
                                # on every review
include_conductor = true        # default: false. Classify .conductor/ files like any others, in either mode
# files_are_code = "unless-listed" # default: "if-listed" (the two lists above). Deny-list mode:
# not_code_extensions = ["md"]  #   every file is code unless these extensions or globs exclude it;
# not_code_globs = ["docs/**"]  #   can't be combined with code_extensions or code_names. Path globs (below)

[fix]                           # the fix-verify agent, in either mode (conductor 0.34.0+)
run_checks = false              # default: true. false: fix-verify runs no build, lint or test command

[acceptance]                    # verify-acceptance's probes, in either mode (conductor 0.37.3+)
probe_copy = ["target"]         # default: none. Build output cloned into a probe worktree

[[test_pattern]]                # review-pr's removed-tests check, in either mode (conductor 0.34.0+)
paths = ["**/*.kt"]             # path globs (below); the files the pattern applies to
pattern = '^\s*@Test\s+fun\s+(\w+)' # a one-line regex; capture group 1 is the test name

[stages]                        # verify's stages (conductor 0.38.0+, below)
order = ["build", "lint", "test", "device"] # default. A run of every stage takes this order
timeout = "30m"                 # default: none. How long every command may run before it is ended: "1s" to "24h"

[flaky]                         # the rerun of the tests a change adds or edits (cargo mode)
enabled = true                  # default: true
reruns = 5                      # default: 5 (1 to 100). VERIFY_RERUNS wins
max_tests = 50                  # default: 50. More changed tests than this skips the rerun. VERIFY_RERUN_MAX_TESTS wins
budget = "120s"                 # default: "120s" ("0s" to "24h"). No new rerun starts after this. VERIFY_RERUN_BUDGET (seconds) wins

[output]                        # the size of verify's result
context_chars = 6000            # default: 6000. The FAIL part of the context is cut to this
max_failures = 200              # default: 200. `failures` keeps this many; `failure_count` counts them all
```

A repo that isn't built with cargo declares its commands instead (#3625):

```toml
# .conductor/verify.toml
[commands]                      # present (even empty) = command mode: no cargo anywhere
build = "xcodebuild build -scheme App -destination 'generic/platform=iOS Simulator'"
test = ["xcodebuild test -scheme App -destination 'platform=iOS Simulator,name=iPhone 16'"]
lint = [
  "swift package plugin --allow-writing-to-package-directory swiftformat . --lint",
  "swift package plugin --allow-writing-to-package-directory swiftlint lint || true",
]
fix = ["swift package plugin --allow-writing-to-package-directory swiftformat ."]
device = ["xcodebuild test -scheme AppUITests -destination 'platform=iOS Simulator,name=iPhone 16'"]
device_paths = ["AppUITests/**", "App/Views/**"]   # optional: the code the device commands cover
```

`device_paths` (#4594, conductor 0.49.0) says which code the `device` commands cover: globs on the
repo-relative path, as `[[test_when]] paths` (`**` any number of folders, a trailing `/` everything
under it). With it the device stage covers the code they match, the paths of `stage = "device"`
`[[test_when]]` entries and the files every stage covers, and no other code, so a change elsewhere
doesn't run the device stage again and a merge can leave it to the base branch
([`[queue.branch_suites]`](#device-suites-on-the-base-branch-queuebranch_suites)). Without it all
code counts, as before. It must be a non-empty array of relative globs, and it needs a `device`
command. A kept device pass records the setting, so after a change to it an older pass no longer
lets a merge leave the suites to the base branch.

A `build`, `test`, `lint` or `device` command can also be an inline table, to choose how its
output is read and how long it may run (conductor 0.38.0+):

```toml
test = [{ run = "go test ./...", reader = "exit-code", timeout = "10m" }]
```

`reader` is `nextest` (nextest's statuses, `Summary` line, LEAK lines and panics), `cargo`
(rustc and clippy `error:` headers with their locations) or `exit-code`, the default for a
configured command (the error-like lines and the failing test names a known runner printed).
A reader that finds nothing it knows in a failing command's output falls back to `exit-code`
and says so in the detail: `reader cargo could not read the output; read by exit code`.
`timeout` is a duration, a whole number and `s`, `m` or `h`, from `"1s"` to `"24h"` (a bare whole
number is read as seconds), and wins over `[stages] timeout`; a command that runs out of time has its
process group ended (SIGTERM, then SIGKILL 5 s later) and fails as `timed out after N s`.

With a `[commands]` table the repo needs no `Cargo.toml`, and each command runs with `bash -c`
from the repo root, so a report-only check is written `… || true`. Every key is optional:

- **verify** runs the commands when a changed file is outside `.conductor/` and isn't Markdown
  (a failed diff runs them too), by stage ([below](#verifys-stages-stages-flaky-and-output)):
  `build` as check `build`, each `lint` command as `lint: <command>`, each `test` command as
  `test: <command>`, and each `device` command as `device: <command>`. A run of every stage
  stops at the first stage that fails, so a failed build runs no lint or tests; the `test` or
  `device` stage run on its own after a failed `build` stage for the same commit records its
  commands as skipped, `not run: build failed`. Check names are cut to 60 characters and
  numbered when two would match. A failure reports `Command:` with the full command and its
  first error-like lines (or the log's tail), and its failure signature entry is the check name.
  There is no flaky-test rerun and no `cargo fmt` check. `conductor workflow validate`, the
  smokes, the pipeline script tests and the schema tripwire run as in cargo mode, except that
  validate and the smokes don't wait on the build, which is the repo's app and not conductor.
- **analyze-lint** runs each `lint` command instead of clippy and `cargo fmt --check`, plus
  the `.wf` validation; without `lint` it only validates workflows.
- **fmt-fix** runs each `fix` command in order and commits the tracked files they changed as
  `style: format`; a failing command follows `FMT_FIX_ALLOW_FAILURE` as a rustfmt failure does.
  Without `fix` it formats nothing. The uncommitted-changes check and the lockfile commit are
  unchanged.
- **precheck-tests** (no longer called by the base workflows since 0.39.0) skips itself.

`crates`, `clippy_args`, `[prebuild]`, `[features]`, `[path_crates]` and `[path_tests]` are cargo-only:
combining one with `[commands]` is an error naming the key. `conductor`, `templates` and
`[smoke_inputs]` apply in both modes. A repo with no `[commands]` keeps the cargo behaviour
above exactly; the only commands that run on top of cargo are the `[[test_when]]` suites below.

#### A quick check after a review fix: `checks_after_review`

With `checks_after_review = "quick"` (#4367, conductor 0.49.0 or later) CI is the full test run after a
review fix and after a base merge, and the machine runs only a quick check. The default, `"full"`,
runs the full verify each time, as before. `ticket-to-pr`'s first verify is always the full one.

- **It needs CI that reports.** `verify-config` and `conductor workflow validate` refuse `"quick"`
  when the repo's CI doesn't run on its PRs (`[ci] runs_on_prs = false` in `pipeline.toml`), or when no
  workflow under `.github/workflows` has a [`ran:` step](#what-ci-already-ran).
- **After a review fix** `iterate-pr` runs `quick-check`: the test targets compile, `cargo fmt`,
  clippy, the tests near the fix, and the rerun of the tests the fix changed. It then pushes, and the
  next review starts while CI runs. When the quick check fails, or can't tell which tests are near,
  the full `verify` workflow runs, with its fix agents.
- **Which tests are near.** A Rust file in a crate's `src/` runs its module's tests, one in
  `tests/` its test binary, and a `[path_tests]` path its filters. A fix to documents alone runs
  nothing. Any other file gets the full verify: a `Cargo.toml` or `Cargo.lock`, a `build.rs`, a
  migration, a `[path_crates]` path, a crate's `lib.rs` or `main.rs`, a snapshot or a fixture.
- **The base first.** `ci-at-approval` starts with `merge-base-at-approval` (#4417): when the base
  has moved, it merges it into the approved commit and pushes the merge, so CI runs once, on the
  head `prepare-merge` will find, and not a second time after `check-pr-ready`'s merge. A conflict,
  a base already in the branch, a failed fetch, uncommitted changes, a refused push and a dry run
  merge and push nothing: the step says why, and the run goes on with the approved commit. The
  merge starts no review round (the step isn't `push`), and the review counts for the merged head.
- **Before the run ends as approved** `ci-at-approval` waits for the required checks on that head,
  runs here what CI has no result for ([What CI already ran](#what-ci-already-ran)), and then a
  pending device stage. This holds for a clean first review too. When something fails,
  `fix-ci-failures` gets the failed checks and tests, and its fix is checked, pushed and reviewed. A
  run makes at most 3 such fixes. It fails after that, when a fix commits nothing, and when CI
  doesn't end in time.
- **After a base merge** `merge-prepared` builds, waits for CI and runs what CI has no result for
  ([After a base merge](#after-a-base-merge)).
- **The PR body's `## Verification`** then says what the quick check ran, and after the approval what
  ran where. That section is no [record of a verify](#skipping-a-repeated-suite-at-merge-the-verified-sha):
  no later step skips a check because of it.
- **With `[commands]`** no test can be picked by its file, so a review fix still gets the full
  verify. The approval and the base merge use CI.
- **An older conductor** refuses a `verify.toml` with the key, so upgrade every installed binary
  before you commit it.

#### The script tests before the PR: `script_tests_before_pr`

`ticket-to-pr`'s first verify runs the pipeline script tests (`.conductor/tests/run.sh`) on the
machine while it holds the `compute` place, and CI runs them again once the PR is open. With
`script_tests_before_pr = "near"` (#4773, conductor 0.53.2 or later) that verify runs only the test
files nearest to the change, and leaves the rest to CI. The default, `"affected"`, runs every file the
change can affect, as any verify does.

- **Near** is a changed `.conductor/tests/test-*.sh` itself; for a changed `.conductor/scripts/<name>.sh`
  or `.py`, `test-<name>.sh` and every `test-<name>-*.sh`, so a shared library `lib-foo.sh` gives only
  `test-lib-foo.sh`; and, for any change under `.conductor/` or `pipeline/`, the quick checks of a rule
  over all scripts or briefs (`test-script-lint.sh`, `test-no-placeholder-checks.sh`,
  `test-prior-contexts-reads.sh`, `test-agent-briefs.sh`, those that exist). When nothing is near, no
  script test runs on the machine. With an unknown diff, or when every affected file is near, the
  check runs as without the setting.
- **Only `ticket-to-pr`'s first verify, its fix rounds included,** uses it: `verify.wf` passes its
  `early_device` input on to `verify-test` as `VERIFY_BEFORE_PR`, and `verify.sh` runs `pipeline verify
  --before-pr`. A full verify after a review, the merge and the release are as before. A conductor
  without `--before-pr` runs every affected file, with a warning.
- **It says what it left out.** The check is `pipeline script tests (near)`, with the summary `6 near
  files passed; 49 left to CI; …`, and the PR's `## Verification` shows it so.
- **It is no pass of the script tests.** No step that looks for `pipeline script tests` takes it as
  one, and the test stage keeps no memo after it, so a later verify on the same commit runs them.
  `ci-at-approval` takes CI's `ran: pipeline script tests` or runs them here, before the run ends as
  approved; a failure in CI goes to `fix-ci-failures`.
- **It needs `checks_after_review = "quick"`,** which is what makes the run wait for CI before it ends
  as approved. `verify-config` and `conductor workflow validate` refuse `"near"` without it.
- **The trade:** a failure outside the near files shows in CI, after the PR opened and perhaps after a
  review round, and its fix needs another round.
- **macOS.** CI runs on Linux. conductor-ai's `release-ci-checks` runs the script tests on the machine
  when the release runs on macOS, although CI ran them ([What runs where](../docs/releasing.md#what-runs-where)).

#### A slow suite that runs only when the PR changes it: `[[test_when]]`

A suite too slow to run on every PR, such as iOS UI tests, can still run in verify whenever the
PR changes it (#3785). Each `[[test_when]]` entry names the paths that trigger it and the
command to run:

```toml
# .conductor/verify.toml
[[test_when]]
paths = ["ConductorUITests/**", ".conductor/scripts/ios-ui-test.sh"]
run = ".conductor/scripts/ios-ui-test.sh"
repeat = 3                      # default 1
```

- **When it runs.** The `paths` are globs, by the [path glob rule](#path-globs), matched against
  every file the PR changes: the diff from the merge base with `FEATURE_BASE_BRANCH` to the
  worktree, plus the untracked files. The whole PR diff counts, so the suite also runs in a verify after a review round that changed
  something else. A matching entry also keeps verify from skipping a PR that changes nothing
  else it checks (a `.md` file or a script under `.conductor/` the globs name). When the
  changed files can't be listed, every entry runs.
- **How it runs.** In the `test` stage, after the mode's own tests (the `test` commands, or
  nextest and the flaky rerun) and before the smokes, as check `test_when: <run>` (cut to 60
  characters and numbered like the command checks). An entry with `stage = "device"` runs in
  the `device` stage instead (conductor 0.38.0+); `stage` takes only `test` and `device`.
  `reader` and `timeout` (a duration such as `"30m"`) work as on a `[commands]` command; the default reader is `exit-code`. It runs with `bash -c` from the repo root,
  with `FEATURE_BASE_BRANCH` in its environment so a script can scope its own run, up to
  `repeat` times, and stops at the first failure. A failure in any run fails verify like any
  other check, with that run's `Command:`, a `Failing tests:` line and its error lines, and the
  check name as its failure signature entry, so it reaches the fixing agent. The failing tests
  are picked out of the output when it has a known format (xcodebuild/XCTest, Swift Testing,
  `cargo test`, nextest, pytest, jest/vitest), and a nextest test that timed out or that a signal
  ended carries the reason, as in `(timed out)` or `(SIGKILL)`; otherwise the line says they weren't recognised,
  and the error lines still show the failure. A failed build (`build`, `cargo build`, or
  `test targets compile`) skips it. In command mode a PR that changes only `.conductor/` or Markdown runs no `build`,
  so a suite that needs a build does it itself (`xcodebuild test` builds).
- **When it doesn't match,** the entry is recorded as skipped with
  `skipped: no change under <paths>`, and the PR body's `## Verification` section lists it, so a
  skip doesn't read as a pass. A skipped entry is not in the section's passed-checks record
  ([below](#skipping-a-repeated-suite-at-merge-the-verified-sha)), so a merge step never skips
  its suite on the strength of it.
- **Errors.** An entry without `paths` (or with an empty array), without `run` or with a blank
  `run`, a `repeat` that isn't a whole number from 1 to 100, an unknown key, an empty or absolute
  path, and `[test_when]` written as a plain table are config errors naming the line.
- **A smaller check before the PR opens: `run_early`** (conductor 0.47.0+, #4470). An entry with
  `stage = "device"` may set `run_early`, a command to run in place of `run` in `ticket-to-pr`'s
  first verify only. Every other verify (after review fixes, at approval, in `prepare-merge`,
  `merge-prepared` and `quick-fix-pr`) runs `run`.

  ```toml
  # .conductor/verify.toml
  [[test_when]]
  paths = ["App/**", "AppUITests/**"]
  stage = "device"
  run = ".conductor/scripts/ui-test.sh"
  run_early = ".conductor/scripts/ui-test.sh --only-touched"
  ```

  The early check runs as `test_when (early): <run_early>`, a name no full check has, so its
  pass never stands for `run` as evidence. It isn't a pass of the stage: the device stage keeps
  no record and no memo, and a pass is reported as `deferred` with the `device_pending` marker,
  so `verify-at-approval` runs `run` once, also when the review changed nothing
  ([below](#the-verify-scripts-contract)). A failure is a failure like any other: its failing
  tests reach the fix agent, and the round after the fix runs `run_early` again. `run_early`
  without `stage = "device"`, blank, or on a `[commands]` command is a config error naming the
  line. **An older conductor refuses** a `verify.toml` with the key (unknown keys are refused),
  so upgrade every installed binary before adding it. A base `verify.sh` with a conductor older
  than 0.47.0, which has no `pipeline verify --early`, runs `run` with a warning.

`[[test_when]]` is a top-level table, not part of `[commands]`, because any `[commands]` table
turns on command mode. It needs conductor 0.33.3 or later, whose `pipeline verify-config` and
`verify-plan` know it. An older conductor rejects a `verify.toml` with the table as unknown, so a
repo with entries has to upgrade: after a base merge `merged-suites` fails the run.

#### After a base merge

A merge of the base can bring in a test from another PR that fails against this one, with
neither PR wrong on its own. A review of the merged head finds nothing to fix, so verify never
runs, and the failure used to surface only in `verify-acceptance`. So `verify-and-merge` runs
the matching suites on the merged head itself (#3980):

- **Before the acceptance criteria,** `acceptance-checks.sh` runs them with every other check, with
  or without a base merge ([What CI already ran](#what-ci-already-ran), #4364).
- **After the merge gate and after a resolved conflict,** `merged-suites.sh` runs them alone:
  `merged-base-suites`, after `merge-prepared`'s `sync-base` clean merge and its build of the
  merged head (`merged-build`, #4595), and before `verify` and the squash-merge (#4216), and
  `resolved-suites`. The rest of this list is about that script.
- **What matches.** A suite runs when the PR's own diff touches its `paths`, **or** when the
  merge brought in changes under them: the diff to the merged head from the head before the
  branch's first base merge (check-pr-ready's `merged_from`, read from the history) or from the
  prepared head (sync-base's `synced_from`). The globs and check
  names are verify's (`conductor pipeline verify-plan --paths`). When a listing fails, every
  suite runs. An entry that doesn't match is named as skipped in the step's context.
- **Environment.** A suite gets the same variables as [verify's commands](#verifys-stages-stages-flaky-and-output): the
  engine's are removed, except the ones `conductor queue pool run` needs. So a suite that takes a
  place in the pool its step already has counts on that place and starts at once (#4403).
- **A failure** names the failing tests (the `Failing tests:` line above).
  After `merge-prepared`'s base merge it ends with `prepare_again`
  (`failed_after_base`), with no fix attempt there: the PR is prepared again. A config error
  fails the step.
- **With [`checks_after_review = "quick"`](#a-quick-check-after-a-review-fix-checks_after_review)** (#4367)
  `merge-prepared` runs neither `merged-base-suites` nor `verify`. It runs the build stage
  (`verify-build`), waits for CI, and then runs what CI has no result for with
  `acceptance-checks.sh`: `wait-for-merged-results` waits for CI's results and `merged-checks` runs
  what is left (#4617), and `merged-suites` when a device check is left. Those
  count the files the merge brought in, so the incoming base's suites are covered. A failure is
  `failed_after_base`, as above.
- **A dirty worktree** stops the run before any suite runs. The refusal lists the files (up to
  10) and marks an untracked `<tracked file>-E`, `-e` or `.bak` as a likely `sed -i` backup
  (`lib-dirty-tree.sh`, #4142), as do the other refusals for uncommitted changes: sync-base,
  push-base-merge, acceptance-fix, post-verification (an error, not a stop) and the release
  checks. Nothing is deleted for you; the
  agent briefs with `can_commit: true` tell the agent to leave the worktree clean.
- **Time.** The step blocks the run while the suites run, `repeat` times each. Its `timeout` is
  5400 seconds; a repo whose suites take longer raises it in its copy of the workflow. A step that
  times out fails the run.

#### What CI already ran

Before `verify-acceptance`, a script runs every check of `verify.toml` that the PR needs, and the
agent gets the results instead of running suites itself (#4364). The steps are
`wait-for-acceptance-checks` and `acceptance-checks` in `prepare-merge`, and
`wait-for-fixed-checks` and `fixed-checks` after a fix (#4400): the first reads verify's record
and waits for CI, the second runs what is left with what the first gathered, and is skipped when
nothing is. With
[`checks_after_review = "quick"`](#a-quick-check-after-a-review-fix-checks_after_review) the same script runs as
`wait-for-approval-results` and `approval-checks` in `ci-at-approval` and as
`wait-for-merged-results` and `merged-checks` in `merge-prepared` (#4617), split the same way, where
it starts no agent and posts nothing itself. It needs conductor 0.44.0 or later.
With an older one that has `pipeline verify` (0.38.0), the step runs that instead, with a warning:
every stage in one go, the device stage too, with nothing skipped and without the files a base merge
brought in.

- **Which checks.** Verify's own, with verify's names, readers and limits, for the PR's paths and
  those a base merge brought in. `conductor pipeline acceptance-checks` decides and runs them. The
  first failing stage ends it.
- **What it skips.** Only a check that passed on exactly this commit, looked up in this order: one
  that verify recorded in the PR body
  ([below](#skipping-a-repeated-suite-at-merge-the-verified-sha)), one that an earlier step ran and
  passed (next point), or one that CI reports. A new commit or a base merge makes the first two
  worthless. When a base merge widened what a check covers, a pass with the narrower scope doesn't
  count either.
- **A `ran:` step CI failed** on this commit fails its check (conductor 0.53.3+, #4780), also when
  verify or an earlier step passed it on the machine, and also when its job isn't a required check:
  a job with a `ran:` step says that CI's result for that check counts. The check is reported as
  failed with CI's job and link, and the run goes on as for any failed check: the CI fix round in
  `ci-at-approval`, a failed verification in `prepare-merge`, a new prepare in `merge-prepared`. A
  job that was cancelled, or is still running, fails nothing: the pass on the machine then counts.
  A failing job without a `ran:` step that isn't required stays a note of `wait-for-pr-checks`. An
  older conductor lets verify's record go before CI's failure.
- **What an earlier step passed** (conductor 0.52.2+, #4706). Each of these steps keeps the checks it
  ran and passed, so `acceptance-checks` doesn't repeat what `approval-checks` ran on the same commit.
  - They are in the worktree's git directory, in `<git dir>/conductor-verify/<sha>/checks.json`, so
    another worktree never finds them. Each entry has the step and the run that did the work.
  - A pass is kept only when the tree had no changed or untracked file at the start and after the
    stage, and HEAD didn't move. It counts only on a clean tree, with the same scope, the same
    conductor version, `verify.toml`, pipeline scripts and base pin.
  - A failure removes the check's entry. A result that was itself reused or came from CI is never
    written, nor is one of a run by hand (no `CONDUCTOR_STEP` and `CONDUCTOR_WORKFLOW_RUN_ID`).
  - A stage in which the real conductor database changed keeps nothing, and `flaky tests` is kept
    only when no check of its stage failed.
- **PRs from forks** skip nothing that verify's record or CI reports: a fork can edit the PR body and
  its workflows. The same holds when the PR can't be read. What an earlier step in this worktree
  passed still counts.
- **Device checks** (the `device` stage) run in a step of their own, `merged-suites` (`fixed-suites`
  after a fix), which starts only when one is left
  ([A pool for a script step](#a-pool-for-a-script-step-step_pools)).
- **A failure** starts no agent. It is posted on the PR as a failed verification that names the
  failing tests. With `auto_fix` on, the run makes its one fix attempt ([One fix after a failed
  verification](../docs/workflow/verify-and-merge.md#one-fix-after-a-failed-verification));
  otherwise it stops.
- **The report** in the PR comment and in the agent's brief lists each check with its result, its
  commit and why it ran or was skipped (`passed in <step> on <sha>` for an earlier step's pass).
- **Without `.conductor/verify.toml`** the step does nothing, and the agent follows the recipe as
  before.
- **A release run** doesn't use this step. conductor-ai's `hook-release-ci` reads the same report
  for the release commit, after the push ([Release workflow](#release-workflow)).

**Telling the pipeline what CI ran.** A repo's workflows report it with two conventions. Without
them, whatever neither verify nor an earlier step passed on this commit runs on the machine.

1. **`ran:` steps.** Right after the step that runs a check, add a step named `ran: <check>`, where
   `<check>` is the name verify gives it (`cargo fmt`, `cargo clippy -p <crate>`,
   `conductor workflow validate`, `pipeline script tests`, a command's name in command mode,
   `test_when: <name>`):

   ```yaml
   - run: cargo fmt --all --check
     if: needs.changes.outputs.rust == 'true'
   - name: "ran: cargo fmt"
     if: needs.changes.outputs.rust == 'true'
     run: echo "ran on this commit"
   ```

   Quote the name, give the step the same `if:` as the check, and never `continue-on-error`. Several
   `ran:` steps may follow one check. A `ran:` step that succeeded is a pass. When it didn't run
   because the check before it failed, the check failed. When it is skipped, renamed or missing, the
   check runs on the machine. Only name a check the job really runs: nothing in the base can tell.
   A name verify doesn't have is never run or skipped by it, but its failure in CI fails the checks
   too (#4780). conductor-ai's CI has two of those, which its own release also reads:
   `cargo build --workspace` and `pipeline base tests` (#4368). A suite that a matrix
   job runs in parts (`run.sh --part ${{ matrix.part }}/N`) has its `ran:` step in the job that
   waits for the parts (`if: ${{ !cancelled() }}`), after a step that fails unless every part
   passed or was skipped, and with the parts' `if:`; conductor-ai's Pipeline Scripts and Pipeline
   Base do so (#4772).
2. **The `passed-tests` artifact,** for `cargo nextest` checks: `passed-tests.txt` and
   `failed-tests.txt`, one `<nextest binary ID> <test name>` per line. The machine lists its own
   tests and runs only those CI didn't pass, so a test that only this platform compiles still runs.
   A selected test in the failed list fails the check. An unreadable list proves nothing, and every
   test runs. conductor-ai makes the lists from nextest's JUnit output with
   `scripts/passed-tests.py`.
3. **The `ci-base` artifact,** optional: a file `ci-base` with the base commit CI merged the head
   with. The report names it.

**The wait.** When a check left to run has a `ran:` step or a test list in the checkout's workflows,
the wait step waits until CI has its result, at most 30 minutes (5 when the commit has no run at
all), and leaves the rest to the checks step, which runs it without waiting again. When nothing is
left the wait step ends the checks itself, with the same report and outputs. It still reads CI once
then, without waiting, for a `ran:` step that failed (#4780); the checkout's workflows have to
declare at least one. It waits for nothing else, and `merged-suites` never waits. CI's lists of tests are kept for the checks step in the
worktree's git dir (`conductor-acceptance-ci/`), which the next wait step clears. A checks step
that finds no usable evidence (a hand run, or the lists gone) reads verify's record and CI once,
without waiting. A step that runs the script without `SPLIT`, as the `approval-checks` and
`merged-checks` of a base older than 0.49.0 do and a run created before 0.45.1 does, waits and runs
in one step as before.

**What to remove from a `verify-recipe.md`.** An old recipe keeps working: the brief overrides its
suite instructions. To clean it up:

1. First move each suite that only the recipe names into `verify.toml` (`[commands]` or
   `[[test_when]]`). Otherwise nothing runs it: the agent only names it in its summary.
2. Then remove the suites to run, the instructions for reading their result from CI
   (`ci-check-result.sh`), and the `verified-sha.sh` calls.
3. Keep how to build the branch, how to exercise it, the data rules, and single tests that show a
   criterion.

**A recipe that refuses a PR (#4077).** A recipe can rule that verify-and-merge must not merge
some PRs. The agent then runs nothing else and returns `verified: false`, empty `checks` and
`refused.reason`, and `post-verification` posts a short "Refused" report and stops the run with
`refused: <reason>`. That is a decision, not a failure: no fix is tried, conductor shows the run's
`refused` field and never resumes it, and the queue hands a refused `prepare-merge` run's item off
(`handed_off` with the reason: not parked, nothing on needs-you, no `queue.item_parked`). For
example:

```markdown
## PRs verify-and-merge doesn't merge

A release ticket's PR into `release/*` is QA's to merge after TestFlight testing. For such a PR, run
nothing: return `verified: false`, empty `checks` and `refused.reason` "QA merges release ticket PRs
after TestFlight testing".
```

Use `refused` only for the recipe's own rule: a failed or unrunnable check stays `verified: false`
without it. For PRs the queue knows in advance, a
[`finish_on_approve`](#finishing-without-merging-queue-finish_on_approve) rule is cheaper: it hands
the item off without starting a run, and a recipe refusal still covers a run started by hand. It
needs this base's `post-verification.sh` and verify-acceptance brief and schema, and conductor
0.47.0 or later: an older conductor shows the refusal as a plain stop, and the queue parks it. In a
repo without `merge-prepared`, whose queue merges in one `verify-and-merge` run, the queue still
parks a refused item as a failed merge.

**Overrides.** An override of `merged-suites.sh` no longer affects `prepare-merge` or
`reverify-acceptance-fix`: their steps run `acceptance-checks.sh`. It still applies to
`merged-base-suites` and `resolved-suites`.

#### The proof of each criterion

The agent that writes a change lists the tests that prove each acceptance criterion of its issue. A
script checks the list, and `verify-acceptance` reads a listed test that passed instead of running
it again (#4365). It needs conductor 0.44.0 or later for the tests' results.

1. **The list.** `implement` and `implement-ticket` return `proof` in their output
   (`schemas/change-report.yaml`): each criterion in the issue's words, with its `tests` (`file` and
   `name`), or `no_test` with the reason. `complete-plan`, `address-reviews`, `fix-verify` and
   `fix-acceptance` return the whole list again when they add, rename or remove a listed test. The
   last one in the run counts.
2. **In the PR.** `pr-body.sh` shows it as `## Proof of the criteria`, with the same list as JSON in
   an HTML comment. `update-pr-smokes.sh` replaces it after a push that changed it. The section
   stays above `## Verification`.
3. **The states.** `acceptance-checks.sh` passes the listed tests to `conductor pipeline
   acceptance-checks --proof-tests`, which gives each a state on this commit, in both of its parts.
4. **The check.** The step `check-proof` in `prepare-merge` (`check-fixed-proof` after a fix)
   compares the list with the checklist under the issue's "Acceptance" heading. The agent gets the
   result as `proof_report`: criteria that aren't listed or are worded differently, listed ones the
   issue doesn't have, and each test with its state.
5. **The agent** judges whether each test shows what its criterion asks. The PR comment says in a
   "Proven by" column what each verdict rests on, a test it read or its own check, and names a test
   that passed without proving its criterion.

| State | Meaning | What the agent does |
| --- | --- | --- |
| `passed` | It ran on this commit and passed | Reads it, doesn't run it |
| `unclear` | Nothing says whether a suite that passed included it | Finds out from the project's setup, else runs that one test |
| `not_run` | It exists, and no suite ran it | Checks the criterion itself |
| `missing` | No such file or test on this commit | Checks the criterion itself |
| `unknown` | conductor couldn't look | Checks the criterion itself |
| `failed` | It ran on this commit and failed | Isn't started: the run goes on as after a failed check |

How closely a state can be told depends on the kind of test:

| Kind | `name` | `passed` when |
| --- | --- | --- |
| Rust | The module path as nextest prints it, or its end | CI's list of passed tests has it, or its crate's nextest check passed and `cargo nextest list` with the same filter selects it |
| Shell fixture, `.conductor/tests/test-*.sh` | The text of its `case_begin` | `pipeline script tests` passed and ran its file. A case the file skips can't be seen |
| Swift | The function | Never: the log of a passing run isn't kept. `unclear` when a test command passed |
| Any other file | The name as the file has it | Never, as Swift |

- **A PR without a list** is checked as before: the agent verifies every criterion itself. So is a PR
  from a fork, whose author can edit the list.
- **An issue without a checklist** is said in the report, and the agent takes its criteria from the
  text.
- **An older conductor** has no `--proof-tests`. `acceptance-checks.sh` leaves the option out and
  warns, and every state is `unknown`. The criteria are still compared.
- **Overrides.** A repo's own `implement` brief that never returns `proof` keeps working, and so does
  its own `verify-acceptance` brief: `proof`, `proven_by` and `test_gap` are all optional. A repo's
  own `pr-body.sh` keeps the section only if it prints it: `PR_BODY_SECTION=proof` asks for it alone,
  and `lib-criteria-proof.sh` has the functions.

#### Measurements a criterion asks for

Some criteria ask for a number, an output or a table in the PR, for example "the PR gives the time
before and after". The pipeline plans each one and checks for it before the PR opens, so the PR
doesn't reach the merge without it (#4522).

1. **The plan** returns `measurements` (`schemas/task-plan.yaml`, required): each such criterion in
   the issue's words, with its `command` and, for a before-and-after, both `commits`. It is `[]`
   when there is none. A criterion marked as a by-hand check is left out.
2. **implement** takes each one after its last code change and commit, and returns it in its
   change report's `measurements` (`schemas/change-report.yaml`): the criterion, the command, the
   commit, the `result` (the numbers, output or table) and, for a time, the 1-minute `load_avg`.
   Running these commands is the one exception to the developer context's *Commands not to run*.
3. **`check-measurements`** (`check-measurements.sh`, in `ticket-to-pr` after verify and before
   the push) compares the plan's list with the last list a later step returned, by the criterion's
   text with case and spacing ignored. When one is missing it emits `measurements_missing` and
   `missing_measurements`, the criteria one a line.
4. **`take-measurements`** runs once on that marker, with the missing names, and returns the whole
   list. There is no second retry.
5. **In the PR.** `pr-body.sh` writes `## Measurements`, above `## Proof of the criteria` and
   `## Verification`: per criterion the command, the commit, the load average and the result,
   then a line `No measurement for: <criterion> (the plan asked for it).` for each planned one
   that is still missing. The PR opens and the run goes on either way. The section is left out
   when the plan lists none and no step took one.
6. **`verify-acceptance`** reads the section as evidence. When commits after an entry's changed
   the measured code, it takes the measurement again if the command runs in under 10 minutes, and
   otherwise says at which commit the numbers were taken. A "No measurement for:" line is no
   evidence.

- **Only `ticket-to-pr`** checks: `quick-fix-pr` has no plan. A `measurements` list another
  workflow's agent returns still shows in its PR body, since `pr-body.sh` is shared.
- **Overrides.** A repo's own `plan` brief or schema without `measurements` keeps working: a
  missing list counts as empty, and the PR has no section. A repo's own `pr-body.sh` keeps the
  section only if it prints it: `PR_BODY_SECTION=measurements` asks for it alone, and
  `lib-measurements.sh` has the functions.

#### What an agent says needs a person

An agent that changes code can say that something needs a person: something outside its worktree
that it changed and couldn't undo (a branch it pushed by mistake that a repository rule won't let
it delete), or that only the owner can do. The PR shows it, and a person is asked about it at the
merge gate (#4785).

1. **The list.** The change report (`schemas/change-report.yaml`) has an optional `needs_person`:
   `[{"what": "Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository
   rule refuses my delete.", "command": "git push origin --delete release/0.22.2"}]`. `what` says
   what to do and why; `command` is optional. A report without the list, or with an empty one,
   works as before. Each brief that returns the report (implement, implement-ticket, complete-plan,
   take-measurements, address-reviews, fix-verify) says when to use it: not for doubts about the
   code, open questions or what the agent didn't test, which have their own places.
2. **The section.** `pr-body.sh` writes `## Needs a person`, above `## Measurements`, from the
   entries of every change report of the run: each `what` on one line, its command as inline code
   on the next. The same entry (the same `what`, with case, spacing and a trailing full stop
   ignored) is listed once, the first time it came. A hidden `<!-- conductor:needs-person … -->`
   line carries the entries as base64 JSON. A later fix round (`update-pr-smokes.sh`, after the
   push of iterate-pr and quick-fix-pr) adds its new entries to those in the body and leaves the
   section as it is when there is none. The section is left out without an entry. It goes through
   the private-name check with the rest of the description. A line break in the text becomes a
   space, and `<`, `<!--` and `-->` are defused, so an entry can't start a heading, a code block,
   an HTML comment or a section of its own.
3. **The step.** prepare-merge's `needs-person` step (`needs-person.sh`, just before `merge-gate`)
   reads the section and the PR's comments, and emits the entries that no trusted comment
   (`lib-trusted-review.sh`: a member's, or a bot's of `TRUSTED_REVIEW_BOTS`) has approved. It
   fails the run when the PR or its comments can't be read, and reads nothing in a dry run.
4. **The gate.** `merge-gate.sh` asks a person when there is such an entry, in the one gate that
   covers its other reasons, and lists them after the criteria:
   ```markdown
   **An agent says these need a person:**
   - Delete the branch release/0.22.2 on GitHub. I pushed it by mistake, and a repository rule refuses my delete.
     `git push origin --delete release/0.22.2`

   Approve when they are dealt with, or can wait.
   ```
   It emits the shown entries as `asked_needs_person`. The gate is a merge gate like any other: it
   shows in Needs You, the apps and the notifications, and there is no new kind of request. Only a
   person may answer it, in every watch mode, as for a criterion only a person can check;
   `agent_may` says "it has 1 entry an agent says needs a person".
5. **The approval.** `record-gate-answer.sh` (`ASKED_NEEDS_PERSON`) lists the entries in the
   approval comment and records their keys in a hidden
   `<!-- conductor:needs-person-approved … -->` line. An entry is matched by its `what`, not by a
   commit, so a later commit or a second merge preparation doesn't ask about it again; a new entry
   is asked about. A rejection records no approval.

- **Never run.** No script runs a `command`. It is only shown, as text.
- **Overrides.** A repo's own `pr-body.sh` that doesn't print the section (`PR_BODY_SECTION=needs_person`
  asks for it alone) has none at the first push; `update-pr-smokes.sh` adds a later round's
  entries. A repo's own briefs that never return the list keep working, with no section and no
  question. `lib-needs-person.sh` has the functions.
- **Why shell and jq.** The entry model and the approval match are jq in `lib-needs-person.sh`, as
  `lib-measurements.sh` does it, and not a `conductor pipeline` command or a Python module: the
  scripts then work with the conductor a repo already has (a new subcommand would need a
  `min_conductor` raise), and the logic is a few small functions over JSON that the scripts
  already handle. The Rust side only reads the approval's effect (`asked_needs_person`).
- **An older conductor** (before 0.54.0) doesn't read `asked_needs_person`: it still lets only a
  person answer a gate that also has a criterion for a person or only asks for a confirmation, but
  not one whose other reason is a withheld review or a test finding.

#### Skipping a repeated suite at merge: the verified SHA

`acceptance-checks` skips a check that verify ran on the very commit being merged. This is the
record it reads, and the helper a recipe or script can use itself (#4022).

- **What verify records.** `verify.sh`'s structured output has `tested_sha`: the HEAD it ran on,
  when the tracked files were clean at the start (untracked files don't count) and HEAD hadn't
  moved by the end; otherwise `""`, so it never claims a commit it didn't test.
- **What the PR body shows.** When the last passing verify recorded one, `## Verification` starts
  ``The verify step passed at `<full sha>`:`` (``Verified at `<sha>`.`` when only skips are
  listed) and ends with two HTML comments, which GitHub doesn't render:

  ```markdown
  <!-- conductor:verified-sha 0123456789abcdef0123456789abcdef01234567 -->
  <!-- conductor:verified-passed ["cargo nextest -p conductor-core","test_when: ui-tests"] -->
  ```

  The second is the JSON list of the checks that **passed** on that commit (`>` and `--` are
  written as `\u003e` and `-\u002d`, which any JSON reader turns back). A skipped
  `[[test_when]]` entry is listed for people in the section but not here. A verify without a
  `tested_sha` (an older base, a dirty tree) writes the section as before, with no comments.
- **Commits after verify.** fmt-fix and `hook-before-push` can commit after verify in
  the same run. The section is written for the head being pushed (`PR_BODY_HEAD`, which
  `pr-body.sh` sets from git), and when that isn't the tested commit it says so: ``Commits
  followed it: `<head>`, the head this section was written for, was not verified.`` The record
  still names the tested commit, so it won't match the pushed head.
- **When it is refreshed.** `ticket-to-pr` writes it when it opens the PR. After each
  `iterate-pr` and `quick-fix-pr` push, `update-pr-smokes.sh` rewrites it from the latest verify,
  in the same body edit as `## Smokes`; a round whose verify recorded no commit leaves it as it
  was. When `verify-at-approval.wf` or `verify-at-approval-review.wf` runs the device stage and
  has nothing to push, its `record-verified-head` step runs `update-pr-smokes.sh` with
  `ONLY_PR_HEAD=true` (#4412): it rewrites the section only when verify tested exactly this
  checkout's HEAD, that is the PR's head on GitHub, and no tracked file has changes, so
  `prepare-merge`'s `acceptance-checks` skips the checks that pass passed; otherwise it leaves
  the whole body as it is. A base merge (merge-prepared's `sync-base`, the queue's base check)
  doesn't rewrite it, and the merge commit never equals the recorded SHA.
- **Reading it: `verified-sha.sh`.** A base script; needs `jq`, and `gh` for `--pr`. A repo
  that pins the base has no copy under `.conductor/scripts/`: the script is in the base cache.
  In a repo without `.conductor/verify.toml`, `verify-and-merge` gives `verify-acceptance` its full
  path (`acceptance-checks`' `verified_sha_script`), so a `verify-recipe.md` just names
  `verified-sha.sh`. Run from this
  repository, or a repo with its own copy:

  ```bash
  .conductor/scripts/verified-sha.sh --pr "$PR_NUMBER" --head "$(git rev-parse HEAD)" \
    --check "test_when: ui-tests"
  # {"verified_sha":"0123…","head":"0123…","match":true,"trusted":true,"passed":["test_when: ui-tests"],"checks":{"test_when: ui-tests":true},"skip":true}
  ```

  `--pr N` reads the body, `headRefOid` and `isCrossRepository` with gh, `--body-file F` (`-`: stdin) reads a saved
  body. `--head` is the commit being merged (default: the PR's `headRefOid`, else the checkout's
  HEAD); after a local base merge pass the merge commit, never the PR's head. `--check NAME`
  (repeatable) names a check as verify does. It reads the comments only from inside
  `## Verification` (to the next `## ` heading or Closes line), and none when the body has more
  than one such heading. Exit status: **0** when `skip` is true, **1** when it isn't (no record,
  a different head, a check not listed as passed, or a PR from a fork), **2** on a usage, gh or
  git error (reason on stderr, no JSON).
- **How far to trust it.** The record is not authenticated: anyone who can edit the PR body can
  write it, so it is only a hint for PRs whose authors you trust. `--pr` never skips on a PR
  from a fork; `--body-file` can't tell where a body came from. Don't use the skip for a check
  that has to hold against the PR's author.
- **The skip rule.** Skip a check only when the recorded SHA equals the head being merged **and**
  the check is listed as passed. Anything else (no record, a later push, a base merge, a check
  that was skipped or isn't listed) runs it. In a `verify-recipe.md`: run `verified-sha.sh` with
  `--pr` and the suite's check name; on exit 0 record the check as passed (`passed on <sha> in verify`)
  without running it, otherwise run it.

`pr-body --section verification` needs conductor 0.34.1 or later. With an older conductor
`## Verification` stays as the PR opened it, without a recorded SHA, so the helper never skips.

#### More test declarations for the removed-tests check: `[[test_pattern]]`

review-pr lists the tests a PR removes or flips ([Removed and flipped tests](#removed-and-flipped-tests)).
It recognises Rust, Swift and JS/TS tests itself; a repo adds its own test declarations with
`[[test_pattern]]` entries (#3986):

```toml
# .conductor/verify.toml
[[test_pattern]]
paths = ["**/*.kt"]
pattern = '^\s*@Test\s+fun\s+(\w+)'

[[test_pattern]]
paths = ["spec/**"]
pattern = '^\s*it\s+"([^"]+)"'
```

- `paths` are globs on the repo-relative path, matched by the [path glob rule](#path-globs). A changed file that
  matches one is read on both sides of the PR, even when its language isn't a built-in one.
- `pattern` is a regex (Rust's `regex` syntax, ASCII classes) matched against each line; its first
  capture group that matched is the test name. Use a TOML literal string (`'…'`) so backslashes
  stay as written.
- The entries add to the built-in patterns; they never replace them.
- **Errors.** An entry without `paths` (or with an empty array), without `pattern`, with an empty
  pattern, a regex that doesn't compile or has no capture group, an unknown key, or an empty or
  absolute path is a config error naming the line.

The check reads the entries from the **base branch's** `verify.toml`
(`git show origin/<base>:.conductor/verify.toml`), never from the PR's, so a PR can't change the
patterns to hide its own removals: a new pattern takes effect once it is merged. An invalid config
on the base branch is reported to the reviewer, and the built-in patterns still run. The table
needs conductor 0.34.0 or later: an older `pipeline verify-config` rejects it as an unknown table.

#### Checks the fixer runs: `[fix]`

When verify fails, `fix-verify` fixes the failures and verify runs again. By default the fixer
also runs, once after its edits and before it commits, the narrowest command that reproduces
each failure it fixed, and fixes what that shows (#3990). A fix that breaks the build or misses
a lint error is then caught by the fixer, not by another full verify round that can stop the run.
`verify.sh` builds the list from this file and emits it as `fix_checks`, which fix-verify's
brief shows the agent as the commands it may run:

- **Command mode:** the `build` command for a compile error; each `lint` command for a lint
  error, limited to the changed files where the tool allows it; each `test` command for a failing
  test, narrowed to that one test, and skipped when the runner can't select one. A key that is
  not set lists nothing.
- **Cargo mode:** `cargo build`; the clippy command verify runs,
  `cargo clippy -p <crate> --all-targets [clippy_args] -- -D warnings`; and
  `cargo nextest run -p <crate> <features> <test name>`, with each `[features]` crate's
  `--features` listed.

The brief also limits what the fixer changes for a test failure (#4079). A failure that looks
like a flake is rerun once on the unchanged tree before any edit, when a listed test command can
run that test; if it passes, the fixer commits nothing for it and names it as a suspected flake.
Shared test code (helpers, fixtures, base classes that other tests use) is edited only when a
listed test command can run the tests that use it more narrowly than the full suite, and the
fixer then runs them. Otherwise it fixes the failing test locally, or commits nothing for that
failure, says why, and leaves it to verify and a person. Compile and lint errors may still be
fixed in any file. A repo whose test kind has no listed command, such as UI tests in command
mode, gets no rerun and no shared-code edits for those failures.

The full test suite, formatters (`fmt-fix` runs after the fixer), `[[test_when]]` suites,
workflow validation, the smokes and the pipeline script tests are never listed: verify still
runs every check after the fixer. The listed commands are an exception to the developer
context's *Commands not to run*. A command holding a double-brace placeholder would be
substituted again in the brief, so avoid one there.

The table is mode-neutral. To turn the checks off, for a build too slow to run in each fix
round, set:

```toml
# .conductor/verify.toml
[fix]
run_checks = false
```

The fixer then runs nothing, as before. A repo without `[fix]` gets the default with any
conductor, but writing the table needs conductor 0.34.0 or later: an older
`pipeline verify-config` rejects it as an unknown table, so add it after upgrading. A repo whose
own `verify.sh` or `verify.wf` emits no `fix_checks` keeps the old behaviour.

#### Warm probes for verify-acceptance: `[acceptance] probe_copy`

To prove some criteria, `verify-acceptance` builds a tree other than HEAD's: one with a compile
error inserted, a fix reverted to show the "before" case, or an older commit. It must leave its
own worktree clean, so it runs such a probe in a second tree. A fresh tree has no build output,
so each probe used to compile the whole project, competing for CPU with every other verify on
the machine (#4194). `probe_copy` lists the build output the agent clones into the probe first,
where the file system can clone:

```toml
# .conductor/verify.toml
[acceptance]
probe_copy = ["target"]
```

The brief's procedure for a probe:

1. Build HEAD in the PR's worktree (verify-acceptance does that first anyway).
2. `git worktree add --detach` the probe under `$TMPDIR`. A worktree shares the object store, so
   it costs far less than a clone, and `--detach` creates no branch.
3. Run `.conductor/scripts/probe-copy.sh <worktree> <probe>` (#4563), before the probe's first
   build and before any change. It clones each listed path that exists to the same relative path
   in the probe, as described below, and the agent runs no `cp` of its own.
4. Make the change in the probe, then build and run there.
5. `git worktree remove --force` the probe, `rm -rf` its temp folder and `git worktree prune`,
   even after a failure.

It copies rather than shares. Pointing the probe's build at the worktree's folders (a
`CARGO_TARGET_DIR` or DerivedData path aimed there) would let a probe build of the changed tree
overwrite the worktree's binaries, which verify and the agent's other checks then run.

It copies only by clone. On APFS `cp -c` clones each file, so even a large `target/` copies in
seconds and takes no space until either side writes; on a Linux file system with reflinks (btrfs,
XFS) `cp --reflink=always` does the same. On one without them (ext4) a copy would be a full one:
a 47 GB `target/` took about 20 minutes and brought the disk from 58 GB free to 6 GB (#4563). So `probe-copy.sh` first
clones one small file of its own from the worktree's root into the probe's (`cp -c` on macOS,
`cp --reflink=always` elsewhere) and removes both:

- **It cloned:** each listed path is copied with `cp -c -R -p` on macOS or
  `cp -R -p --reflink=always` elsewhere, and a `probe-copy: <path> cloned` line says so. A copy
  that fails partway (say the path is on another mount) is removed from the probe, and that path
  builds from nothing there.
- **It didn't** (the file system can't clone, or `cp` doesn't know the option): nothing is
  copied, `probe-copy: <path> not copied: this file system can't clone, so the probe builds from
  nothing` is printed for each path, and the script exits 0. It never falls back to a full copy.

So the setting is safe on every file system: where it can't clone, the probe builds from nothing,
as in a repo without the setting. A `verify.toml` it can't read makes the script exit 1, and the
agent then copies nothing.

The agent gets no `CONDUCTOR_PIPELINE_BASE`, and in a repo that pins the base the script is only
in the base cache. So the script steps that run just before `verify-acceptance` emit its path as
`probe_copy_script`: `check-proof.sh` (prepare-merge and reverify-acceptance-fix) and
`merged-suites.sh` (reverify-resolved-base), as `verified_sha_script` is passed. The brief runs
`bash {{probe_copy_script}} "$(pwd)" "$probe"`; without the output (a run on an older base) it
copies nothing.

`-p` keeps the copied output's modification times. Cargo decides whether a path crate's output
is fresh by comparing those times with its sources, and the probe's sources are freshly checked
out, so newer: the repo's own crates rebuild in the probe, and everything built from outside the
checkout (registry and git dependencies) is reused. That never leaves stale output, even for a
crate the probe checks out at another revision. In conductor-ai that means the workspace crates
rebuild and its registry dependencies don't. `.conductor/tests/test-probe-copy.sh` runs
`probe-copy.sh` itself on a fixture: a cold build compiles 6 crates, and a probe warmed by a clone
only the edited one. Stand-in `cp` commands first on `PATH` cover a file system that can't clone
(a cold probe build), a clone that fails partway, and a clone where the test's own file system
can't make one.

Each entry is a path relative to the repo root: a folder or a file, not empty, absolute, `.`,
under `..`, a glob, or `.git`. A trailing `/` is dropped. A listed path missing from the worktree
(nothing built yet) is skipped. A repo without the table copies nothing, and its probes build
from nothing, as before.

The table is mode-neutral, so a `[commands]` repo can list its own output, such as an iOS
repo's DerivedData folder when its build scripts keep it inside the checkout. A DerivedData
folder outside the checkout, or a shared compiler cache such as sccache, is the repo's own
build configuration, not this table's.

A repo without `[acceptance]` works with any conductor, but writing the table needs conductor
0.37.3 or later: an older `pipeline verify-config` rejects it as an unknown table, so add it
after upgrading.

`clippy_args` matches a CI that runs clippy with features (runkon's runs `--all-features`): the
flags go to clippy only, because `[features]` is what reaches nextest. Without it every clippy
command is unchanged.

The crate directories always come from `cargo metadata`, so a crate whose directory isn't its
name still maps its changed files; `crates` only picks which members are checked (a name that
isn't a member is an error). If `cargo metadata` fails, a configured `crates` list falls back
to directory = name with a warning, and with no list verify fails closed. conductor-ai's
`verify.toml` reproduces its own behaviour: its six crates,
`conductor-core` with `test-helpers`, `cargo run` as the conductor, `conductor-core/templates`
and the `.conductor/`, `pipeline/` and `.config/` path mappings.

`[path_crates]` covers tests that read repo files outside any crate. conductor-ai's
`replaceable_verify.rs` loads the real `.conductor/workflows/verify.wf`, and a PR that changed
only that file passed verify and failed CI (#3604), because verify runs a crate's tests only
when a file inside the crate changes. A key is a path relative to the repo root and must be
quoted; it matches that path or anything under it (`".conductor/"` and `".conductor"` are the
same, and neither matches `.conductorx/`), and it may name one file. When a changed file matches,
verify adds the listed crates to its per-crate set, so they get nextest (with their `[features]`),
the flaky rerun and clippy as for a Rust change, and the diff no longer skips the checks.
analyze-lint adds them to its scoped clippy runs; when no crate changed it still lints the whole
workspace. Every crate listed must be a checked crate: a non-member, or a member that `crates`
leaves out, is an error naming the file and the crate. The cost is those crates' tests on every
matching change. conductor-ai maps `.conductor/` and `pipeline/` to `conductor-core` and
`conductor-cli`, which adds about 1–3 minutes to a `.conductor/`-only PR, and `.config/`, whose
`nextest.toml` limits every test's time, to all six crates. Without the table,
crate selection is unchanged.

`[path_tests]` (#4204, conductor 0.39.0 or later) is the narrower form: a path maps to a
[nextest filter expression](https://nexte.st/docs/filtersets/) per crate, for the few tests that
read it, instead of to the crates' whole suites. The key follows the `[path_crates]` rules
(quoted, repo-relative, matches the path or anything under it); the value is an inline table, or
a `[path_tests."<path>"]` sub-table, of crate name to a non-empty filter string:

```toml
# .conductor/verify.toml
[path_tests]
".conductor/" = { core = "test(/^workflow::tests::replaceable_verify::/)", cli = "binary(cli_tests) & test(=reads_the_base)" }
```

A crate selected **only** through `[path_tests]` matches runs `cargo nextest run --workspace -E
'package(<crate>) & (<filter>)'` (with the workspace features, below) and no clippy, since none of its code changed; when several
matched keys name the same crate their filters are joined as `(a) | (b)`. Anything else that
selects the crate runs its whole suite and clippy as before: a changed file inside it,
`Cargo.toml` or `Cargo.lock`, a `[path_crates]` match, an unknown diff or `VERIFY_CRATES`. So a
PR that changes a pipeline script and one Rust file in `core` runs `core` whole and `cli`
filtered. A filtered run uses `--no-tests=fail`, so a filter that selects no test (a renamed or
deleted test) fails the crate's check with "the [path_tests] filter matched no tests" instead of
passing with nothing run. The check keeps its name, `cargo nextest -p <crate>`, and its summary
ends `(filtered: -E '<filter>')`, which the PR's Verification list shows. The flaky rerun skips a
filtered crate. A key that is in both `[path_crates]` and `[path_tests]` is an error (keep it in
one), as is a crate that isn't checked, and the table is cargo-only. Unit tests in a library run
in the library's test binary, so filter them by module path (`test(/^queue::check::tests::/)`);
an integration test file is `binary(<file stem>)`, and one that is a module of a test program
(`tests/<program>/main.rs`) is `binary(<program>) & test(/^<module>::/)`. To find a repo's tests that read a path,
search the crates for `include_str!`/`include_bytes!` paths holding it and for
`CARGO_MANIFEST_DIR` paths that go up to the repo root and into it; a test the filter misses is a
test a change under that path no longer runs. A conductor older than 0.39.0 rejects the table as
unknown, so turn it on only once every machine that runs verify has 0.39.0. conductor-ai's own
list is in its `verify.toml`, commented out until then.

`[review]` decides which changed files set `has_code_changes` (all the code reviewers) and
`has_security_changes` (the security reviewer) in review-pr. Each list **replaces** its default
rather than adding to it, so a Swift repo doesn't get `.rs` or `Cargo.lock` as code; a repo that
wants both lists both. `code_extensions` entries are extensions without the dot (`tar.gz` is
allowed, `.swift` and `*.swift` are errors) and match the end of the path, case-sensitively;
`code_names` entries are file names without a directory and match in any directory. An empty
array means none. The config doesn't change the other rules: `*.sh` outside `docs/` and
everything under `.githooks/` are always code, `.github/workflows/*` and
`.github/actions/*/action.yml` files get only the security review, and `.conductor/` (unless
`include_conductor`), `docs/`, the rest of `.github/` and root `*.md` files are never code. With `pick_reviewers_from = "full-diff"`, an
incremental review (`scope = incremental`) still decides from the whole PR diff, so a review
after a docs-only push runs the code reviewers again: more reviewer runs, in exchange for not
skipping them when the code changed earlier in the PR. Only `detect-file-types.sh` reads it;
`detect-workflow-changes.sh` keeps following the review's scope. Without the table nothing
changes.

Because `[review]` decides which reviewers run, a PR that changes it is a review-pipeline change
(#4082): its review carries the [self-review notice](#the-self-review-notice-in-an-overriding-submit-reviewsh)
and withholds the approval, so a person signs off. Only the `[review]` table counts: the notice
reads `verify.toml` at the merge base and at HEAD with `git show` and compares the parsed tables
with python3's `tomllib`, so an edit to the rest of the file (`[path_tests]`, `[features]`,
`[stages]`, `templates`, ...) needs no sign-off. A file missing on one side counts as an empty
table. When the comparison can't run (no python3 3.11 or later, a file that doesn't parse), the
file counts as changed and the notice gives the reason.

`include_conductor = true` (a bare TOML bool) drops the `.conductor/` skip, so a change to
`.conductor/scripts/x.py` or a `.wf` file is classified like any other file: by the lists in the
default mode, by the deny lists in deny-list mode. Without it, only `*.sh` files under
`.conductor/` count as code.

`files_are_code = "unless-listed"` (#3664)
turns the classification around for a repo where almost every file is code. Every changed file
is code unless it ends in `.<ext>` for an entry of `not_code_extensions` (extensions without the
dot, as for `code_extensions`) or matches a `not_code_globs` pattern. A deny always wins, over
the `*.sh` and `.githooks/` rules too. Everything else is code: CI files get all the code
reviewers, not just the security review, and `docs/`, `.github/` and root `*.md` files are code
unless a deny list says otherwise. The globs follow the [path glob rule](#path-globs): `docs/**`
is everything under `docs/`, and `**/*.xcassets/**` is any asset catalog. One
`conductor pipeline changed` call matches them; when it fails, every file counts as code, the code
reviewers run and the context names the error. Since base 0.37.2 (#4066): before, a bash
`[[ == ]]` pattern matched them, where `*` also matched `/` and a pattern matched at any depth.
Write `docs/**` for `docs/*` and a leading `**/` for any depth (`**/*.xcassets/**` for
`*.xcassets/**`).

**Check your `not_code_globs` when you move to this base.** An unchanged pattern can now match
fewer files, which then count as code, or more files, which **stop getting code review**. It can
match more in these cases:

- A trailing `/` now means `/**`: `vendor/` matched no file before and now matches everything
  under `vendor/`.
- A leading `**/` now matches at the repo root too: `**/*.md` now matches `NOTES.md`.
- `/**/` now matches zero folders too: `a/**/b` now matches `a/b`.
- Brackets are now literal: `app/[id]/**` now matches the files under the folder named `[id]`.

`not_code_*` without
`files_are_code = "unless-listed"`, or `code_extensions` / `code_names` with it, is a config error, which
runs the code reviewers on the full diff and names the error. A downstream iOS repo's config:

```toml
# .conductor/verify.toml
[review]
files_are_code = "unless-listed"
include_conductor = true
pick_reviewers_from = "full-diff"
not_code_extensions = ["md", "png", "jpg", "jpeg", "gif", "heic", "webp", "svg", "pdf", "mov", "mp4"]
not_code_globs = ["docs/**", "**/*.xcassets/**"]
```

The classifier reads `verify.toml` on every run, so an override that re-runs it (a
`submit-review.sh` that lists the skipped reviewers, say) gets the same settings without a
change. It must find it with `lib_path detect-file-types.sh`, not
`$(dirname "${BASH_SOURCE[0]}")/detect-file-types.sh`, which no longer exists once the repo
deletes its own copy.

A change to `verify.toml` or `pipeline.toml` counts as a pipeline change (#3578), because either
can change how validate and the smokes run: `detect-workflow-changes.sh` reports
`has_workflow_changes` (Workflow Validation and the Workflow Semantics reviewer run), and verify
runs `conductor workflow validate`. Neither change runs smokes; those follow changed `.wf` and
`.wft` files.

The file is TOML, parsed and validated by `conductor pipeline verify-config` (#3705), which
`vc_load` in `lib-verify-config.sh` runs and whose `--format sh` output (the `VC_*` shell
assignments, single-quoted) it evals; `--format json` prints the same settings for other
callers, and `--file` or `--repo DIR` picks the file. It replaced an awk parser of a TOML
subset, so dotted keys, multi-line strings where a string fits and the rest of TOML now parse,
and the values the scripts see are unchanged. An unknown key or table, a value of the wrong
type, an array element that isn't a string, a value holding a tab or newline, a TOML syntax
error (an unclosed array, a duplicate key or table, an unquoted value) or a broken rule (an
element `--` in `clippy_args`, a `[smoke_inputs]` entry that isn't `k=v`, a `[path_crates]`
or `[path_tests]` crate that `crates` leaves out, a key in both `[path_crates]` and
`[path_tests]`, an empty `[path_tests]` filter, `[commands]` with a cargo-only key, the `[review]` mode
combinations, an incomplete `[prebuild]`) is an error naming the file and line; it is never
ignored. Without the file `vc_load` runs nothing.

`vc_load` runs the subcommand with `VERIFY_CONFIG_CONDUCTOR` (word-split) when it is set, else
with `conductor`, which in a workflow script step is the running binary. It never runs the
file's own `conductor` key to parse the file (a PR can edit that file, and the detect scripts
load it during review); that key only sets `VC_CONDUCTOR`. It needs conductor 0.29.0 or
later: with an older one `vc_load` fails with a message that says so (`` … has no `pipeline
verify-config` (conductor older than 0.29.0) … ``), never with empty values, and a command that
can't run fails the same way. `VERIFY_CONFIG_CONDUCTOR_FALLBACK`, a space-separated list of
conductor binaries, is empty by default; when the caller sets it and `VERIFY_CONFIG_CONDUCTOR`
is unset, those binaries are tried before failing. The scripts never pick a build of the
checkout themselves, because it is built from the PR's own code (#3755). The base sets
`min_conductor` from 0.29.0 on. The fixture tests stub `conductor` and `cargo`,
so `.conductor/tests/run.sh` resolves a real binary once (the
caller's `VERIFY_CONFIG_CONDUCTOR`, else in conductor-ai `cargo build --bin conductor`, else the
installed `conductor`) and exports it as `VERIFY_CONFIG_CONDUCTOR`; a repo whose own fixture
tests load a `verify.toml` needs conductor 0.29.0 or later on its CI's `PATH`
([below](#running-the-repos-fixture-tests-in-ci)).

Which checks verify runs is decided by conductor-verify's `pipeline::verify_plan` (#3706), which
`conductor pipeline verify` calls in-process (#4114) and `conductor pipeline verify-plan` prints
for other callers. It reads the diff against the merge base
with `--base` (default `$FEATURE_BASE_BRANCH`, else `main`) plus the untracked files, or
`--paths FILE` (`-` for stdin), loads `verify.toml` (`--file`), resolves the crates with
`cargo metadata` (none in command mode) and the workflow call lines of
`.conductor/workflows/*.wf`, and prints one JSON object:

| Field | Meaning |
|---|---|
| `skip` | the message when nothing needs checking (verify passes with it), else `null` |
| `unknown_diff` | git could not list the changed files: every crate, validate, the script tests and the commands run, and the smokes are recorded as not run |
| `command_mode`, `build` | `[commands]` is configured; cargo mode and not skipped (the build stage and fmt run) |
| `crates`, `all_crates` | the crates to test and lint, and every checked crate |
| `validate` | `workflow validate --all` runs |
| `smoke`, `smokes`, `smoke_skips` | a workflow or template changed; the workflows to smoke with their reason (`changed`, `calls X, which …`), and templates with no workflow |
| `script_tests`, `commands` | `.conductor/tests/run.sh` runs; command mode's commands run |
| `merge_base`, `changed`, `warnings` | the diff's merge base, the changed paths, and the warnings it also printed on stderr |

Path rules are plain prefix and suffix tests, so a templates directory with regex
metacharacters in its name matches only literally. `--smokes-only` prints just `smokes` and
`smoke_skips` (smoke-workflows.sh uses it when it gets paths on stdin instead of verify's
`SMOKE_PLAN`). It also passes each `k=v` line of the env var `SMOKE_INPUTS` as `--input` to
every smoke, after the `[smoke_inputs]` rows; a key those rows set for the workflow keeps their
value. A config or crate error exits 1 with the message; a failed diff exits 0 with
`unknown_diff`. `VERIFY_CRATES` still replaces the crate list (the plan then reads no diff).

#### Load verify-acceptance adds

Other runs share the machine, so `verify-acceptance` caps the load it adds for a criterion that
asks for a result under load (#4230). Before starting any process as load, it reads the 1-minute
load average and the core count, and adds load only while the average is under 2× the core
count, one process at a time, counting what other runs already put there. It stops every process
it started, load or probe, before it reports, and says so in its result. A criterion that needs
more load than that, or an idle machine while other runs are active, is `needs_person`, with the
load it saw and what a person should run, so the run stops at the person gate instead of
failing. There is no new status and no setting. The ticket guide's *Timing and load* section
says how to write such criteria, and the ready check holds a ticket that doesn't. A repo that
overrides `verify-acceptance.md` or `assess-ticket-readiness.md` should add the rule to its copy.

#### Verify's stages: `[stages]`, `[flaky]` and `[output]`

Verify's checks are grouped into four stages (#4114), and `conductor pipeline verify --stage
<stage>` runs one of them. Each check belongs to exactly one stage:

| Stage | Cargo mode | Command mode |
|---|---|---|
| `build` | `test targets compile`, `pending snapshots`, `cargo build` (see below), `conductor workflow validate` | `build`, validate |
| `lint` | `cargo fmt`, `cargo clippy -p <crate>` | each `lint` command |
| `test` | `cargo nextest -p <crate>` (one call per crate), `flaky tests`, `[[test_when]]`, `workflow smokes`, `pipeline script tests` | each `test` command, `[[test_when]]`, smokes, script tests |
| `device` | `[[test_when]]` with `stage = "device"` | each `device` command, those `[[test_when]]` entries |

**Only the affected fixture files (#4275).** `pipeline script tests` passes `run.sh` the
`.conductor/tests/test-*.sh` files the change can affect, found by a static scan of the test files
(and of `.conductor/scripts/` for `source` lines) each time it runs, with no hand-kept list. A
downstream repo gets the same selection over its own `.conductor/tests`. Each changed path under
`.conductor/` or `pipeline/` maps to test files; other paths are ignored:

- a test file selects itself;
- a fixture under `.conductor/tests/fixtures/` selects the tests that name it or a directory
  above it (`fixtures/release`);
- a script selects the tests that reference it, with or without its ending, through `$SCRIPTS/`,
  `run_script`, `lib_path` or `.conductor/scripts/`, and, through one level of `source`, the
  tests that reference a script that sources it (a comment line is not a `source`);
- any other file (a workflow, agent, prompt, schema, `pipeline/base.toml`, …) selects the tests
  that name its file name or its path.

It runs every file instead when the diff is unknown, when `.conductor/tests/lib.sh`,
`.conductor/tests/run.sh` or the scan itself (`verify_run/script_select.rs`) changed, or when a
changed path under `.conductor/` or `pipeline/` maps to no test file: a change that maps to
nothing can't skip tests. The check's summary follows run.sh's own line with the selection, `N
of M files: <changed> → <test files>` or `all: <reason>`, and the job count. Unless `RUN_JOBS`
is already set, verify sets it to the CPU count divided by the size the `compute` pool has when
verify starts (at least 2 jobs), so with 2 places on 12 cores two suites run 6 jobs each. That is
the size `conductor queue pool list` shows: the live one, set with `conductor queue pool set`, while
it lasts, else the one from `config.toml` `[queue.pools]`, else 2. A live size of 0, which holds the
pool, counts as 1. Verify only reads the database. Without one it uses the config's size.
When it can't read the database, it uses that size too and says why after the job count. CI's
`Pipeline Scripts` job, a release's `local_suite` (`release-test-suite.sh`) and a hand `run.sh`
still run every file.

`test targets compile` (`cargo test --workspace --no-run`) and `pending snapshots` (one `cargo
test --workspace --test <bin> …` of the test binaries with tracked insta snapshots, then a look
for `*.snap.new`) are the checks precheck-tests.sh ran before verify until 0.39.0. A snapshot's
prefix (`<prefix>__<name>.snap`) is its test binary. When there is none of that name but a
`tests/<program>/<prefix>.rs` beside a `tests/<program>/main.rs`, it is that module, and a second
call runs only the modules' tests (`--test <program> -- <prefix>::`). `pending snapshots` runs when the change
touches a Rust file, a `Cargo.toml`, `Cargo.lock` or a snapshot, and only in a repo that tracks
snapshots.

**Compiling once (#4205).** `test targets compile` is the compile check of any run that tests
crates (or changes Rust): it runs then, and its failure records the first errors and skips the
checks it makes pointless with `not run: test targets don't compile`, in later stages too
(`--stage test` on its own reads the failed build record). The snapshot run, nextest and the
flaky reruns use the same `--workspace` resolution and features, so they reuse its build instead
of compiling the crates again: nextest runs `cargo nextest run --workspace -E
'package(<crate>)'`, one call per crate, still recorded as `cargo nextest -p <crate>` on its own
line. Every call gets `--features` with each `[features]` entry written `<crate>/<feature>`, so a
feature named for one crate is also on while the other crates' tests build (cargo's feature
unification). `cargo build` runs only for what the tests don't build:

- `cargo build --bin <X>` (with the command's `-p`, `--release` or `--profile`) before validate
  and the smokes, when the configured `conductor` is `cargo run … --bin <X> …`, so they run a
  binary built from the worktree and a compile error skips them with `not run: cargo build
  failed`. An installed `conductor` needs no build.
- The whole workspace, as before, when nothing else compiled the code: a `[[test_when]]`-only
  change, or validate with an installed `conductor` and no crate to test.

So a Rust change without validate runs no `cargo build`. Nothing then builds the crates without
their dev-dependency features (such as `test-helpers`): code that uses a test-only item outside
`cfg(test)` is caught by the bin build, CI or the install, not by verify's build stage. The schema tripwire (`conductor
database schema`) reads the real database before and after each stage, and a `verify config`
error belongs to no stage.

- **A run of every stage** (no `--stage`) takes `[stages] order` and stops at the first stage
  that fails: its later stages are `not_run` in `stages`. The default order, build first, was
  chosen by measurement ([design notes](../docs/design/verify-stages.md#still-open)).
- **A stage with nothing to run** passes at once, as `{stage, status: "pass", note: "nothing to
  run"}`.
- **Each stage's result is kept** for the commit it ran on, in the worktree's git directory
  (`<git dir>/conductor-verify/<sha>/<stage>.json`, the 20 newest commits), and `--summary`
  merges them into one result, as a run of every stage gives it. It takes a stage's result from
  `PRIOR_CONTEXTS` when a step named `verify-<stage>` left one, else from the kept records; a
  stage without either fails the summary as `verify: stage <s> has no result for <sha>`.
  In `verify.wf`'s stage loop (#4115) the entries after the last `verify` entry are the current
  round: when that round has a `verify-<stage>` entry, only that round's entries count (no
  record, no earlier round's entry), merged in the order they ran, so a stage the loop didn't
  reach after a failure is `not_run` whatever `[stages] order` says.
  The same folder has `checks.json`, the checks that `pipeline acceptance-checks` ran and passed on
  the commit ([What CI already ran](#what-ci-already-ran), #4706). verify never reads it.
- **A `[stages] order` other than the default** is a warning of `conductor pipeline
  verify-config` (#4115): `verify.wf`'s stage loop runs build, lint, test, device whatever it
  says, and the order applies to a run without `--stage`, such as `merge-prepared`'s `verify`.
- **`[flaky]`** sets the rerun of the tests a change adds or edits (#3485), which used to take
  only the `VERIFY_RERUN*` variables; they still win over the file.
- **`[output]`** sets the size of the result: the FAIL part of the context and the `failures`
  list (`failure_count` counts them all).
- **Errors.** An `order` that doesn't name each of `lint`, `build`, `test` and `device` once
  (``unknown stage `bild` in [stages] order; …``), a `[[test_when]] stage` other than `test` or
  `device`, an unknown `reader`, a number out of its range, and a `timeout` or `[flaky] budget`
  that isn't a duration in its range (`"1s"` to `"24h"` for `timeout`, `"0s"` to `"24h"` for
  `budget`) are config errors naming the line; the message shows a valid one.

Every command runs in its own process group, with the engine's `CONDUCTOR_*` and `FLOW_*`
variables removed. `CONDUCTOR_HOME` and `CONDUCTOR_DB_PATH` stay, and so do
`CONDUCTOR_WORKFLOW_RUN_ID`, `CONDUCTOR_STEP` and `CONDUCTOR_POOL_HOLDER`, which
[`conductor queue pool run`](../docs/queue.md#a-pool-place-around-a-command) finds the places it
already has with. Its output is kept up to 64
MiB (then `[output truncated after 64 MiB]`), read line by line with ANSI escapes removed and
invalid UTF-8 replaced. A SIGTERM, SIGINT or SIGHUP to verify ends the running command's
process group and exits 143 without a result. On Linux a command also dies when verify is
killed outright (SIGKILL); macOS has no such link, so there a SIGKILL of verify leaves its
command running. `verify.sh`, `acceptance-checks.sh`, `quick-check.sh` and `merged-suites.sh` pass
that on (#4767): when a signal stopped the command they run, its `--help` probe or a
`[[test_when]]` suite (exit 143, 130 or 129), they exit 143 with no result too. So after a machine
restart the queue resumes the check ([After a restart](../docs/queue.md#after-a-restart)) and no
fix agent starts for it.

### The verify script's contract

`verify.sh` runs `conductor pipeline verify` (conductor 0.38.0+, #4114), which runs the checks,
reads their output and prints the result; the script only finds what the command needs in the
pipeline layers and parses nothing. A repo that replaces `verify` (any [script
ending](#layered-resolution), so it may be Python or anything else) must keep this contract.

- **Inputs.** `VERIFY_STAGE` (`lint`, `build`, `test` or `device`: run that stage only) or
  `VERIFY_SUMMARY=1` (merge the stages' results); `VERIFY_DEFER` (`true` or `1`, with
  `VERIFY_STAGE=device`: leave the stage for the end of the review, below); `VERIFY_EARLY`
  (`true` or `1`, with `VERIFY_STAGE=device`: run the early device check, `run_early`, below);
  `VERIFY_BEFORE_PR` (`true` or `1`, with `VERIFY_STAGE=test` or none: ticket-to-pr's first verify,
  for the [near script tests](#the-script-tests-before-the-pr-script_tests_before_pr));
  `VERIFY_PASSED_SUITES`
  (the suites an earlier step of the same run passed, below); `FEATURE_BASE_BRANCH`;
  `PRIOR_CONTEXTS` (the engine's, or the file `PRIOR_CONTEXTS_FILE` names, read by a summary); `VERIFY_CONFIG`, `VERIFY_CRATES`,
  `VERIFY_RERUNS`, `VERIFY_RERUN_MAX_TESTS`, `VERIFY_RERUN_BUDGET` and `VERIFY_LOADAVG_FILE`, as
  before. The command takes `--stage`, `--summary`, `--defer`, `--early`, `--before-pr`, `--passed-suites`, `--base`,
  `--repo` and `--config` for the same.
- **Output.** One FLOW_OUTPUT block on stdout and exit 0, whether or not the checks passed.
  There are two exceptions, both with no result and a non-zero exit. A runner too old to have
  `pipeline verify` (conductor older than 0.38.0). And a check that failed on a full disk
  (#4449), whose output says `No space left on device` or `os error 28`. The command then stops
  and exits 75, with a stderr line that says the disk is full. It records no stage result, so the
  stage step fails and no fix agent starts. Once there is space, a plain resume runs the stage
  again. `pipeline acceptance-checks` does the same, and `acceptance-checks.sh` fails its step
  with a line that says so. `post-verification.sh` starts no `fix-failed-verification` for a
  report whose failure shows a full disk (`lib-disk-full.sh`). An override that wraps the command
  must pass exit 75 on.
- **A signal** (#4767). A replacement that catches SIGTERM (or SIGINT or SIGHUP), or whose command
  a signal stopped, must exit 143 with no result: never a FLOW_OUTPUT with `has_failures`, and no
  `FLOW_STOP`. The engine then waits before it records the step (runkon#527), so a shutdown that
  stops the engine too leaves the step for a resume. A result with `has_failures` instead starts a
  fix agent for a test that never failed, and the restart fails the queue item. The same holds for
  any script step that prints an output.
  The object fits [`pipeline/verify-result.schema.json`](verify-result.schema.json): `markers`,
  `context`, `passed`, `checks` (`{name, status: pass|fail|skipped, summary, seconds}`),
  `failures`, `failure_count` and `stage` are required; `smokes`, `leaky`, `fix_checks`,
  `tested_sha`, `load_at_start` and `stages` (`{stage, status: pass|fail|not_run|deferred,
  seconds}`, with an optional `note` and `passed_on`) are optional, and extra fields are allowed.
  `stages[].passed_on` is set on a stage that was skipped because its files hadn't changed since
  it passed, and names the commit its checks ran on (below); on a `deferred` stage it names the
  commit the stage last passed on. `markers` holds `has_failures` when a check failed and
  `device_pending` when the device stage was deferred.
- **`stage`** is the stage the result is for, or `all` for a run of every stage and a summary.
  A result for a stage step must name that stage: an override that doesn't know about stages
  would run every check in each stage's step.
- **Step names.** A workflow that runs the stages as steps names them `verify-<stage>`
  (`verify-lint`, `verify-build`, …), which is how a summary finds their results in
  `PRIOR_CONTEXTS`.
- **Progress** (conductor 0.43.0+, #4329). The command prints [progress
  lines](../docs/workflow/language.md#script) on stderr, so the running step shows how far it is;
  stdout stays the one FLOW_OUTPUT block. There is a line with the check's name when a check
  starts, and while a command prints nextest's counter (`PASS [ 0.1s] ( 43/740) …`) the line has
  that count. No other test runner's output is read. A repo's own command (`[commands]`,
  `[[test_when]]`, `run.sh`) reports its progress, and that it waits, with [the event
  command](../docs/workflow/language.md#script) in `RUNKON_EVENT` (conductor 0.54.0+, #4760),
  called through a function so that it does nothing where there is none:

  ```sh
  event() { "${RUNKON_EVENT:-true}" "$@"; }
  event progress "UI tests" 43 74
  event wait person "Allow access in the dialog on this Mac"
  event wait quiet "CI checks" --until 20m
  event wait clear
  ```

  Verify gives each command an events file of its own and follows it while the command runs. A
  `progress` event takes the place of verify's own lines until that command ends. `wait person`,
  `wait quiet` and `wait clear` are passed on to the step at once, and a wait the command leaves
  open is cleared when it ends, also when it failed or timed out. Outside a script step, such as a
  run of verify by hand, the command does nothing. An event that can't be read is a warning of
  verify's and never fails the check.

  The older way, which keeps working, is a progress line of the command's own, on stdout or
  stderr, with the marker at the very start of the line:

  ```
  <<<PROGRESS>>> {"doing": "UI tests", "done": 43, "total": 74}
  ```

  `doing` is required; `done` and `total` are optional whole numbers. A valid line is passed on
  unchanged and takes the place of verify's own lines until that command ends; an invalid one is
  ordinary output. Both stay in the command's log. When a command reports both ways, the newer of
  its line and its event wins. After a check's first line there is at most one
  line every 2 seconds (the newest progress wins), and one that hasn't changed for 30 seconds is
  repeated if the command printed something since. A command that goes silent gets no repeat, so
  the step can be reported as [stalled](../docs/queue.md#slow-and-stalled-steps): keep a long
  command printing. A replacement `verify` may print such lines itself; without them the step
  shows only its name and time.

  A command that never says what it is doing gets a warning (conductor 0.54.0+, #4619). In a
  script step (`RUNKON_EVENT` set), a `[commands]` command (`build`, `test`, `device`, `lint`) or
  a `[[test_when]]` suite that passed after running 60 seconds or longer without a `progress`
  event, a valid progress line or nextest's counter gets one warning of verify's, which names it
  and its time:

  ```
  WARNING: scripts/run-tests.sh ran 4m 10s and never said what it was doing: see "Progress" in pipeline/README.md
  ```

  A wait doesn't count, since it says why the command is quiet and not how far it is. When the
  command printed only a progress line that isn't valid, the warning says so. A suite with
  `repeat` gets at most one warning, with its longest run's time. It is a warning only: the
  checks, `markers`, `failure_count`, the exit code and the fix loop are as without it. A command
  that failed, timed out or was stopped gets none, and so does a run of verify by hand, where its
  events go nowhere. There is no setting: add an `event progress` call or a progress line to the
  command to make it go.
- **Live output** (conductor 0.47.0+, #4472). The command copies its commands' output to its
  stderr as it comes, so the step's log can be followed while it runs; stdout stays the one
  FLOW_OUTPUT block, and each command's log keeps every byte as before. A line
  `==> <check>: <command>` opens each command, and every copied line starts with `| `, so a
  command's output never counts as a FLOW_OUTPUT block, a `FLOW_STOP` line or a progress line
  (its valid progress lines still give progress, as above). Lines are cut at about 4 KiB, invalid
  UTF-8 is replaced, and when stderr can't keep up the copy drops lines, never the commands'
  speed: a line `| [verify: N lines (X MiB) of output not shown here]` says how much. Output a
  background process prints after its command ended isn't copied. The engine keeps only the
  newest 64 KiB of a script's log, so verify prints its warnings again after the last command's
  output. A command that prints counts as alive for the
  [stalled](../docs/queue.md#slow-and-stalled-steps) rule; one that prints nothing shows only its
  header and is still reported as stalled. A command that keeps its output in a file of its own
  shows only what it prints. `acceptance-checks` and `quick-check` do the same. A replacement
  `verify` needn't.

**Skipping a stage that still holds** (conductor 0.39.0+, #4116). A stage is not run again
when none of the files it covers has changed since it passed:

- A `[[test_when]]` entry covers its `paths`. The other checks cover what the plan counts as
  code (cargo mode: Rust files, pipeline files and `[path_crates]`/`[path_tests]` keys; command
  mode: everything outside `.conductor/` but Markdown, and pipeline files). The `device` stage
  covers code only when `[commands] device` is set. A file no rule mentions, Markdown aside,
  is covered by every stage.
- Only a pass on a clean tree whose HEAD didn't move, with no untracked file the stage
  covers, is remembered. It is remembered with the commit it ran on, a hash of what decides the
  checks (conductor's version, the resolved `verify.toml`, the pipeline's scripts, the base and
  its pin in `.conductor/pipeline.toml`) and the stage's part of the plan, so a change to any of
  them runs the stage. A failure, a dirty run and a result kept by `verify-result record` are
  never used.
- A skipped stage reports the remembered checks again (0 seconds, their summaries starting
  `passed at <sha>, files unchanged;`), with `stages[].passed_on` and a note. Its `tested_sha`
  is HEAD only when the tree is clean and HEAD didn't move, as for a stage that ran. The PR
  body's `## Verification` section names each skipped stage and its commit.
- The passes live with the stage records in `<git dir>/conductor-verify`; deleting that
  folder forgets every pass.

**Keeping a pass of the script tests** (conductor 0.52.1+, #4696). One check is kept on its own:
a pass of `pipeline script tests` stands for the next round when nothing the tests read has
changed, also when its test stage failed for another reason, such as a Rust test.

- It is kept when the script tests passed on a clean tree whose HEAD didn't move, whether the
  stage passed or failed, in the test stage's record, with the commit the tests ran on.
- It counts only when all of these are the same as when it was kept: conductor's version, the
  test files the check selects, every file under `.conductor/` and `pipeline/` (tracked or
  untracked, ignored ones aside), the other repo files the test files name through
  `$REPO_ROOT/` (a directory by the files directly in it, without `*.rs`), and the `conductor`
  binary the tests run, compared by its content. For a `cargo run --bin` conductor, verify builds
  it with `cargo build --bin` (the build run.sh would make anyway) and passes it to run.sh as
  `VERIFY_CONFIG_CONDUCTOR`; otherwise it is the caller's `VERIFY_CONFIG_CONDUCTOR` or the
  `conductor` on `PATH`. What a build embeds of the commit (its short sha, its commit time and
  the linker's build ID) is masked before the comparison, so a change that leaves the binary's
  code as it was (a Rust test) keeps the pass, and one that changes it runs the tests.
- A kept pass is reported as a pass with 0 seconds and a summary starting `passed at <sha>, what
  the tests read unchanged;`, and run.sh doesn't run. The round keeps the same pass, with the
  same commit.
- When anything can't be read (a file, git, the build, the binary or the kept pass), the tests
  run; a kept pass that can't be read gives a warning.
- Only `conductor pipeline verify` keeps and uses it: the acceptance checks and the quick check
  run the tests as before. CI's `Pipeline Scripts` job runs every file on every PR, so every
  check still passes on the commit that merges.
- It lives with the stage records in `<git dir>/conductor-verify`; deleting that folder forgets
  it.

**Leaving the device stage for the end of the review** (conductor 0.39.0+, #4117, decision 9
of the [design](../docs/design/verify-stages.md)). After a round of review fixes, iterate-pr and
quick-fix-pr call `verify` with `defer_device = "true"`, and its `verify-device` step runs
`verify.sh` with `VERIFY_DEFER=true` (`--defer`):

- When a file the device stage covers changed since it last passed, nothing runs. The stage is
  `deferred`, which counts as a pass, with `passed_on` set to the commit of its newest remembered
  pass (none when it hasn't passed on the branch), its checks listed as skipped and the marker
  `device_pending`. No record and no memo is kept, so nothing later counts it as a pass. The
  summary keeps the `deferred` status and the PR body's `## Verification` says which commit the
  stage last passed on.
- A stage with nothing to run (a repo without device checks) or one whose files haven't changed
  runs as without `--defer`: it is never deferred.
- `device-pending.sh` asks the same question (it runs the verify script with `VERIFY_STAGE=device`
  and `VERIFY_DEFER=true`) and emits `device_pending`. `verify-at-approval.wf` runs it when the
  review approves, in iterate-pr at the end of a cycle that pushed nothing, and
  `verify-at-approval-review.wf` in quick-fix-pr after its review and in prepare-merge, and runs the whole `verify` when it is pending: the stages whose files haven't
  changed skip themselves, a device failure is fixed through verify's loop, and a fix is pushed and
  reviewed. prepare-merge runs it before the acceptance verification, so no PR merges without a
  device pass for its covered files, also after a commit a person pushed by hand.
- An override that ignores `VERIFY_DEFER` runs the device stage every round, as before, and so
  does the base `verify.sh` with a conductor older than 0.39.0, which has no `--defer` (it warns).
  `device-pending.sh` then reads a `has_failures` result as pending too, so a failure still goes
  through the fix loop. An override that supports it passes `--defer` on, or reports `deferred`
  and `device_pending` itself.
- **The early device check** (conductor 0.47.0+, #4470). `ticket-to-pr`'s first verify, before
  the PR opens, passes `early_device = "true"`, and `verify-device` runs `verify.sh` with
  `VERIFY_EARLY=true` (`--early`). A matched device `[[test_when]]` entry with
  [`run_early`](#a-slow-suite-that-runs-only-when-the-pr-changes-it-test_when) runs that in place
  of `run`. When it passes, the stage is reported as deferred is: `deferred`, a note starting
  `early:`, `passed_on` set to its newest remembered pass and `device_pending`, with no record
  and no memo. So `device-pending.sh` finds the stage pending on the same commit and
  `verify-at-approval` runs `run` once, also when the review changed nothing. The PR body's
  `## Verification` names the early command and says the full one runs at approval. When it
  fails, the fix loop gets its failing tests and the next round runs `run_early` again. A device
  stage whose files haven't changed since a full pass skips as before, and an entry without
  `run_early` runs `run` and its pass is remembered. An override that ignores `VERIFY_EARLY`, or
  a conductor older than 0.47.0 (it warns), runs `run` before the PR, as before.
- **The near script tests** (conductor 0.53.2+, #4773). The same `early_device` input reaches
  `verify-test` as `VERIFY_BEFORE_PR`, so with
  [`script_tests_before_pr = "near"`](#the-script-tests-before-the-pr-script_tests_before_pr) the
  test stage runs only the script tests near the change, as `pipeline script tests (near)`, and
  keeps no memo. An override that ignores `VERIFY_BEFORE_PR`, or a conductor older than 0.53.2 (it
  warns), runs every affected file, as before.

**Suites an earlier step of the run passed** (conductor 0.45.0+, #4410). merge-prepared builds
the merged head first (`merged-build`, verify.sh's build stage, #4595; `verify` then reports that
build as passed on the same clean head without running it again), runs the `[[test_when]]` suites
as `merged-base-suites` (`merged-suites.sh`) when it built, and then `verify` on the same merged
head, with `VERIFY_PASSED_SUITES = "{{suites_passed_record}}"`. merged-suites.sh's
`suites_passed_record` is JSON, `{"run", "step", "head", "suites"}`: the run and the step from
`CONDUCTOR_WORKFLOW_RUN_ID` and `CONDUCTOR_STEP`, the full head and the names of the suites that
passed, empty unless the tree is still clean on that head. `verify.sh` passes it on as
`--passed-suites`:

- A matched `[[test_when]]` entry (test or device stage) named in `suites` is not run. It is
  reported as a pass, `passed in merged-base-suites on <commit>`, with 0 seconds.
- Only when `head` is exactly the commit verify tests, its tracked files are clean, and `run` is
  the non-empty `CONDUCTOR_WORKFLOW_RUN_ID` of verify's own step. Anything else (another commit,
  a dirty tree, another run, a hand run, an unreadable value) skips nothing, with a `WARNING:`
  line on stderr. An empty value or an unfilled `{{...}}` placeholder is nothing.
- Nothing else is skipped: the build, lint, the `[commands]` tests and device checks, and the
  suites that aren't named run as before.
- With a conductor older than 0.45.0 the base `verify.sh` warns and runs the suites again. An
  override may ignore `VERIFY_PASSED_SUITES` at the same cost, or pass `--passed-suites` on.

To change the result rather than replace the checks, wrap the command and keep the changed
result with `conductor pipeline verify-result record`, which checks it against the schema,
keeps it as the stage's result for HEAD and prints it back:

```bash
#!/usr/bin/env bash
# .conductor/scripts/verify.sh
set -uo pipefail
conductor pipeline verify --stage "$VERIFY_STAGE" \
  | my-extra-check \
  | conductor pipeline verify-result record --stage "$VERIFY_STAGE"
```

`conductor pipeline verify-result check [--stage <s>]` checks a result on stdin without keeping
it. A result that doesn't fit is refused with the script, its layer and the first field that
doesn't fit:

```text
verify result from .conductor/scripts/verify.py (repo layer) does not fit pipeline/verify-result.schema.json: checks[0].status must be one of pass, fail, skipped
```

and one without its stage with how to fix the script:

```text
verify result from .conductor/scripts/verify.py (repo layer) has no stage but verify-build asked for "build": the script doesn't know about stages and may have run every check. Pass VERIFY_STAGE / --stage through to conductor pipeline verify, or set "stage" in its result.
```

`verify.sh` runs `VERIFY_CONFIG_CONDUCTOR` (word-split) when it is set, else
`CONDUCTOR_BRANCH_BUILD` when that is executable and has `pipeline verify` (the queue's build of
the base branch, #4752; the log line `verify: pipeline verify answered by …` names which binary
runs), else `conductor`, never the checkout's own build or the file's `conductor` key (#3755). With a conductor older than
0.38.0, which has no `pipeline verify`, it prints one line naming 0.38.0 and exits non-zero
(`min_conductor` already keeps the base off older conductors). A missing or broken binary is
one failing `verify runner` check instead.

A config error fails verify (a `verify config` check), makes
analyze-lint emit `has_lint_errors`, fails fmt-fix (it exits 0 under `FMT_FIX_ALLOW_FAILURE`,
leaving verify to report it), makes validate-workflows report one blocking finding,
fails smoke-workflows, makes detect-workflow-changes report a workflow change so
validate-workflows runs and says so, and makes detect-file-types report both of its markers
from the full PR diff, with the error in its context, so the code reviewers run. It is a separate file because `pipeline.toml` refuses
unknown keys in every released binary and requires a base pin.

### Repository context for reviewers

The base's reviewer briefs (architecture, security, test coverage, duplication, performance,
error handling) are generic. What is specific to a repo goes in one file,
`.conductor/prompts/repo-context.md`, which `review-pr` loads into every swarm reviewer
(`with = [..., "repo-context"]`). The base ships a neutral one. A repo writes its own under a
`## Repository context` heading with one section per reviewer: `### All reviewers` (stack and
layout), `### Architecture`, `### Security`, `### Test coverage`,
`### Duplication and abstraction`, `### Performance` and `### Error handling`, and
`### Database migrations` for the base's `review-db-migrations`. Each reviewer applies the All
reviewers section and its own. `review-db-migrations` isn't a swarm reviewer: it gets the file
only when the repo's `hook-reviewers` call passes it (`with = ["repo-context"]`, see
[Reviewers triggered by paths](#reviewers-triggered-by-paths-reviewreviewers)). Override this one file instead of the briefs, so
later fixes to the briefs reach the repo. The file goes to every reviewer, so keep it to checks,
not instructions for people. A change to it changes what the reviewers are told, so it is a
review-pipeline change: its PR's review withholds the approval and a person signs off (#4082).

### Repository context for developers

The base's developer briefs (`plan`, `implement`, `implement-ticket`, `address-reviews`,
`triage-reviews`, `fix-verify`, `fix-precheck`, `complete-plan`, `lint-fix-impl`) are generic. What is specific
to a repo goes in one file, `.conductor/prompts/developer-context.md`, which every call of
those agents loads (`with = ["developer-context"]`). The base ships a neutral one. A repo
writes its own under a `## Developer context` heading with these sections:

- `### Conventions to read first`: the files to read before writing code (a `CLAUDE.md`).
- `### Commit subjects`: the commit-subject convention, including any ticket reference (a
  trailing `(#<n>)`, a Jira key).
- `### Commands not to run`: the build, test, lint and format commands the agents must leave
  to the verify step.
- `### Formatting and lint`: the formatter and linter commands `lint-fix-impl` may run.
- `### Reviews`: how the repo's review is posted, for `address-reviews` and `triage-reviews`
  (see [Review delivery](#review-delivery)).
- `### Examples`: a sample `Modified:` line for the FLOW_OUTPUT context.

Override this one file instead of the briefs, so later fixes to the briefs (the plan-gate
decisions, the gate feedback) reach the repo. It is a separate file from `repo-context.md`
because the audiences differ: `repo-context.md` goes to every swarm reviewer as checks, and
putting commit and toolchain rules there would send them to reviewers; this file instructs the
developer agents. A repo overrides either without touching the other. The `(review)` suffix of
`address-reviews` commits is pipeline convention and stays in the brief. The briefs' tests
(`test-pipeline-base.sh`) fail when a packaged brief names cargo, a conductor-ai path or a
`(#n)` commit subject.

### Moving to a new base version

`conductor pipeline bump <X.Y.Z> --repo <slug>` (MCP: `conductor_pipeline_bump`) does the routine part of moving a repo from its pinned base to a newer one, and opens the PR:

1. It creates (or reuses) the conductor worktree `chore-pipeline-base-X-Y-Z`, from `--from` or the repo's default branch, and reads the old pin from that branch on `origin`, so a re-run after a failure still knows the old version. It fetches `origin <branch>` first (also on `--dry-run`, which touches only the remote-tracking ref), so a stale local tracking ref can't give the wrong old version, and stops if that fetch fails; a checkout with no `origin` remote reads its own file. It refuses a version that isn't newer than the pin, and conductor-ai itself.
2. It fetches the new base, rewrites the `base = "…"` line of `.conductor/pipeline.toml` (comments survive) and **deletes every repo file under `workflows`, `scripts`, `agents`, `prompts`, `schemas` and `tests` that is byte-identical to the new base's copy**, with the directories that leaves empty. It also **deletes every file byte-identical to the old base's copy** (and different from the new one): the repo never edited it, and keeping it would shadow the new base's version. Those go in their own list, "Deleted: unchanged copies of `<old>`". `--keep-stale` (MCP `keep_stale`) keeps them as overrides marked stale instead. When the old base can't be fetched, such copies can't be identified: they are kept and the report says so.
3. It **keeps** every other file that differs and lists it with `+added -removed` line counts, for a person to judge: some may now be configuration. Repo-only files are never touched. A kept override whose base copy changed between the old pin and the new one (or that the base added since the old pin) is marked **base changed since your pin** (`base_changed: true` in the plan JSON, with the base's diff, capped, in `base_diff`) and listed first: the override may be missing the base's change. When there is no old pin, or the old base can't be fetched, nothing is marked and the report says so.

   A deleted path of either kind that appears under `.github/` (plain text search for `.conductor/<path>`) is reported as a warning with its file, line and text: conductor's checks don't cover CI or other outside callers. Restore the file or update the reference.
4. It runs `conductor workflow validate --all` and the dry-run smokes of `ticket-to-pr`, `iterate-pr`, `review-pr`, `quick-fix-pr` and `verify-and-merge`, as subprocesses of the same binary. `--ticket <id>` links the worktree to a ticket, which the smokes of `ticket-to-pr` and `quick-fix-pr` use. Without it, those two smokes get the repo's most recent ticket conductor knows (open first, then the most recently synced) as `--input ticket_id=<id>`: a dry run changes nothing, so the ticket only has to resolve. The worktree isn't linked to it and the PR doesn't close it; the report and `## Smokes` name it. Only a repo with no known tickets skips the two, and the skip says so (sync its tickets or pass `--ticket`). Any other smoke whose required input has no value is skipped and named, not failed.
5. **Any failed validate or smoke stops here.** Nothing is committed or pushed, the failure is printed with the worktree path, and the command exits 1. Fix the worktree and run the command again.
6. Otherwise it commits `.conductor/` only (`chore(pipeline): move to pipeline base X.Y.Z`, with `(#N)` for a `--ticket` that is a GitHub issue of the repo), pushes and opens the PR. The body has `## Summary`, `## Deleted`, `## Deleted: unchanged copies of <old>` (with a note to restore one that something outside conductor runs), `## Referenced outside conductor` (the `.github/` hits), `## Overrides kept` (the marked ones first, each with the base's diff in a collapsed block; when the body would pass GitHub's size limit after the release notes became links, the diffs are left out with a pointer to `pipeline drift --since <old>`), `## Checks`, `## Smokes` (with the run IDs), `## Base release notes` (one block per version skipped, with `#N` pointed at conductor-ai, closing keywords and `@mentions` defused so the PR neither closes nor notifies anyone; text meant only for the release PR is dropped: a `<!-- release-pr-only -->` section, the `> **Merge with` blockquote, the `🤖 Generated with` line and the session link) and a `Closes #N` line for the ticket. A release note that can't be fetched becomes a link, not a failure.

**Review of a bump PR.** A PR that changes `.conductor/pipeline.toml` changes the reviewers that review it, so review-pr posts a COMMENT, not an approval, and a person signs off. The review's self-review notice (review-pr's `pipeline-notice` step, `lib-review-notice.sh`) adds a "Pipeline base pin changed: X → Y" section (`lib-pin-change.sh`): the two versions, a link to each conductor-ai release in between, and the base's review files (review agents, review schemas, the shared review prompts, `review-pr.wf` and the review scripts) that were added, removed or modified between the two versions. It fetches both with `conductor pipeline fetch` and compares the cached trees, so it works with any installed conductor from 0.24.0. When a fetch or the release list fails, the section says so and the approval is still withheld. A repo with its own `submit-review.sh` gets the notice too when the override appends `REVIEW_NOTICE` ([above](#the-self-review-notice-in-an-overriding-submit-reviewsh)).

`--dry-run` prints what would be deleted and kept (both lists and the `.github/` warning), against the repo's main checkout, without a worktree, the checks or a PR. The first move to a base from a fork of the base's files still needs the manual steps under [Migrating a repo](#migrating-a-repo) (verify.toml, developer context, hooks); the bump covers the pin, the identical copies and the checks.

### Migrating a repo

A repo that carries a fork of the base's workflows moves to the base like this:

The adoption PR can add the pin and delete overrides in one PR: the run that implements it
picks up the base after the implement step (#3618). On conductor 0.26.0 or older, land a
pin-only PR first, or restart `iterate-pr` on the PR when a run fails with `Workflow
'review-pr' not found`. Likewise, from 0.27.1 a PR that moves the pin to a newer base runs
its own later steps on that base (#3663); on 0.27.0 or older it keeps the base it started
with, so land config the newer base needs (a `verify.toml` table it adds) after the bump.

1. Pin a base that has the hooks: `base = "0.24.0"` (or later) in `.conductor/pipeline.toml`,
   then `conductor pipeline fetch`.
2. Run `conductor pipeline drift` to see which of the repo's `.conductor/` files differ from
   the pinned base, and which exist only in the repo.
3. For each differing workflow, work out why it differs. A step added at a hook point
   (before the push, after the PR opens, after the review settles, before the reviewers, a reviewer) moves into `hook-before-push` (or `hook-before-push-review`),
   `hook-after-pr-opened`, `hook-after-pr`, `hook-after-iterate`, `hook-before-review` or `hook-reviewers`. Delete the repo copy of the workflow.
4. Replace overrides of `verify.sh`, `validate-workflows.sh`, `smoke-workflows.sh`,
   `analyze-lint.sh` and `fmt-fix.sh` that only changed the crates, features, clippy flags, conductor command, templates or
   frontend build, or swapped cargo for another toolchain's build, test, lint and format commands
   (`[commands]`), with a `.conductor/verify.toml` (above), then delete them. Replace an
   override of `detect-file-types.sh` that only changed which files count as code, or decided
   from the full diff, with its `[review]` table.
   Replace overrides of the developer briefs that only changed the toolchain, commit-subject
   convention, conventions file or review description with a `developer-context.md` (above).
   Delete every repo file that now equals the base's. Keep only the deliberate overrides: a
   script, agent, schema or workflow the repo really changes (its own `verify.wf` ([above](#replaceable-workflows)), its own
   aggregator or `submit-review.sh`). A kept override shadows the base file of the same name. A
   kept `submit-review.sh` must append `REVIEW_NOTICE` to its body and not approve while
   `REVIEW_NOTICE_WITHHOLD` is `"true"` ([above](#the-self-review-notice-in-an-overriding-submit-reviewsh)),
   and from 0.53.0 its result needs `review_id`, `reviewed_sha` and `incomplete`
   ([above](#building-the-review-conductor-pipeline-review-body)).
5. Repo-only scripts, agents and detect steps the hooks use stay in the repo. Delete library
   copies (`lib-diff-range.sh`, `lib-branch-home.sh`, ...) kept only because an override
   sources them, and have the override load them with `lib_path` ([above](#scripts-and-libraries-in-overrides)).
6. In CI, fetch the base with the action ([above](#running-the-repos-fixture-tests-in-ci)) and run the repo's tests with
   `run.sh --repo .` (base 0.26.0 or later). Delete the copies of `tests/run.sh`, `tests/lib.sh` and base libraries kept
   only so those tests run in CI, and have the tests and scripts load them with the bootstraps above.
7. Validate and smoke: `conductor workflow validate --all` and `conductor workflow validate
   --dry-run <name>` for each of `ticket-to-pr`, `iterate-pr`, `quick-fix-pr` and `review-pr`.
8. `conductor pipeline drift` now shows only the intended overrides plus the hook files. What
   it still shows that no hook covers is a gap in the hook points: list it in an issue.

## Private repo names in posts

Every base script that posts to GitHub (an issue, a PR title or description, a comment, a review,
a squash commit message) passes the text through `conductor github check-text` first, through
`lib-check-text.sh`'s `check_text_before_post` (#4176). Text that names a private registered repo
(its slug, `owner/name`, a link to it, an all-private owner, or a `[repos.<slug>] ticket_prefixes`
key) is refused when the target repo is public or its visibility can't be read, and the step
fails (or stops) without posting. A conductor older than 0.37.3, or none, posts with a warning;
any other failure of the check refuses. A repo's own posting script, or an override of a base
one, should call `check_text_before_post` the same way. The agent briefs that post with `gh` say
to run the command first, and `test-agent-briefs.sh` fails a posting brief that doesn't. The
fixture tests set `CHECK_TEXT_CONDUCTOR` to a stub that allows everything (`tests/lib.sh`);
`test-check-text.sh` shows a refused post. What counts as a name, the cache and how to declare
ticket prefixes: [docs/private-names.md](../docs/private-names.md).

## Already-fixed tickets

ticket-to-pr's plan can find that the base branch already meets every acceptance item, for
example when an issue was filed from a review finding the same PR fixed later (#3682). It then
sets the task-plan schema's `already_fixed` field to the evidence (file:line per acceptance item)
and `fixed_by` to the commit, which raises the `already_fixed` marker. A partial fix gets a normal
plan instead. On the marker ticket-to-pr runs one script step, `report-already-fixed`, and skips
everything else: the decision gate, implement, verify, the hooks, `push-and-pr` and review. The
script comments the evidence on the GitHub issue, with how to close it, and posts it once (a
hidden `<!-- conductor:already-fixed -->` tag marks it, so a rerun doesn't post again; only the
posting account's tagged comments count, so another user's can't pass as the evidence); a failed
post fails the step, and another ticket source gets no comment. The run ends `completed`, and its
last step's context, which `conductor workflow wait` and the run's step list show, reads
"No change needed: already fixed by <commit> on <base>". Closing the issue is left to a person.

## Qualifying a ticket

`qualify-ticket` and `qualify-ticket-comment` (which `qualify-all-tickets` runs for each open
ticket) ask whether a ticket can go to an agent with no person in the loop until the PR. Both run
`fetch-ticket-context` and then `assess-ticket-readiness`. The fetch always reads the issue's
comments and lists every link, image and file path in the body and comments verbatim. The
assessment checks eleven criteria:

1. The acceptance criteria are specific and testable.
2. The scope is bounded.
3. No question is left open ("TBD", "ask X").
4. The files, functions and APIs the ticket names exist as it says.
5. Blocking tickets and dependencies are resolved, or the milestone queue waits for them (#3921).
6. No design decision is left unmade.
7. The work isn't already done.
8. The ticket is valid (otherwise SHOULD CLOSE).
9. An agent can open everything the work depends on (#3871).
10. The pipeline can meet and check each acceptance criterion (#3871).
11. A ticket that reverses deliberate behavior cites where it came from and why (#3987).

**Criterion 5.** When the milestone queue runs `qualify-ticket-comment` as its ready check, it
passes the `queue_blockers` input: the queue's view of each unmerged blocker, its state, whether it
is queued and whether the queue waits for it. A blocker the queue waits for isn't a reason to
hold the ticket: the assessment names it and judges the rest as if it had merged. A dependency
written only in the text, a blocker that isn't queued or was closed as not planned, and questions
that need the blocker's code still hold it. A blocker that a person decided to start the ticket
without (`conductor queue approve`) is listed as such and doesn't hold it, and neither does a
reference listed as probably a typo (#4324). Without the input (`qualify-ticket`, a manual run),
any open blocker holds the ticket. The queue passes the input only to a `qualify-ticket-comment`
that declares it. A repo that overrides `assess-ticket-readiness.md` should add the
`{{#if queue_blockers}}` block and the rule to its copy.

**Criterion 9.** The assessor sorts each link, image and file into *needed for the work* and
*background*, ignores the background ones and tries the needed ones: GitHub links with `gh`,
images attached to the issue by downloading them with the `gh` token, other URLs with WebFetch or
`curl`. A sign-in page, a 401, 403 or 404, a file on somebody's machine, or a design or document
tool behind an account (Figma, Google Docs, Notion, Confluence and the like) counts as "can't
open", and the ticket is NOT READY. A ticket that changes how a screen looks needs pictures of the
result attached to the issue, in the body or a comment, and a line saying whether the pictures or
the text win where they differ. A small visual change described fully in text, such as a new
label, needs no pictures. An attached image the assessor fails to download is reported, not
counted as missing.

**Criterion 10.** The assessor gives each acceptance criterion a verdict: the pipeline can meet and
check it, a person checks it, or the pipeline can't. The pipeline edits code, runs the build, the
tests and the repo's `.conductor/verify-recipe.md`, commits, pushes, opens the PR and comments. It
doesn't attach screenshots, sign in to other services, use a device or a simulator, or deploy,
unless the recipe says it can. A criterion that
says a person checks it before the merge ("checked by a person on a device before the merge") is
fine: `verify-and-merge` asks about it at its gate (see
[Criteria that need a person](../docs/workflow/verify-and-merge.md#criteria-that-need-a-person)).
A criterion the pipeline can't meet and that isn't marked for a person makes the ticket NOT READY,
and the assessment quotes it and offers the fixes: mark it for a person, reword it, or drop it.

**Criterion 11.** When a ticket removes, forbids, refuses or narrows something the code does today
("X can't …", "stop doing …", "remove …", or a test it would invert), the assessor finds where the
behavior came from: `git log -S` on the code, `git log --follow` on the test, and the issues and
PRs those commits close. If the origin was deliberate (a ticket or PR asked for it, a test asserts
it, or docs describe it) and neither the ticket nor the clarifications given to an earlier
assessment cite it and say why it is being reversed, the ticket is NOT READY, with a question naming
the origin. At `qualify-ticket`'s gate, confirming the reversal with a reason in answer to that
question counts as citing it. A reversal cited with a reason, or behavior with no deliberate origin
(an accident, a bug nobody asked for), doesn't hold the ticket. The READY summary lists the removals
checked and their origins. The example in the brief is runkon#270,
whose "`Completed`, `Cancelled` and `Stopped` can't be resumed" reversed runkon#256 without citing
it. A repo that overrides `assess-ticket-readiness.md` should add the criterion to its copy.

**The ticket guide** (#4172). The base ships
[`prompts/writing-tickets.md`](../.conductor/prompts/writing-tickets.md), a guide for whoever
files a ticket. No workflow loads it. When the assessment holds a ticket for a reason the guide
covers, each question ends with a citation of its section and the guide's GitHub URL on `main`:
criteria 3 and 6 (an unsettled number, limit or choice) cite *Numbers and limits*, criterion 10
*Provable criteria*, criterion 10's timing and load hold (#4230: a time criterion that requires
an idle machine with no line on what's enough on a busy one, or load stated as a number of extra
processes to start) *Timing and load*, criterion 11 *Reversals* and criterion 5 (a dependency
only in the text, a missing or stale "blocked by" link) *Blockers*. Two gaps get a one-line note
citing the guide and never hold the ticket: a by-hand criterion with no line on what counts as
done when nobody can run it (*By-hand checks*), and an investigation with no answer for when the
failure doesn't reproduce (*Investigations*). No verdict changes. A repo that overrides
`assess-ticket-readiness.md` should add the **Ticket guide** section and the citations to its copy.

**Rules of the repo's own** (#4011). After the eleven criteria, the assessor applies the rules in the
repo's `.conductor/ready-check.md`, when it has one
([format and example](../docs/queue.md#rules-of-your-own)). They only add: a rule that loosens a
shared criterion is ignored, and the assessment says so. The assessor reads the file from `origin`
at the ticket's base branch: the `queue_base_branch` input, which the milestone queue passes to a
`qualify-ticket-comment` that declares it, else the base branch `fetch-ticket-context` found, else
`origin/HEAD`. Prefer this file to overriding `assess-ticket-readiness.md`: an override stops
getting later fixes to the shared criteria. A repo that does override it should add the
**Repository rules** section and its output line to its copy.

Each problem becomes a request a person can act on, such as "Attach pictures of the five screens
to this issue". A ticket with no visual change, no link the work needs and checkable criteria, and
that removes nothing, gets the verdict criteria 1–8 and the repo's own rules give it. In `qualify-ticket`, a re-assessment after the gate fetches the
issue again, so pictures or edits added in answer are seen. Each assessment ends its context with a
`Clarifications accepted` section, and a re-assessment reads the earlier assessments' sections from
`prior_contexts`, so an answer given at any earlier gate, not only the last one, stays settled
(#4007). The gate also asks the person to add lasting answers to the issue. A repo that overrides
`assess-ticket-readiness.md` should copy that section and the earlier-steps section
(`prior_contexts`, kept outside `{{#if gate_feedback}}`, because a gate approved without feedback
clears it) into its version. The markers (`ticket_ready`,
`has_open_questions`, `should_close`) are unchanged, so the label and comment scripts are too. A
repo can change the criteria by overriding `.conductor/agents/assess-ticket-readiness.md` (see
[Layered resolution](#layered-resolution)).

## Replaceable workflows

A base child workflow is replaced whole by shipping `.conductor/workflows/<name>.wf` in the
repo: layered lookup prefers the repo's copy, the run records `workflows/<name>.wf` as an
override, and `conductor pipeline drift` lists it. Use this to replace a whole stage; to add
steps around a stage, use a [hook](#hooks). A replacement must keep what its callers rely on,
below. A child sees only the inputs it is passed and the host variables
(`{{feature_base_branch}}`, `{{ticket_id}}`, `{{prior_contexts}}`, ...).

| Workflow | Called by | Inputs |
|---|---|---|
| `verify` | `ticket-to-pr` (after `fmt-fix-pre-verify`), `iterate-pr` (after `address-reviews`), `quick-fix-pr` (before the first push and after review fixes), `verify-at-approval`, `fix-failed-verification` | `defer_device` (boolean: iterate-pr and quick-fix-pr pass `"true"` after review fixes, #4117), `early_device` (boolean: ticket-to-pr passes `"true"` for its first verify, #4470; `verify-test` passes it on as `VERIFY_BEFORE_PR`, #4773) |
| `verify-at-approval` | `iterate-pr` (at the end of a cycle that pushed nothing) | the `hook_*` caller values |
| `ci-at-approval` | `iterate-pr`, instead of `verify-at-approval` with [`checks_after_review = "quick"`](#a-quick-check-after-a-review-fix-checks_after_review) (#4367) | `ci_fix_rounds` (the CI fixes the run already made) and the `hook_*` caller values |
| `verify-at-approval-review` | `quick-fix-pr` (after its review), `prepare-merge` (when `device-pending` emits `device_pending`); the same as `verify-at-approval`, plus an incremental review of a pushed fix, as a separate workflow because `review-pr` called from `verify-at-approval` nests past the depth cap under `iterate-pr` | the `hook_*` caller values |
| `lint-fix` | `iterate-pr`, after a rebase that pulled commits, and then pushes whatever it committed before the review (`unpushed-commits`, `push-after-lint-fix`, #4170) | none |
| `rebase-worktree` | `iterate-pr` each cycle; `ticket-to-pr`'s `auto_merge` path | none |
| `qualify-ticket` | `ticket-to-pr` when `qualify` is set | `ticket_id` (required) |
| `release-merge` | `release`, after its gate's approval and `check-release-head` | `pr_number`, `approved_head`, `release_branch`, `default_branch`, `merge_method`, `repo`, `version` |

**A script step that opens a PR emits `pr_number` and `pr_url`** in its FLOW_OUTPUT, as
`push-and-pr.sh`, `open-release-pr.sh` and `paired-start-pr.sh` do, next to any names of its
own (#4794). A run's `pull_request` in `GET /api/workflows/runs` and
`GET /api/workflows/runs/{id}` comes from the run's `pr_number` input, then the `pr_number` of
its newest completed script step, then the same in its child runs in the same repo, so a repo's
own workflow that opens a PR this way gets the link in the apps too. An agent step's output is
never read for it: its text can name another PR. The URL is built from the repo's remote.

**What callers rely on, and the identity of fix steps**

- **`verify`.** Callers read no marker. Success means the checks pass and every fix is
  committed; unfixed failures must **fail** the workflow, which fails the caller's step and so
  the run, before the push. The base runs the checks in stages (#4115,
  [design](../docs/design/verify-stages.md)): each round runs `verify-build`, `verify-lint`,
  `verify-test` and `verify-device` (`verify.sh` with `VERIFY_STAGE`), each only when the one
  before passed, then `verify` (`VERIFY_SUMMARY=1`), which adds up this round's stage results
  and runs no check. When everything passes no agent runs. The order is fixed at build, lint,
  test, device, the default `[stages] order`: a workflow can't take its step order from
  `verify.toml`, so `conductor pipeline verify-config` warns when a repo's `[stages] order`
  differs, and that order applies only to a run without `--stage`, such as `merge-prepared`'s
  `verify`. Code that doesn't compile fails the build stage, so the lint stage sees only the
  linters' findings. After a failed round `verify-next.sh` picks the fix: a lint failure goes to
  `lint-fix-impl` (the cheap agent, at most 2 times), any other to `fix-verify` (at most 3
  times), and there is no further fix when the same stage fails again without fewer failures
  (a later or earlier stage counts as a change, and so do failing checks that were `skipped` in
  the round before while none that failed then fails now); then `fail-verify.sh` stops the run. `fmt-fix`
  runs after each fix, and the next round starts again at build. The callers no longer run
  `precheck-tests` (the build stage compiles every test target and finds pending snapshots) or
  a `lint-fix` after `verify`; they keep `fmt-fix-pre-verify`. The step named `verify` has
  verify.sh's shape (`passed`, `checks`, `smokes`) and fills the PR body's `## Verification` and
  `## Smokes`; without one those sections are left out. A passed check's `seconds`, how long
  it took (#4166), shows in that list; base `verify.sh` also records `load_at_start`, the
  1-minute load average when it started, empty when it can't be read. That step may also emit `fix_checks`, the
  commands `fix-verify` may run to check its fix (base `verify.sh` builds it from
  [`[fix]`](#checks-the-fixer-runs-fix)); without it fix-verify runs no checks. `fix-verify`
  runs `as = "developer"` and commits conventional-commit subjects; `lint-fix-impl` runs with
  no `as`. `hook_verify_runs` counts the rounds, lint-fix rounds included. A stop in a stage (its
  script exiting non-zero) resumes with a plain resume, which runs that stage again. After
  `fail-verify`, fix the cause (commit any change you make to tracked files in the
  worktree: a later `fmt-fix.sh` step, such as ticket-to-pr's, stops the run on uncommitted
  ones, and a run that never reaches one leaves them uncommitted) and resume the root run with
  `--from-step` set to its own step that was running when it stopped,
  which is the outermost call that led to the stop: `workflow:verify` for ticket-to-pr's own
  verify, `workflow:iterate-pr` when the stop was inside iterate-pr. That step starts fresh,
  even when nothing in the worktree changed. Under `verify-and-merge`, push the fix and start a
  new run instead. A run of `verify` itself has no such call: use
  `--from-step verify-build`, its first step. A repo with its own `verify.wf` gets only the
  steps that file has. It may ignore `defer_device`: its device checks then run after every
  round of review fixes, as before #4117. It may ignore `early_device` too: its device checks
  then run `run` before the PR, as before #4470.
- **`verify-at-approval`.** Callers read the result of its step named `push`: iterate-pr's
  `while push.pushed_new_commits` loops again after a device fix it pushed, so the next cycle
  reviews it. A replacement must keep that name for its push, and fail when the device stage
  fails and can't be fixed.
- **`ci-at-approval`.** The same holds for its `push`. A replacement must also fail when CI doesn't
  pass and nothing was pushed: iterate-pr would otherwise end as approved.
- **`lint-fix`.** The base calls it only in `iterate-pr`, after a rebase that pulled commits.
  A repo that replaced only `lint-fix` no longer has it run before or after `verify`: put the
  lint commands in `verify.toml` (`[commands] lint`), which `verify-lint` runs. It fails after
  `max_iterations` (3) rounds of
  `lint-fix-impl`, which runs with no `as` (the run's default identity). It fails earlier,
  at the first round where `lint-fix-impl` leaves the worktree unchanged (HEAD, uncommitted
  changes and untracked files, compared by `lint-fix-progress.sh`) while lint still fails,
  with the agent's explanation and the lint failure in the step error (#3667). Resume after
  a stop as for `verify` above: `--from-step` names the root run's own step that was running.
  A run of `lint-fix` itself uses `--from-step analyze-lint`, its first step. Its last step's
  `lint_fixed` marker is no longer read by the base.
- **`rebase-worktree`.** Callers read `rebase-worktree.pulled_new_commits`. A `call workflow`
  step's markers are those of the child's **last completed** step, so that step must emit
  `pulled_new_commits` when it pushed (the base's `push-rebased.sh`, `as = "developer"`).
  The base's optional `hook-after-rebase` call comes just before that `push`, so `push` stays
  the last step (#4547); a replacement that calls the hook must keep it before its push too.
  The base's `push-rebased.sh` and `push.sh` (iterate-pr, quick-fix-pr) refuse to push the base
  branch, a detached HEAD or a branch other than `worktree_branch`, and push with
  `--force-with-lease=<branch>:<sha>` on the commit the worktree last saw (no tracking ref: the
  branch must not exist on origin yet), through `lib-push-guard.sh`, so a repo needs no `push.sh`
  override for that (#3630).
  `resolve-conflicts` runs with no `as`.
- **`qualify-ticket`.** No marker is read. Its `human_review` gate blocks the parent, and it
  fails after 3 rounds of open questions.
- **`release-merge`.** No marker is read. It must merge the PR only at `approved_head` and fail
  when it can't merge. `release` checks the approved head before it (`check-release-head`) and
  the merge after it (`confirm-release-merged`, which fails on a PR that is still open or was
  merged at another head), so a replacement can't skip either. The base's step is
  `merge-release.sh`: `gh pr merge --<merge_method> --match-head-commit <approved_head>`, keeping
  the branch.

A downstream iOS repo replaces `lint-fix` and `verify` with an agent-driven loop. How
`call workflow` passes markers, context and failure to its caller is in
[language.md](../docs/workflow/language.md#call-workflow).

## Diagrams of the main workflows

The two workflows most runs start from, drawn by `conductor workflow diagram` at depth 0 without
validation (each `call workflow` is one node; draw a child with `conductor workflow diagram
<name>`). The blocks are generated from `.conductor/workflows/`: after changing `ticket-to-pr.wf`
or `review-pr.wf`, run `cargo run --bin gen-workflow-diagrams` and commit this file. A test
(`committed_readme_diagrams_are_current` in conductor-core) fails when they are stale.

### ticket-to-pr

<!-- generated: workflow-diagram ticket-to-pr -->
<!-- Generated from .conductor/workflows/ticket-to-pr.wf by `cargo run --bin gen-workflow-diagrams`; don't edit. -->
```mermaid
flowchart TD
  classDef optional stroke-dasharray: 5 5
  classDef cycle stroke-dasharray: 5 5
  classDef error fill:#fde2e2,stroke:#c0392b,color:#000
  start(("start"))
  if_qualify{"if qualify"}
  qualify_ticket("qualify-ticket")
  hook_context_start[["hook-context-start"]]
  hook_at_start("hook-at-start")
  class hook_at_start optional
  plan["plan"]
  if_plan_already_fixed{"if plan.already_fixed"}
  report_already_fixed[["report-already-fixed"]]
  unless_plan_already_fixed{"unless plan.already_fixed"}
  if_plan_needs_decision{"if plan.needs_decision"}
  show_plan_decisions[["show-plan-decisions"]]
  human_review{{"human_review"}}
  implement["implement"]
  check_plan["check-plan"]
  if_check_plan_plan_incomplete{"if check-plan.plan_incomplete"}
  complete_plan["complete-plan"]
  if_merge_base_before_verify{"if merge_base_before_verify"}
  merge_base_before_verify[["merge-base-before-verify"]]
  fmt_fix_pre_verify[["fmt-fix-pre-verify"]]
  verify("verify")
  fmt_fix[["fmt-fix"]]
  check_measurements[["check-measurements"]]
  if_check_measurements_measurements_missing{"if check-measurements.measurements_missing"}
  take_measurements["take-measurements"]
  hook_context[["hook-context"]]
  hook_before_push("hook-before-push")
  class hook_before_push optional
  push_and_pr[["push-and-pr"]]
  unless_push_and_pr_no_changes{"unless push-and-pr.no_changes"}
  hook_context_2[["hook-context"]]
  hook_after_pr_opened("hook-after-pr-opened")
  class hook_after_pr_opened optional
  iterate_pr("iterate-pr")
  if_auto_merge{"if auto_merge"}
  pr_checks{{"pr_checks"}}
  pr_approval{{"pr_approval"}}
  rebase_worktree("rebase-worktree")
  if_rebase_worktree_pulled_new_commits{"if rebase-worktree.pulled_new_commits"}
  iterate_pr_2("iterate-pr")
  pr_checks_2{{"pr_checks"}}
  merge_and_close[["merge-and-close"]]
  hook_context_3[["hook-context"]]
  hook_after_pr("hook-after-pr")
  class hook_after_pr optional
  done(("end"))
  start --> if_qualify
  if_qualify -->|"qualify"| qualify_ticket
  qualify_ticket --> hook_context_start
  if_qualify -->|"else"| hook_context_start
  hook_context_start --> hook_at_start
  hook_at_start --> plan
  plan --> if_plan_already_fixed
  if_plan_already_fixed -->|"plan.already_fixed"| report_already_fixed
  report_already_fixed --> unless_plan_already_fixed
  if_plan_already_fixed -->|"else"| unless_plan_already_fixed
  unless_plan_already_fixed -->|"not plan.already_fixed"| if_plan_needs_decision
  if_plan_needs_decision -->|"plan.needs_decision"| show_plan_decisions
  show_plan_decisions --> human_review
  human_review --> implement
  if_plan_needs_decision -->|"else"| implement
  implement --> check_plan
  check_plan --> if_check_plan_plan_incomplete
  if_check_plan_plan_incomplete -->|"check-plan.plan_incomplete"| complete_plan
  complete_plan --> if_merge_base_before_verify
  if_check_plan_plan_incomplete -->|"else"| if_merge_base_before_verify
  if_merge_base_before_verify -->|"merge_base_before_verify"| merge_base_before_verify
  merge_base_before_verify --> fmt_fix_pre_verify
  if_merge_base_before_verify -->|"else"| fmt_fix_pre_verify
  fmt_fix_pre_verify --> verify
  verify --> fmt_fix
  fmt_fix --> check_measurements
  check_measurements --> if_check_measurements_measurements_missing
  if_check_measurements_measurements_missing -->|"check-measurements.measurements_missing"| take_measurements
  take_measurements --> hook_context
  if_check_measurements_measurements_missing -->|"else"| hook_context
  hook_context --> hook_before_push
  hook_before_push --> push_and_pr
  push_and_pr --> unless_push_and_pr_no_changes
  unless_push_and_pr_no_changes -->|"not push-and-pr.no_changes"| hook_context_2
  hook_context_2 --> hook_after_pr_opened
  hook_after_pr_opened --> iterate_pr
  iterate_pr --> if_auto_merge
  if_auto_merge -->|"auto_merge"| pr_checks
  pr_checks --> pr_approval
  pr_approval --> rebase_worktree
  rebase_worktree --> if_rebase_worktree_pulled_new_commits
  if_rebase_worktree_pulled_new_commits -->|"rebase-worktree.pulled_new_commits"| iterate_pr_2
  iterate_pr_2 --> pr_checks_2
  if_rebase_worktree_pulled_new_commits -->|"else"| pr_checks_2
  pr_checks_2 --> merge_and_close
  merge_and_close --> hook_context_3
  if_auto_merge -->|"else"| hook_context_3
  hook_context_3 --> hook_after_pr
  hook_after_pr --> done
  unless_push_and_pr_no_changes -->|"push-and-pr.no_changes"| done
  unless_plan_already_fixed -->|"plan.already_fixed"| done
```
<!-- end generated -->

### review-pr

<!-- generated: workflow-diagram review-pr -->
<!-- Generated from .conductor/workflows/review-pr.wf by `cargo run --bin gen-workflow-diagrams`; don't edit. -->
```mermaid
flowchart TD
  classDef optional stroke-dasharray: 5 5
  classDef cycle stroke-dasharray: 5 5
  classDef error fill:#fde2e2,stroke:#c0392b,color:#000
  start(("start"))
  resolve_pr_base[["resolve-pr-base"]]
  resolve_scope[["resolve-scope"]]
  fetch_previous_round[["fetch-previous-round"]]
  fetch_plan_decisions[["fetch-plan-decisions"]]
  pipeline_notice[["pipeline-notice"]]
  detect_file_types[["detect-file-types"]]
  detect_workflow_changes[["detect-workflow-changes"]]
  detect_removed_tests[["detect-removed-tests"]]
  select_reviewers[["select-reviewers"]]
  if_detect_workflow_changes_has_workflow_changes{"if detect-workflow-changes.has_workflow_changes"}
  unless_select_reviewers_skip_validate_workflows{"unless select-reviewers.skip_validate_workflows"}
  validate_workflows[["validate-workflows"]]
  hook_before_review("hook-before-review")
  class hook_before_review optional
  unless_select_reviewers_subset{"unless select-reviewers.subset"}
  subgraph par_review_architecture["parallel"]
    review_architecture["review-architecture"]
    review_dry_abstraction["review-dry-abstraction"]
    review_security["review-security"]
    review_performance["review-performance"]
    review_error_handling["review-error-handling"]
    review_test_coverage["review-test-coverage"]
    review_workflow_semantics["review-workflow-semantics"]
  end
  if_select_reviewers_subset{"if select-reviewers.subset"}
  subgraph par_review_architecture_2["parallel"]
    review_architecture_2["review-architecture"]
    review_dry_abstraction_2["review-dry-abstraction"]
    review_security_2["review-security"]
    review_performance_2["review-performance"]
    review_error_handling_2["review-error-handling"]
    review_test_coverage_2["review-test-coverage"]
    review_workflow_semantics_2["review-workflow-semantics"]
  end
  unless_select_reviewers_skip_hooks{"unless select-reviewers.skip_hooks"}
  hook_reviewers("hook-reviewers")
  class hook_reviewers optional
  fetch_pr_replies[["fetch-pr-replies"]]
  if_fetch_pr_replies_needs_reply_check{"if fetch-pr-replies.needs_reply_check"}
  review_reply_check["review-reply-check"]
  accepted_tests[["accepted-tests"]]
  review_aggregator[["review-aggregator"]]
  submit_review[["submit-review"]]
  done(("end"))
  start --> resolve_pr_base
  resolve_pr_base --> resolve_scope
  resolve_scope --> fetch_previous_round
  fetch_previous_round --> fetch_plan_decisions
  fetch_plan_decisions --> pipeline_notice
  pipeline_notice --> detect_file_types
  detect_file_types --> detect_workflow_changes
  detect_workflow_changes --> detect_removed_tests
  detect_removed_tests --> select_reviewers
  select_reviewers --> if_detect_workflow_changes_has_workflow_changes
  if_detect_workflow_changes_has_workflow_changes -->|"detect-workflow-changes.has_workflow_changes"| unless_select_reviewers_skip_validate_workflows
  unless_select_reviewers_skip_validate_workflows -->|"not select-reviewers.skip_validate_workflows"| validate_workflows
  validate_workflows --> hook_before_review
  unless_select_reviewers_skip_validate_workflows -->|"select-reviewers.skip_validate_workflows"| hook_before_review
  if_detect_workflow_changes_has_workflow_changes -->|"else"| hook_before_review
  hook_before_review --> unless_select_reviewers_subset
  unless_select_reviewers_subset -->|"not select-reviewers.subset"| review_architecture
  unless_select_reviewers_subset -->|"not select-reviewers.subset"| review_dry_abstraction
  unless_select_reviewers_subset -->|"not select-reviewers.subset, if detect-file-types.has_security_changes"| review_security
  unless_select_reviewers_subset -->|"not select-reviewers.subset, if detect-file-types.has_code_changes"| review_performance
  unless_select_reviewers_subset -->|"not select-reviewers.subset, if detect-file-types.has_code_changes"| review_error_handling
  unless_select_reviewers_subset -->|"not select-reviewers.subset, if detect-file-types.has_code_changes"| review_test_coverage
  unless_select_reviewers_subset -->|"not select-reviewers.subset, if detect-workflow-changes.has_workflow_changes"| review_workflow_semantics
  review_architecture --> if_select_reviewers_subset
  review_dry_abstraction --> if_select_reviewers_subset
  review_security --> if_select_reviewers_subset
  review_performance --> if_select_reviewers_subset
  review_error_handling --> if_select_reviewers_subset
  review_test_coverage --> if_select_reviewers_subset
  review_workflow_semantics --> if_select_reviewers_subset
  unless_select_reviewers_subset -->|"select-reviewers.subset"| if_select_reviewers_subset
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_architecture"| review_architecture_2
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_dry_abstraction"| review_dry_abstraction_2
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_security"| review_security_2
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_performance"| review_performance_2
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_error_handling"| review_error_handling_2
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_test_coverage"| review_test_coverage_2
  if_select_reviewers_subset -->|"select-reviewers.subset, if select-reviewers.run_review_workflow_semantics"| review_workflow_semantics_2
  review_architecture_2 --> unless_select_reviewers_skip_hooks
  review_dry_abstraction_2 --> unless_select_reviewers_skip_hooks
  review_security_2 --> unless_select_reviewers_skip_hooks
  review_performance_2 --> unless_select_reviewers_skip_hooks
  review_error_handling_2 --> unless_select_reviewers_skip_hooks
  review_test_coverage_2 --> unless_select_reviewers_skip_hooks
  review_workflow_semantics_2 --> unless_select_reviewers_skip_hooks
  if_select_reviewers_subset -->|"else"| unless_select_reviewers_skip_hooks
  unless_select_reviewers_skip_hooks -->|"not select-reviewers.skip_hooks"| hook_reviewers
  hook_reviewers --> fetch_pr_replies
  unless_select_reviewers_skip_hooks -->|"select-reviewers.skip_hooks"| fetch_pr_replies
  fetch_pr_replies --> if_fetch_pr_replies_needs_reply_check
  if_fetch_pr_replies_needs_reply_check -->|"fetch-pr-replies.needs_reply_check"| review_reply_check
  review_reply_check --> accepted_tests
  if_fetch_pr_replies_needs_reply_check -->|"else"| accepted_tests
  accepted_tests --> review_aggregator
  review_aggregator --> submit_review
  submit_review --> done
```
<!-- end generated -->

## Release workflow

`release` takes a finished release branch to a merged release PR (#3842). It runs in a worktree
cut from the release branch, never on the release branch itself:

```bash
conductor worktree create <repo> chore-release-X.Y.Z --from release/X.Y.Z
conductor workflow run release <repo> chore-release-X.Y.Z --wait --json
```

(A worktree named `release-X.Y.Z` maps to the `release/X.Y.Z` branch and collides with it.) The
optional `version` input must match the branch; by default it is the branch's suffix, `X.Y.Z`,
`X.Y` or a SemVer pre-release `X.Y.Z-<pre>` such as `0.24.0-alpha` or `1.2.3-rc.1` (dot-separated
`[0-9A-Za-z-]` identifiers, no leading zeros in numeric ones; build metadata, `+…`, is refused).
The suffix is kept as it is in the milestone, the notes and the PR title, never cut to `X.Y.Z`;
`lib-version.sh` holds the check and a SemVer comparison (`0.24.0-alpha` < `0.24.0`) for hooks
that need one (#4294). The optional `local_suite` input (`false` by default) is passed to the test
and CI hooks, for a repo that leaves its full tests to the release PR's CI: `true` asks for them on
the machine before the push. The run's base branch, `{{feature_base_branch}}`, is the release branch. The worktree's own
branch is never pushed: the release commit goes to `release/X.Y.Z` as a fast-forward.

### Steps

Each step is separate and named, so the TUI and the iPhone app show where a run is and what
stopped it.

| Step | What it does |
|---|---|
| `check-release-ready` | Refuses, with every reason it finds: a base branch that isn't `release/<version>`, a version input that doesn't match it, a milestone queue item of this repo on the release branch that isn't merged, closed or cancelled (other repos' and other bases' items don't stop it), a milestone that is missing or has open issues, a PR open against the release branch, a release branch that lacks the default branch, a failing check on the branch's head (running ones are waited for up to 10 minutes), uncommitted changes, or a worktree that diverged from the branch. Fast-forwards a worktree that is behind. Notes, but allows, a branch with no checks. Raises `release_pr_open` when a run already opened the release PR. |
| `hook-release-check` | The repo's extra checks (optional). |
| `hook-release-test` | The repo's tests (optional). A failure stops the run before anything is pushed. |
| `record-release-tested` | Records the `origin/<release>` tip the tests ran on as `release_tested_sha`. Refuses when HEAD doesn't contain that tip: someone pushed during the tests, or the worktree wasn't fast-forwarded. It runs after the test hook, because a resume reruns the failed hook but not the steps before it. |
| `hook-release-version` | The version commit, in the worktree (optional). |
| `push-release` | Pushes HEAD to the release branch with `--force-with-lease` on `record-release-tested`'s tip, the one the tests ran on (`check-release-ready`'s for a run without it). Nothing when the branch is HEAD already; refuses when the branch moved after the tests, since a resume can't test the new tip. |
| `fetch-release-changes`, `write-release-notes` | Skipped when the release PR is already open. The script gathers the merged PRs, the issues they close, the previous release's notes and the test results into one file in the git dir; the agent, the only model step the base adds, writes the notes in the previous release's format and lists the breaking changes (schema `release-notes`). |
| `open-release-pr` | Opens `release: X.Y.Z`, release branch into the default branch, with the notes and a `<!-- release-pr-only -->` block holding the merge method and the test results. An open release PR is reused, unchanged. Its head must be the pushed HEAD: the step waits up to about a minute for GitHub to show it, then refuses. Resume from this step if GitHub was only slow; run the release again if someone pushed to the branch. |
| `wait-for-release-checks` | `wait-for-pr-checks.sh` on the release PR, with `WAIT_ALL_CHECKS = "true"`: waits until every check on the head has finished, required or not, for up to 45 minutes. A required check that fails, or is still running then, raises `checks_failed` (`ON_FAIL = "report"`), and the run stops after the next step. Any other check doesn't stop it by itself; the gate lists it ([below](#checks-at-the-release-gate)). |
| `hook-release-ci` | The repo's look at CI's result for the release commit (optional). It can stop the run with more to go on, and run what CI didn't. |
| `stop-release-checks` | Only after `checks_failed`: always stops the run, with the wait's reason, so a repo without the hook stops as before and nothing reaches the gate. After rerunning the CI job, resume with `--from-step wait-for-release-checks`: a plain resume keeps the old result. |
| `release-gate-prompt`, gate `human_review` | Asks a person. The prompt: the version, the PR link, the head the answer is for, what to check first, the [checks](#checks-at-the-release-gate), each test result, the breaking changes, the hooks' notes and what each answer does. Timeout 72 hours. Nothing reaches the default branch without an approval. |
| `record-release-rejection` | After a rejection: posts the note on the PR (once), leaves the PR open and stops the run with the note. |
| `check-release-head` | The PR is open, targets the default branch, and its head and the branch's are the approved head; no required check is failing or running. A PR already merged at that head passes (a resume). |
| `release-merge` | A [replaceable](#replaceable-workflows) child: the base merges by `[release] merge_method` with `--match-head-commit`. |
| `confirm-release-merged` | The PR is merged, at the approved head. It waits up to about a minute for GitHub to report that. A merge at another head fails loudly. |
| `hook-release-after-merge` | The repo's steps after the merge (optional). The release branch is still there. |
| `delete-release-branch` | Deletes `release/<version>` on origin, with `--force-with-lease` on the approved head, and the local branch of that name in the registered checkout when no worktree has it checked out and all its commits are in the approved head (#4783). It keeps the branch on origin, and says why, when its tip isn't the approved head (something was pushed after the merge), when an open PR has it as its base (deleting a PR's base closes the PR) or its head, when `gh` can't tell, or when origin refuses the push, as a branch rule that only admins may bypass does. It never fails: a branch already gone counts as done, so a resume passes, and each branch it keeps or can't delete becomes a `release_manual_step` that names it and the reason. A dry run deletes nothing and prints what it would delete. `[release] deletes_branch = false` keeps both branches. |
| `release-done` | Runs `conductor tickets sync <repo>` (not in a dry run; a failure only warns), which with conductor 0.47.2 or later also asks the API server to sync the milestones, so the apps stop showing the closed one at once. Then prints the merge and the steps left by hand: the `[release] after_merge` lines, then each hook's `release_manual_step`, else closing the milestone; removing the worktree last. |

A resumed run skips what is done: the version hook must skip a commit that is already there,
`push-release` pushes nothing twice, and `open-release-pr` reuses the PR. A second run after the
PR was opened does the same.

After a failed `hook-release-test`, fix the cause, merge the fix into the release branch,
fast-forward the release worktree to it, and resume: the tests run again on the new tip, and
`push-release` leases on it.

### Checks at the release gate

Above the tests, the gate prompt says how the checks on the release PR's head ended (#4105), from
the `check_results` that `wait-for-release-checks` puts in its output:

| The prompt says | When |
|---|---|
| **Checks:** All 8 checks passed. | None failed and none were unfinished. Skipped ones are counted in brackets. |
| **Failed checks:** | One line per failed or cancelled check that isn't required, with its name and link. |
| **Checks not finished:** | One line per check that isn't required and was still running when the wait ended. |
| **Checks:** None were reported on this head. | The PR has no checks. |
| **Checks:** Not read in this run; look at the PR. | There is no `check_results`: a dry run, or a repo's own older copy of `wait-for-pr-checks.sh`. |

The prompt is written once, so it doesn't show a check that fails while the gate waits for an
answer. A repo with no checks, or with [`[ci] runs_on_prs = false`](#prs-that-run-no-ci), waits no
longer than it would for the required checks alone.

### Hooks

Each is an optional `call workflow`, skipped when no layer has it, and gets the same inputs as
strings: `version`, `release_branch`, `default_branch`, `start_sha` (the tip `check-release-ready`
read at the start; after a resume the tests may have run on a later one) and `repo`
(`owner/name`). `hook-release-test` also gets `local_suite`; `hook-release-ci` gets `pr_number`,
`pr_url`, `head_sha` (the release commit on the PR) and `local_suite`; `hook-release-after-merge`
gets `pr_number`, `pr_url`, `head_sha` (the approved head) and `merge_commit`. A hook declares the ones it reads with `default = ""`. In a
dry-run smoke the scripts that set them are skipped, so a hook gets the literal `{{release_*}}`
text there, as with the [caller values](#caller-values).

| Hook | Runs | Use it for |
|---|---|---|
| `hook-release-check` | after `check-release-ready` | checks the base doesn't know: conductor-ai refuses a migration in a patch release |
| `hook-release-test` | after `hook-release-check` | the suite and smokes; with `local_suite` true, also tests the repo otherwise leaves to CI |
| `hook-release-version` | after the tests, before `push-release` | the version commit; skip it when it is already there |
| `hook-release-ci` | after `wait-for-release-checks`, before the gate; also when a required check failed | stopping on a failed check that isn't required, running what CI didn't, and a gate note that says where each check ran |
| `hook-release-after-merge` | after `confirm-release-merged`, before `delete-release-branch`, so the release branch is still there | anything the run may do after the merge, and the steps a person must do |

Conventions, read from the run's `prior_contexts` (a hook's steps reach the parent one level up):

- **Test results.** Each step of `hook-release-test` named `release-test-*` puts a one-line result
  in its FLOW_OUTPUT `context`: `"512 tests passed"`, a smoke's run ID. The notes, the PR's
  `release-pr-only` block and the gate list them. With no test hook they say no tests ran.
- **Gate notes.** Any hook step can export a string field `release_gate_note`, for example
  conductor-ai's `"Migration: no."`. The gate lists each one.
- **Manual steps.** Any hook step can export `release_manual_step`; `release-done` prints each.
  The base's `delete-release-branch` exports one too, for a release branch it kept or couldn't
  delete.
- **Refusing.** A hook refuses by writing `FLOW_STOP: <reason>` as its last stderr line and exiting
  non-zero: the run stops with the reason. A failing hook fails the run.
- **Idempotent.** A completed hook isn't run again on resume, and a failed one is. A version hook
  must make no second commit.
- Don't export a field named like the workflow's own `release_*` values (`release_version`,
  `release_pr_number`, `release_tested_sha`, …): a child step's exports reach the parent and would
  replace them.

conductor-ai fills all five: `release-check-migration.sh` (no conductor migration and no raised
runkon schema in a patch release, and the gate's migration note), `release-test-suite.sh` (build,
the workspace tests, clippy, fmt and `.conductor/tests/run.sh`, only with `local_suite`), `release-test-smokes.sh` (the
dry-run smokes through `smoke-workflows.sh`, on a copy of the home when the release adds a
migration), `release-test-downstream.sh` (`scripts/release/smoke-downstream.sh` with the branch
build, refused rather than run against a newer real database), `release-bump.sh` (`bump.sh`,
skipped when HEAD is the release commit), `release-version-checks.sh` (the tests that depend on the
version, run on the release commit before the push), `release-ci-checks.sh` (what CI ran on the
release commit; the rest runs on the machine, [What runs where](../docs/releasing.md#what-runs-where)) and `release-after-merge.sh` (the `finish.sh` step, which
the run never runs: it reinstalls the `conductor` the run uses). They are in `exclude`.

### Settings: `[release]`

```toml
# .conductor/pipeline.toml
[release]
milestone = "{version}"        # the GitHub milestone that must have no open issues; "" skips the check
merge_method = "rebase"        # rebase (default), squash or merge: how the base release-merge merges
check_before_merge = "Test the {version} build on a real iPhone."   # shown at the gate under "Check first"
after_merge = ["Tag v{version}.", "Close the {version} milestone."]  # printed by release-done
tag = "v{version}"             # the tag a release ships with, which the queue waits for
deletes_branch = true          # false keeps release/<version> on origin and in the checkout after the merge
```

- `{version}` is replaced in every value. Every key is optional; the defaults are the comments'.
- **Read from the release branch** (`origin/release/X.Y.Z`, fetched first) by
  `lib-release-config.sh`, never from the worktree or the environment, so what is released decides
  its own process. An unknown key, a value that isn't a string (or for `after_merge` an array of
  strings) or another `merge_method` refuses the run; conductor refuses the same file.
- A `pipeline.toml` with only a `[release]` table (no `base`) is allowed.
- It needs base 0.32.0 or later and the binary from the same release: older binaries refuse a
  `pipeline.toml` with a `[release]` table, so upgrade every installed binary before committing one.
  The base's scripts call no new `conductor` subcommand, so `min_conductor` stays.
- **`tag`** (#4476) names the tag a release ships with. The queue counts a release as shipped once
  its release PR merged and this tag is on the default branch, and `queue add --after-release`
  knows a release by it once its branch is gone ([Waiting for a release to
  ship](../docs/queue.md#waiting-for-a-release-to-ship)). Unlike the other keys, the queue reads it
  from the repo's **registered checkout**, as it reads `[queue]`, because the release branch may be
  gone once the release has shipped. It must contain `{version}`, and apart from it only ASCII
  letters, digits, `.`, `-`, `_` and `/`; any other value is refused with an error naming
  `[release] tag`. A repo that tags each crate, as runkon does (`<crate>-v<version>`), names one
  crate's tag: `tag = "runkon-flow-v{version}"`. `lib-release-config.sh` accepts the key (as
  `RC_TAG`) from base 0.46.1; an older base's `release` workflow refuses it. Only binaries
  from the same release on accept it too: older ones refuse a
  `pipeline.toml` with `[release] tag`, so upgrade every installed binary before committing one.
  No new subcommand, so `min_conductor` stays.
- **`deletes_branch`** (#4783), a boolean, default `true`: whether `delete-release-branch` deletes
  `release/<version>` on origin and in the registered checkout once the PR merged. `false` keeps
  both, for a repo that goes on working on its release branches, with no manual step. Tags and the
  branches of earlier releases always stay. `merge-release.sh` doesn't delete the branch: a repo
  may replace `release-merge`, and its `hook-release-after-merge` may still need the branch. A
  string such as `"true"` is refused. Only binaries from the same release on accept the key:
  older ones refuse a `pipeline.toml` that sets it, so upgrade every installed binary before
  committing one. No new subcommand, so `min_conductor` stays.

How the other repos fit, as `test-release.sh`'s fixtures show (their hook files are their own
follow-up issues):

- **`ios-app-milestone`** (the iPhone app's repo): the defaults, plus `check_before_merge` for the
  test on a real iPhone, `after_merge` for the tag, the GitHub release and the milestone, and a
  `hook-release-version` that sets only `MARKETING_VERSION`.
- **`ios-app-fix-version`** (a downstream iOS repo that uses Jira): `milestone = ""` (its releases
  are Jira Fix Versions), a `release/X.Y` branch, `check_before_merge` for the App Store
  submission, and its own `release-merge.wf` that runs
  `scripts/merge-release.py --check`, then `scripts/merge-release.py`. Its version is checked by
  that script, so it needs no version hook.

### Dry run

A dry run (`--dry-run`, or `conductor workflow validate --dry-run release`) skips every script and
auto-approves the gate, so nothing is pushed, opened or merged; `validate --dry-run` stops at
`write-release-notes`. Each script also honours `DRY_RUN` when run by hand: it prints the push, the
PR body, the merge or the comment instead.

### When the workflow can't be used

A release's own changes can break the workflow, and it is read from the release branch being
released. Each repo keeps its manual release steps documented as the fallback; conductor-ai's are
in [docs/releasing.md](../docs/releasing.md).

## Known gaps

Still conductor-ai-specific after `verify.toml`: `lib-branch-home.sh` looks for
`conductor-base/src/db_base/migrations.rs` (or its place in an older checkout, in `conductor-core`) and, when it is there, compares the schema versions of the
branch's build with the database's (elsewhere it runs no conductor and uses the real home). A repo without a `Cargo.toml` sets
`[commands]` in `verify.toml` instead of overriding `verify.sh`, `analyze-lint.sh` and
`fmt-fix.sh` (#3625).

The hook points are the ones above (replacing `verify.wf` covers the verify stage). Others a repo might want, such as after the review
(`hook-after-review`), are not defined until a real fork needs one. The
runkon and other downstream repos' migrations to the base follow the 0.24.0 release.

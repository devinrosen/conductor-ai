# Pipeline base

The generic part of conductor-ai's `.conductor/` (workflows, scripts, agents, prompts,
schemas and the fixture tests), packaged as a versioned **pipeline base** so other repos can
pin it instead of keeping hand-ported copies. Part 2 of #3088.

## What is in it

`base.toml` defines the base: a `version` kept equal to the workspace version, and an
`exclude` list of conductor-ai-specific paths (schema diagram, DB-migration reviewer,
scripts that hardcode cargo or conductor-web, release-script tests). Everything else tracked
under `.conductor/{workflows,scripts,agents,prompts,schemas,tests}` is in the base. Top-level
`.conductor/*` files (`verify-recipe.md`, `quality-config.toml`) are per-repo configuration
and are never in it.

The base stays in conductor-ai and no file moved: conductor-ai's own pipeline runs from
`.conductor/` unchanged. A separate repo would add a second release cycle and split the
scripts from their tests. The base is the development pipeline for code repos that use
conductor; domain pipelines (communication, business processes) are separate.

The packaged base must pass its own fixture tests. `.conductor/tests/test-pipeline-base.sh`
packages `HEAD`, extracts it and runs the extracted `tests/run.sh`.

## Release

`scripts/release/package-base.sh X.Y.Z <outdir>` builds, from the committed tree:

- `conductor-pipeline-base-X.Y.Z.tar.gz`: `.conductor/<dirs>/...` plus
  `.conductor/pipeline-base.toml`, a manifest stamped with `version` and the source `commit`.
- `conductor-pipeline-base-X.Y.Z.tar.gz.sha256`: its SHA-256 in `sha256sum` format.

`scripts/release/bump.sh` bumps `version` here with the crates, and the Release workflow
packages the base before it tags and attaches both files to the GitHub release.
`scripts/release/finish.sh` checks the assets exist and runs `conductor pipeline fetch`.

## Pin and fetch

A repo pins a version in `.conductor/pipeline.toml`:

```toml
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

The checksum comes from the same release as the tarball, so it guards against corrupt or
mismatched downloads, not against a compromised release. The trust root is GitHub's TLS and
the `v*` tag ruleset.

## Layered resolution

A run in a repo that pins a base looks each workflow (including `call workflow` children),
script, agent, prompt snippet and schema up in this order, first match wins:

1. the run's worktree,
2. the repo checkout,
3. the pinned base's cache (`~/.conductor/pipeline-base/<version>/`, laid out as `.conductor/...`).

A repo file shadows a base file with the same path, so a repo with only `pipeline.toml` runs
the base as is, and one extra file overrides one base file. `conductor pipeline drift` lists
the overrides, and no longer counts base files the repo doesn't copy as drift ("from base").
A hit in the base must stay inside the base (symlinks included). A repo without a pin
behaves as before.

- **Fetch on first use.** A run start, `conductor workflow run` and `conductor workflow
  validate` (including `--dry-run`) fetch the pinned version if it isn't cached. Listings
  (TUI, web, `workflow list`) read the cache only, never download, and skip the base's
  workflows with a warning when the pin isn't cached.
- **One resolution per run.** The run resolves its base once at start and records the base
  version, the base tarball's SHA-256 and the repo files shadowing base files on its
  `workflow_runs` row (`conductor workflow run-show` prints them).
- **Children and resumes use the recorded version.** A child run inherits its parent's base
  (a child retargeted to another repo resolves that repo's own pin); a resume rebuilds the
  roots from the row and never re-reads `pipeline.toml`, so editing the pin mid-run changes
  nothing for the run. A resume fetches the same version again if the cache was deleted and
  refuses a cached base whose checksum differs from the recorded one.
- **Scripts from the base** run with the worktree as their working directory: a script must
  find its siblings with `$(dirname "$0")`.
- **Not frozen.** The worktree and repo layers are still read live at each step, so an edit
  to `.conductor/` that a step makes (an `implement` step editing a script) affects later
  steps. Only the base layer is fixed for the run. Freezing the rest is what #3145 keeps.

## Known gaps

The base copies of `ticket-to-pr`, `iterate-pr` and `quick-fix-pr` call `schema-diagram.sh`
and `review-pr` calls the `review-db-migrations` agent, both excluded from the base. A repo
with only `pipeline.toml` therefore fails the static checks of exactly those workflows until
the workflow extension points (4/4, #3544) replace the steps with hooks. Until then such a
repo adds the two conductor-specific files itself.

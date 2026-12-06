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

## Known gaps

Nothing resolves from the base yet: layered resolution is 3/4. The base copies of
`ticket-to-pr`, `iterate-pr`, `quick-fix-pr` and `review-pr` still call excluded files
(`schema-diagram.sh`, `review-db-migrations`); workflow extension points (4/4) make them
self-contained.

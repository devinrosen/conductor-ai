-- The pipeline base a workflow run resolved at start (#3543, part 3 of #3088).
-- `pipeline_base_version` and `pipeline_base_sha256` name the pinned base (version and the
-- SHA-256 of its release tarball); children and resumes rebuild their lookup roots from them
-- and a resume refuses a cached base whose checksum differs. `pipeline_overrides` is a JSON
-- array of the repo's `.conductor/` paths that shadow a base file. All NULL for a run in a
-- repo without a pin and for runs from before this migration.
-- One transaction: a crash between the ALTERs must not leave the first column behind, or the
-- guard in migrations.rs would see it and skip the rest.
BEGIN;
ALTER TABLE workflow_runs ADD COLUMN pipeline_base_version TEXT;
ALTER TABLE workflow_runs ADD COLUMN pipeline_base_sha256 TEXT;
ALTER TABLE workflow_runs ADD COLUMN pipeline_overrides TEXT;
COMMIT;

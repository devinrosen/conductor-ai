-- The sessions whose metrics may need an update (#4320): METRICS_CANDIDATES_SQL in
-- session/ingest.rs, which the TUI and web pollers run every 5 seconds. Partial, as only
-- interactive sessions have a transcript, a small part of agent_runs.
CREATE INDEX IF NOT EXISTS idx_agent_runs_transcript
    ON agent_runs(runtime, status) WHERE transcript_path IS NOT NULL;

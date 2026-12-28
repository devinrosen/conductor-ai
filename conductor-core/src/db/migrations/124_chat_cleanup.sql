-- Record who asked for a run, and remove the old chat table.
ALTER TABLE agent_runs ADD COLUMN requested_by TEXT NOT NULL;

DROP TABLE conversations;

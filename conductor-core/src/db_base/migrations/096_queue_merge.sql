-- The queue's merge lane (#3496, part 3 of #3146). `merge_run_id` is the verify-and-merge run
-- for the item's PR, kept apart from `workflow_run_id` (the ticket-to-pr run, which a retry
-- resumes). `sign_off` is 'needed' while the item is parked for a person's sign-off (the review
-- was posted as a COMMENT) and 'given' once `queue approve` recorded it.
ALTER TABLE queue_items ADD COLUMN merge_run_id TEXT REFERENCES workflow_runs(id) ON DELETE SET NULL;
ALTER TABLE queue_items ADD COLUMN sign_off TEXT CHECK (sign_off IN ('needed', 'given'));

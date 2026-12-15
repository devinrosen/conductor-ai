-- A queue item whose ticket run found the ticket already fixed on the base (#3891). JSON
-- {run_id, base, fixed_by, comment_url}: set when the runner parks the item as already fixed,
-- kept when `queue retry --close-as-fixed` closes it, cleared by a start-over or another park.
ALTER TABLE queue_items ADD COLUMN already_fixed TEXT;

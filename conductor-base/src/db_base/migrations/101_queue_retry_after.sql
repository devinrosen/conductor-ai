-- `conductor queue retry <ticket> --after <other>` and `conductor queue fixing` (#3877).
-- after_*: the queue item (and its ticket, which outlives a removed item) a retry waits for,
-- and the retry applied once it merges (`start_over`, `resume` or `merge_again`). Set only
-- while the item is `pending`. fixing_*: a failed item marked as being fixed, with a note and
-- the time the mark runs out (RFC 3339).
ALTER TABLE queue_items ADD COLUMN after_item_id TEXT;
ALTER TABLE queue_items ADD COLUMN after_ticket_id TEXT;
ALTER TABLE queue_items ADD COLUMN after_action TEXT;
ALTER TABLE queue_items ADD COLUMN fixing_note TEXT;
ALTER TABLE queue_items ADD COLUMN fixing_since TEXT;
ALTER TABLE queue_items ADD COLUMN fixing_until TEXT;

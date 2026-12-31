-- `conductor queue hold <ticket> --after <other>` (#3933): an item's merge waits for another
-- queue item to be done. hold_item_id: the queue item waited for; hold_ticket_id: its ticket,
-- which still names it once the item is removed. hold_ended: why a hold ended without the other
-- item merging, kept until the held item reaches `approved` and is parked as a failed merge.
ALTER TABLE queue_items ADD COLUMN hold_item_id TEXT;
ALTER TABLE queue_items ADD COLUMN hold_ticket_id TEXT;
ALTER TABLE queue_items ADD COLUMN hold_ended TEXT;

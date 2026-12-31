-- The queue checks that a ticket is ready before it starts it (#3872).
-- ticket_checks: one verdict per ticket, kept across a runner restart and a remove and re-add.
-- fingerprint: sha256 of the ticket's title, body and comments (the check's own assessment
-- comment left out) when it was checked. A failed check is not a verdict and writes no row.
CREATE TABLE IF NOT EXISTS ticket_checks (
    ticket_id   TEXT PRIMARY KEY REFERENCES tickets(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    verdict     TEXT NOT NULL CHECK (verdict IN ('ready','not_ready')),
    questions   TEXT,
    run_id      TEXT,
    checked_at  TEXT NOT NULL
);
-- queue_items.check_*: an item's check. check_state is NULL when the item isn't checked (the
-- check turned off, or a row from before #3872), else due, checking, passed, held, failed,
-- skipped or overridden. check_run_id: the qualify-ticket-comment run. check_note: why a
-- failed check didn't check the ticket. check_fingerprint: the fingerprint taken when the
-- check launched, stored with its verdict.
ALTER TABLE queue_items ADD COLUMN check_state TEXT;
ALTER TABLE queue_items ADD COLUMN check_run_id TEXT;
ALTER TABLE queue_items ADD COLUMN check_note TEXT;
ALTER TABLE queue_items ADD COLUMN check_fingerprint TEXT;

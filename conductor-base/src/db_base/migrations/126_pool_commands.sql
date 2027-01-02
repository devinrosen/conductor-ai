-- What conductor knows about a command started with `conductor queue pool run` (#4808), by the
-- ID of its runkon-pool `Holder::Process`. The pool tables are runkon-pool's and keep only the
-- holder's ID and label; this keeps the rest for the pool list's `command`.
--
-- A command writes its row each time it asks for a place and deletes it when it leaves. A row
-- whose holder is in no pool, written longer ago than a place's lease, is deleted by the next
-- command that polls and by the queue runner, so a killed command leaves none for good.
CREATE TABLE IF NOT EXISTS queue_pool_commands (
    holder_id  TEXT PRIMARY KEY,
    -- The command's program without its directory and arguments, as the label shows it.
    program    TEXT NOT NULL,
    -- The command's `--label`; NULL without one.
    purpose    TEXT,
    -- The innermost run and its step that started it; both NULL outside a run. No foreign key: a
    -- run that is deleted must not make a write fail.
    run_id     TEXT,
    step       TEXT,
    -- RFC 3339: the command's last ask for a place.
    written_at TEXT NOT NULL
);

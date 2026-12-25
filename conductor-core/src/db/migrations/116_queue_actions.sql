-- Who answered a gate or changed a queue item, and when (#4004): one row for each gate approval
-- or rejection, `queue approve`, retry, fixing mark (set or cleared) and recheck that a person or
-- an agent asked for. The queue runner and workflows answer through none of these, so they add no
-- row. Rows are only added. queue/actor.rs has all SQL on the table; `queue recap` reads it.
-- An action from before this migration has no row: the recap shows it as "not recorded".
CREATE TABLE IF NOT EXISTS queue_actions (
    -- ULID.
    id        TEXT PRIMARY KEY,
    -- RFC 3339.
    at        TEXT NOT NULL,
    actor     TEXT NOT NULL CHECK (actor IN ('person', 'agent')),
    -- gate_approve, gate_reject, approve, retry, fixing, fixing_clear or recheck.
    kind      TEXT NOT NULL,
    -- The repo of the item, or of the gate's run.
    repo_id   TEXT,
    -- The queue item, when there is one. Not a foreign key: the item may be removed later.
    item_id   TEXT,
    -- The item's ticket at the time.
    ticket    TEXT,
    -- A gate answer: the run that holds the gate, and its step.
    run_id    TEXT,
    step_id   TEXT,
    step_name TEXT,
    -- What the action was within its kind: the retry's action, the approval's outcome.
    detail    TEXT,
    -- The gate's feedback or the fixing note. NULL when none was given.
    note      TEXT
);
CREATE INDEX IF NOT EXISTS idx_queue_actions_at ON queue_actions(at);
CREATE INDEX IF NOT EXISTS idx_queue_actions_run_step ON queue_actions(run_id, step_id);

-- When the table was made: a gate answer before this time has no row and is "not recorded", one
-- after it without a row was the runner's or a workflow's own.
INSERT OR IGNORE INTO _conductor_meta (key, value)
VALUES ('queue_actions_since', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));

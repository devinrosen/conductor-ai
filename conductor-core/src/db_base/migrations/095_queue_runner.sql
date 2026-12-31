-- The milestone queue runner's identity and state (#3495, part 2 of #3146). One row, so the
-- runner is one per machine: `queue run` claims it, `queue stop` sets `stop_requested_at`.
CREATE TABLE queue_runner (
    id                    INTEGER PRIMARY KEY CHECK (id = 1),
    pid                   INTEGER,
    started_at            TEXT,
    heartbeat_at          TEXT,
    build                 TEXT,
    stop_requested_at     TEXT,
    admission_hold_until  TEXT,
    admission_message     TEXT,
    last_error            TEXT
);

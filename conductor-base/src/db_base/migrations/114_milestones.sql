-- The open milestones of each GitHub repo, with their issues and what blocks them (#4323), for
-- `GET /api/milestones`. The API server fills them; milestones/store.rs has all SQL on them. The
-- queue doesn't read them: its readiness comes from `ticket_dependencies` and
-- `ticket_unresolved_blockers`.

-- When a repo's milestones were synced. A repo without a row was never synced.
CREATE TABLE IF NOT EXISTS milestone_syncs (
    repo_id      TEXT PRIMARY KEY REFERENCES repos(id) ON DELETE CASCADE,
    -- `owner/name` as GitHub gave it at the last sync, which follows a rename.
    github_repo  TEXT,
    -- The start of the last sync that worked: the stored milestones are at least that new.
    synced_at    TEXT,
    -- The start of the last sync, also one that failed.
    attempted_at TEXT,
    -- When a sync was last asked for: the queue does after a merge.
    requested_at TEXT,
    -- Why the last sync failed.
    error        TEXT
);

CREATE TABLE IF NOT EXISTS milestones (
    repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    number      INTEGER NOT NULL,
    title       TEXT NOT NULL,
    description TEXT,
    url         TEXT NOT NULL,
    PRIMARY KEY (repo_id, number)
);

CREATE TABLE IF NOT EXISTS milestone_tickets (
    repo_id          TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    number           INTEGER NOT NULL,
    milestone_number INTEGER NOT NULL,
    title            TEXT NOT NULL,
    body             TEXT NOT NULL,
    url              TEXT NOT NULL,
    state            TEXT NOT NULL CHECK (state IN ('open', 'done', 'not_planned')),
    -- JSON: `[{"name", "color"}]`.
    labels           TEXT NOT NULL,
    -- It has the `umbrella` label, or a synced ticket names it as its umbrella. The tickets here
    -- that do are in `part_of`.
    umbrella         INTEGER NOT NULL,
    -- The umbrella in its own `Part k/M of #U` header, as `owner/name#U` in lowercase.
    part_of          TEXT,
    PRIMARY KEY (repo_id, number)
);

CREATE TABLE IF NOT EXISTS milestone_ticket_blockers (
    repo_id       TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    -- The blocked ticket.
    ticket_number INTEGER NOT NULL,
    -- `owner/name#N` in lowercase, `part k`, or `unreadable link`.
    reference     TEXT NOT NULL,
    -- Its place in the ticket's list.
    position      INTEGER NOT NULL,
    -- `owner/name` and number of the blocker. NULL when nothing says which issue it is.
    github_repo   TEXT,
    number        INTEGER,
    title         TEXT,
    state         TEXT NOT NULL CHECK (state IN ('open', 'done', 'not_planned', 'unknown')),
    -- The title of its milestone.
    milestone     TEXT,
    -- Why the state is `unknown`.
    error         TEXT,
    PRIMARY KEY (repo_id, ticket_number, reference)
);

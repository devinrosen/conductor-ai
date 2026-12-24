-- The blockers of a ticket that the ticket sync can't resolve to a synced ticket (#4324): the
-- blocker's repo isn't registered, or the blocker was never synced. The queue holds the ticket for
-- them. Every sync tries to resolve all rows again; one that resolves becomes an ordinary
-- `ticket_dependencies` row and leaves this table. tickets/unresolved.rs has all SQL on it.
CREATE TABLE IF NOT EXISTS ticket_unresolved_blockers (
    -- The blocked ticket.
    ticket_id      TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    -- `owner/name#N` in lowercase, `part k`, or `unreadable link`.
    reference      TEXT NOT NULL,
    origin         TEXT NOT NULL CHECK (origin IN ('github_relation', 'github_body')),
    -- Why it wasn't resolved.
    cause          TEXT NOT NULL CHECK (cause IN ('repo_not_registered', 'not_synced',
                       'no_part_header', 'no_matching_part', 'unreadable')),
    -- The blocker's state on GitHub at the last sync of the blocked ticket.
    state          TEXT NOT NULL CHECK (state IN ('open', 'completed', 'not_planned',
                       'not_an_issue', 'unknown')),
    -- Why the state is `unknown`.
    state_error    TEXT,
    title          TEXT,
    synced_at      TEXT NOT NULL,
    -- When a person started the ticket without this blocker (`queue approve`).
    passed_over_at TEXT,
    PRIMARY KEY (ticket_id, reference)
);

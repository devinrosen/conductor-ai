-- The trends of a finished milestone (#4383), as `GET /api/queue/trends` gives them: one row for
-- each repo and milestone. A finished milestone's figures don't change, so they are worked out
-- once and kept here. `fingerprint` is a hash of the milestone's items and top-level runs: when it
-- differs from the one worked out on a request, the figures are worked out again and replace the
-- row. queue/trends/cache.rs has all SQL on the table.
CREATE TABLE IF NOT EXISTS conductor_milestone_trends (
    repo_id     TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    -- The milestone, whose tickets target `release/<milestone>`.
    milestone   TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    -- The milestone's figures, as JSON.
    figures     TEXT NOT NULL,
    -- RFC 3339.
    computed_at TEXT NOT NULL,
    PRIMARY KEY (repo_id, milestone)
);

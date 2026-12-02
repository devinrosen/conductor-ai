-- Where a ticket_dependencies edge came from (#3522): 'declared' (TicketInput
-- blocked_by/children/parent, used by Jira, Vantage and conductor_upsert_ticket),
-- 'github_relation' (GitHub's native blockedBy) or 'github_body' (a "Depends on" /
-- "Blocked by" line in the issue body). A GitHub sync replaces only its own origins.
ALTER TABLE ticket_dependencies ADD COLUMN origin TEXT NOT NULL DEFAULT 'declared'
    CHECK (origin IN ('declared', 'github_relation', 'github_body'));

use super::Ticket;

/// Ticket columns for SELECT queries that join `tickets` with alias `t`.
pub(super) const TICKET_COLS: &str = "t.id, t.repo_id, t.source_type, t.source_id, t.title, t.body, t.state, t.labels, t.assignee, t.priority, t.url, t.synced_at, t.raw_json, t.workflow, t.agent_map";
/// Ticket columns for SELECT queries without a table alias.
pub(super) const TICKET_COLS_BARE: &str = "id, repo_id, source_type, source_id, title, body, state, labels, assignee, priority, url, synced_at, raw_json, workflow, agent_map";

pub(super) fn map_ticket_row(row: &rusqlite::Row) -> rusqlite::Result<Ticket> {
    Ok(Ticket {
        id: row.get("id")?,
        repo_id: row.get("repo_id")?,
        source_type: row.get("source_type")?,
        source_id: row.get("source_id")?,
        title: row.get("title")?,
        body: row.get("body")?,
        state: row.get("state")?,
        labels: row.get("labels")?,
        assignee: row.get("assignee")?,
        priority: row.get("priority")?,
        url: row.get("url")?,
        synced_at: row.get("synced_at")?,
        raw_json: row.get("raw_json")?,
        workflow: row.get("workflow")?,
        agent_map: row.get("agent_map")?,
    })
}

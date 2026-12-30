//! A ticket's kind: a bug, a feature or upkeep (#4632). [`KINDS`] is the one table of it, and
//! `docs/queue.md` ("The kind of a ticket") shows the same table.

use serde::{Deserialize, Serialize};

/// What a ticket is for, by its GitHub labels or its Jira issue type.
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TicketKind {
    Bug,
    Feature,
    Upkeep,
}

/// The kinds in order, each with the GitHub labels (any case) and the Jira issue types that give
/// it. The first that fits wins, so a ticket labelled both `bug` and `enhancement` is a bug.
/// Keep it the same as the table in `docs/queue.md`.
pub const KINDS: &[(TicketKind, &[&str], &[&str])] = &[
    (TicketKind::Bug, &["bug"], &["Bug"]),
    (
        TicketKind::Feature,
        &["enhancement"],
        &["Story", "New Feature", "Improvement"],
    ),
    (
        TicketKind::Upkeep,
        &["upkeep", "documentation", "refactor", "performance"],
        &["Task"],
    ),
];

/// The kind of each ticket of `ids` (ticket IDs), as it is now, by one query. A ticket that
/// isn't stored is left out of the map; one with no kind maps to `None`. Keyed by `source_id`.
pub fn kinds_of(
    conn: &rusqlite::Connection,
    ids: &[&str],
) -> crate::error::Result<std::collections::HashMap<String, Option<TicketKind>>> {
    let json = serde_json::to_string(ids)
        .map_err(|e| crate::error::ConductorError::InvalidInput(e.to_string()))?;
    let mut stmt = conn.prepare(
        "SELECT source_id, source_type, labels, raw_json FROM tickets \
         WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let kinds = stmt
        .query_map([json], |row| {
            let source_id: String = row.get(0)?;
            let source_type: String = row.get(1)?;
            let labels: String = row.get(2)?;
            let raw_json: String = row.get(3)?;
            Ok((source_id, kind_of(&source_type, &labels, &raw_json)))
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(kinds)
}

/// The kind of a ticket of `source_type` with the stored `labels_json` (a JSON list of names)
/// and `raw_json`: by its labels for GitHub, by `fields.issuetype.name` for Jira. `None` when
/// nothing in [`KINDS`] fits, or for another source.
pub(super) fn kind_of(source_type: &str, labels_json: &str, raw_json: &str) -> Option<TicketKind> {
    match source_type {
        "github" => {
            let labels: Vec<String> = serde_json::from_str(labels_json).unwrap_or_default();
            KINDS
                .iter()
                .find(|(_, names, _)| {
                    names
                        .iter()
                        .any(|n| labels.iter().any(|l| l.eq_ignore_ascii_case(n)))
                })
                .map(|(kind, _, _)| *kind)
        }
        "jira" => {
            let raw: serde_json::Value = serde_json::from_str(raw_json).ok()?;
            let issue_type = raw["fields"]["issuetype"]["name"].as_str()?;
            KINDS
                .iter()
                .find(|(_, _, types)| types.contains(&issue_type))
                .map(|(kind, _, _)| *kind)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn github(labels: &[&str]) -> Option<TicketKind> {
        kind_of("github", &serde_json::to_string(labels).unwrap(), "{}")
    }

    fn jira(issue_type: &str) -> Option<TicketKind> {
        let raw = serde_json::json!({ "fields": { "issuetype": { "name": issue_type } } });
        kind_of("jira", "[]", &raw.to_string())
    }

    #[test]
    fn each_github_label_of_the_table_gives_its_kind() {
        assert_eq!(github(&["bug"]), Some(TicketKind::Bug));
        assert_eq!(github(&["enhancement"]), Some(TicketKind::Feature));
        for label in ["upkeep", "documentation", "refactor", "performance"] {
            assert_eq!(github(&[label]), Some(TicketKind::Upkeep), "{label}");
        }
    }

    #[test]
    fn a_github_label_matches_in_any_case() {
        assert_eq!(github(&["Bug"]), Some(TicketKind::Bug));
        assert_eq!(github(&["ENHANCEMENT"]), Some(TicketKind::Feature));
    }

    #[test]
    fn a_ticket_with_both_bug_and_enhancement_is_a_bug() {
        assert_eq!(github(&["enhancement", "bug"]), Some(TicketKind::Bug));
        assert_eq!(
            github(&["documentation", "enhancement"]),
            Some(TicketKind::Feature)
        );
    }

    #[test]
    fn a_ticket_with_no_label_or_another_has_no_kind() {
        assert_eq!(github(&[]), None);
        assert_eq!(github(&["qualified", "umbrella"]), None);
        assert_eq!(kind_of("github", "not json", "{}"), None);
    }

    #[test]
    fn each_jira_issue_type_of_the_table_gives_its_kind() {
        assert_eq!(jira("Bug"), Some(TicketKind::Bug));
        for t in ["Story", "New Feature", "Improvement"] {
            assert_eq!(jira(t), Some(TicketKind::Feature), "{t}");
        }
        assert_eq!(jira("Task"), Some(TicketKind::Upkeep));
        assert_eq!(jira("Epic"), None);
        assert_eq!(kind_of("jira", "[]", "{}"), None, "no issue type");
    }

    #[test]
    fn a_jira_ticket_has_no_kind_by_its_labels() {
        assert_eq!(kind_of("jira", r#"["bug"]"#, "{}"), None);
    }

    #[test]
    fn the_kinds_serialize_in_lowercase() {
        assert_eq!(
            serde_json::to_string(&[TicketKind::Bug, TicketKind::Feature, TicketKind::Upkeep])
                .unwrap(),
            r#"["bug","feature","upkeep"]"#
        );
    }
}

//! The figures of each finished milestone, kept in `conductor_milestone_trends` (migration 118)
//! so that a request doesn't read the milestone's steps again. All SQL on the table is here.
//!
//! A row is used only while its fingerprint is the one of the milestone now: a hash of its items
//! (ID, state, last change and runs) and of the top-level runs counted for its tickets (ID, status
//! and end). A new item or run, or a change to one, changes it, and the figures are worked out
//! again. Building it reads no step.

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use super::MilestoneTrends;
use crate::error::{ConductorError, Result};

/// The version of the computation, first in each fingerprint: bump it when the figures are worked
/// out another way, so that rows of the old way aren't used.
const FORMAT: &str = "v1";

/// What the fingerprint holds of an item.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ItemKey {
    pub(crate) id: String,
    pub(crate) state: String,
    pub(crate) updated_at: String,
    pub(crate) runs: Vec<String>,
}

/// The fingerprint of a milestone with the items `items` and the top-level runs `runs` (ID,
/// status, end). Their order doesn't matter.
pub(crate) fn fingerprint(items: &[ItemKey], runs: &[(String, String, Option<String>)]) -> String {
    let mut items: Vec<ItemKey> = items.to_vec();
    items.sort();
    for item in &mut items {
        item.runs.sort();
    }
    let mut runs: Vec<&(String, String, Option<String>)> = runs.iter().collect();
    runs.sort();
    let canonical = serde_json::json!({
        "items": items
            .iter()
            .map(|i| serde_json::json!([i.id, i.state, i.updated_at, i.runs]))
            .collect::<Vec<_>>(),
        "runs": runs
            .iter()
            .map(|(id, status, ended)| serde_json::json!([id, status, ended]))
            .collect::<Vec<_>>(),
    });
    let digest = Sha256::digest(format!("{FORMAT}:{canonical}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{FORMAT}:{hex}")
}

/// The kept figures of `milestone` in the repo `repo_id`, when their fingerprint is
/// `fingerprint`. `None` when there are none, they are of another fingerprint, or they can't be
/// read any more: then they are worked out again.
pub(crate) fn read(
    conn: &Connection,
    repo_id: &str,
    milestone: &str,
    fingerprint: &str,
) -> Result<Option<MilestoneTrends>> {
    let kept: Option<(String, String)> = conn
        .query_row(
            "SELECT fingerprint, figures FROM conductor_milestone_trends \
             WHERE repo_id = :repo_id AND milestone = :milestone",
            named_params! { ":repo_id": repo_id, ":milestone": milestone },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((kept_fingerprint, figures)) = kept else {
        return Ok(None);
    };
    if kept_fingerprint != fingerprint {
        return Ok(None);
    }
    match serde_json::from_str(&figures) {
        Ok(figures) => Ok(Some(figures)),
        Err(e) => {
            tracing::warn!(
                repo_id,
                milestone,
                "the kept trends of the milestone can't be read, so they are worked out again: {e}"
            );
            Ok(None)
        }
    }
}

/// Keep the figures `figures` of `milestone` in the repo `repo_id` with `fingerprint`, in place of
/// any kept before. One statement, so the write lock is held only for it.
pub(crate) fn write(
    conn: &Connection,
    repo_id: &str,
    milestone: &str,
    fingerprint: &str,
    figures: &MilestoneTrends,
    now: DateTime<Utc>,
) -> Result<()> {
    let figures = serde_json::to_string(figures)
        .map_err(|e| ConductorError::Workflow(format!("the trends can't be written: {e}")))?;
    conn.execute(
        "INSERT INTO conductor_milestone_trends \
         (repo_id, milestone, fingerprint, figures, computed_at) \
         VALUES (:repo_id, :milestone, :fingerprint, :figures, :computed_at) \
         ON CONFLICT (repo_id, milestone) DO UPDATE SET \
         fingerprint = excluded.fingerprint, figures = excluded.figures, \
         computed_at = excluded.computed_at",
        named_params! {
            ":repo_id": repo_id,
            ":milestone": milestone,
            ":fingerprint": fingerprint,
            ":figures": figures,
            ":computed_at": now.to_rfc3339(),
        },
    )?;
    Ok(())
}

//! What the tests of the CLI's queue handlers and of the MCP queue tools share.

use conductor_core::error::Result;
use conductor_core::queue::{self, MergeLookup};
use conductor_core::repo::Repo;
use rusqlite::Connection;

/// Answers that no PR merged and no issue closed; never calls `gh`.
pub(crate) struct NothingMerged;

impl MergeLookup for NothingMerged {
    fn merged_pr_into(&self, _: &Repo, _: &str, _: &str) -> Result<Option<i64>> {
        Ok(None)
    }
    fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(false)
    }
    fn merged_pr_of(
        &self,
        _: &Repo,
        _: Option<i64>,
        _: Option<&str>,
        _: &str,
    ) -> Result<Option<i64>> {
        Ok(None)
    }
}

/// The label (`alpha#<n>`) of every queue item, in queue order.
pub(crate) fn queued(conn: &Connection) -> Vec<String> {
    queue::list_items(conn)
        .unwrap()
        .iter()
        .map(queue::QueueItem::label)
        .collect()
}

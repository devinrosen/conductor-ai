//! The blockers of a ticket that the sync can't resolve to a synced ticket (#4324), in the table
//! `ticket_unresolved_blockers`: the blocker's repo isn't registered, or the blocker was never
//! synced. All SQL on the table is here.
//!
//! The sync ([`super::syncer`]) writes them, and tries to resolve every one again at the end of
//! each sync of any repo. The queue's readiness holds a ticket for them
//! ([`crate::queue::readiness`]), and `queue approve` passes over them.

use std::fmt;
use std::str::FromStr;

use rusqlite::{named_params, Connection, Row};

use crate::db::query_collect;
use crate::error::Result;
use crate::github_deps::{IssueInfo, IssueKey, IssueState};

/// What a stored blocker names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockerRef {
    Issue(IssueKey),
    /// `part k` of the ticket's umbrella.
    Part(u32),
    /// Entries of GitHub's "blocked by" list that the token can't read, so nothing names them.
    UnreadableLink,
}

const UNREADABLE_LINK: &str = "unreadable link";

/// `owner/name#N`, `part k` or `unreadable link`: the `reference` column.
impl fmt::Display for BlockerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockerRef::Issue(key) => key.fmt(f),
            BlockerRef::Part(part) => write!(f, "part {part}"),
            BlockerRef::UnreadableLink => f.write_str(UNREADABLE_LINK),
        }
    }
}

impl FromStr for BlockerRef {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let unknown = || format!("unknown blocker reference: {s}");
        if s == UNREADABLE_LINK {
            return Ok(BlockerRef::UnreadableLink);
        }
        if let Some(part) = s.strip_prefix("part ") {
            return part.parse().map(BlockerRef::Part).map_err(|_| unknown());
        }
        let (repo, number) = s.rsplit_once('#').ok_or_else(unknown)?;
        let (owner, name) = repo.split_once('/').ok_or_else(unknown)?;
        let number = number.parse().map_err(|_| unknown())?;
        Ok(BlockerRef::Issue(IssueKey::new(owner, name, number)))
    }
}

crate::impl_sql_enum!(BlockerRef);

/// Why the sync couldn't resolve a blocker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedCause {
    /// Its repo (or the umbrella's, for a `part k`) isn't registered.
    RepoNotRegistered,
    /// Its repo is registered, but the issue was never synced.
    NotSynced,
    /// A `part k` in a ticket with no `Part k/M of #U` header.
    NoPartHeader,
    /// No synced ticket is that part of the umbrella.
    NoMatchingPart,
    /// GitHub doesn't say which issue it is.
    Unreadable,
}

impl UnresolvedCause {
    const ALL: [UnresolvedCause; 5] = [
        UnresolvedCause::RepoNotRegistered,
        UnresolvedCause::NotSynced,
        UnresolvedCause::NoPartHeader,
        UnresolvedCause::NoMatchingPart,
        UnresolvedCause::Unreadable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            UnresolvedCause::RepoNotRegistered => "repo_not_registered",
            UnresolvedCause::NotSynced => "not_synced",
            UnresolvedCause::NoPartHeader => "no_part_header",
            UnresolvedCause::NoMatchingPart => "no_matching_part",
            UnresolvedCause::Unreadable => "unreadable",
        }
    }
}

impl fmt::Display for UnresolvedCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UnresolvedCause {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        UnresolvedCause::ALL
            .into_iter()
            .find(|cause| cause.as_str() == s)
            .ok_or_else(|| format!("unknown cause of an unresolved blocker: {s}"))
    }
}

crate::impl_sql_enum!(UnresolvedCause);

/// A blocker of a ticket that has no synced ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedBlocker {
    pub reference: BlockerRef,
    /// `github_relation` or `github_body`.
    pub origin: String,
    pub cause: UnresolvedCause,
    /// What GitHub said at the last sync of the blocked ticket.
    pub info: IssueInfo,
    /// A person started the ticket without it (`queue approve`).
    pub passed_over: bool,
}

fn map_row(row: &Row<'_>) -> rusqlite::Result<UnresolvedBlocker> {
    Ok(UnresolvedBlocker {
        reference: row.get("reference")?,
        origin: row.get("origin")?,
        cause: row.get("cause")?,
        info: IssueInfo {
            state: row.get("state")?,
            error: row.get("state_error")?,
            title: row.get("title")?,
        },
        passed_over: row.get::<_, Option<String>>("passed_over_at")?.is_some(),
    })
}

/// The unresolved blockers of `ticket_id`, by their reference.
pub fn unresolved_blockers(conn: &Connection, ticket_id: &str) -> Result<Vec<UnresolvedBlocker>> {
    query_collect(
        conn,
        "SELECT reference, origin, cause, state, state_error, title, passed_over_at \
         FROM ticket_unresolved_blockers WHERE ticket_id = :ticket_id ORDER BY reference",
        named_params! { ":ticket_id": ticket_id },
        map_row,
    )
}

/// A stored row with what resolving it again needs of its ticket.
pub(super) struct StoredBlocker {
    pub(super) ticket_id: String,
    pub(super) repo_id: String,
    pub(super) source_id: String,
    pub(super) body: String,
    pub(super) reference: BlockerRef,
    pub(super) origin: String,
    pub(super) cause: UnresolvedCause,
}

/// Every stored row, of any repo.
pub(super) fn all(conn: &Connection) -> Result<Vec<StoredBlocker>> {
    query_collect(
        conn,
        "SELECT u.ticket_id, t.repo_id, t.source_id, t.body, u.reference, u.origin, u.cause \
         FROM ticket_unresolved_blockers u JOIN tickets t ON t.id = u.ticket_id \
         ORDER BY u.ticket_id, u.reference",
        [],
        |row| {
            Ok(StoredBlocker {
                ticket_id: row.get("ticket_id")?,
                repo_id: row.get("repo_id")?,
                source_id: row.get("source_id")?,
                body: row.get("body")?,
                reference: row.get("reference")?,
                origin: row.get("origin")?,
                cause: row.get("cause")?,
            })
        },
    )
}

/// Store `blocker` of `ticket_id`. A row that is there keeps its `passed_over_at`.
pub(super) fn upsert(
    conn: &Connection,
    ticket_id: &str,
    blocker: &UnresolvedBlocker,
    now: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO ticket_unresolved_blockers \
         (ticket_id, reference, origin, cause, state, state_error, title, synced_at) \
         VALUES (:ticket_id, :reference, :origin, :cause, :state, :state_error, :title, :now) \
         ON CONFLICT(ticket_id, reference) DO UPDATE SET \
             origin = excluded.origin, cause = excluded.cause, state = excluded.state, \
             state_error = excluded.state_error, title = excluded.title, \
             synced_at = excluded.synced_at",
        named_params! {
            ":ticket_id": ticket_id,
            ":reference": blocker.reference,
            ":origin": blocker.origin,
            ":cause": blocker.cause,
            ":state": blocker.info.state,
            ":state_error": blocker.info.error,
            ":title": blocker.info.title,
            ":now": now,
        },
    )?;
    Ok(())
}

pub(super) fn set_cause(
    conn: &Connection,
    ticket_id: &str,
    reference: &BlockerRef,
    cause: UnresolvedCause,
) -> Result<()> {
    conn.execute(
        "UPDATE ticket_unresolved_blockers SET cause = :cause \
         WHERE ticket_id = :ticket_id AND reference = :reference",
        named_params! { ":cause": cause, ":ticket_id": ticket_id, ":reference": reference },
    )?;
    Ok(())
}

pub(super) fn delete(conn: &Connection, ticket_id: &str, reference: &BlockerRef) -> Result<()> {
    conn.execute(
        "DELETE FROM ticket_unresolved_blockers \
         WHERE ticket_id = :ticket_id AND reference = :reference",
        named_params! { ":ticket_id": ticket_id, ":reference": reference },
    )?;
    Ok(())
}

/// Record that a person starts `ticket_id` without the blockers `references`, all or none. False,
/// with nothing stored, when one of them is no longer there: a sync resolved or removed it.
pub(crate) fn pass_over(
    conn: &Connection,
    ticket_id: &str,
    references: &[String],
    now: &str,
) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    for reference in references {
        let passed = tx.execute(
            "UPDATE ticket_unresolved_blockers SET passed_over_at = :now \
             WHERE ticket_id = :ticket_id AND reference = :reference",
            named_params! { ":now": now, ":ticket_id": ticket_id, ":reference": reference },
        )?;
        if passed == 0 {
            return Ok(false);
        }
    }
    tx.commit()?;
    Ok(true)
}

impl UnresolvedBlocker {
    /// Whether it comes from GitHub's own "blocked by" list, so it is a blocker for certain.
    pub fn is_link(&self) -> bool {
        self.origin == crate::queue::readiness::ORIGIN_GITHUB_RELATION
    }

    /// The issue it names; `None` for a `part k` and an unreadable link.
    pub fn issue(&self) -> Option<&IssueKey> {
        match &self.reference {
            BlockerRef::Issue(key) => Some(key),
            BlockerRef::Part(_) | BlockerRef::UnreadableLink => None,
        }
    }

    /// The stored state of a `part k`, which GitHub can't be asked about.
    pub(super) fn no_issue() -> IssueInfo {
        IssueInfo {
            state: IssueState::NotAnIssue,
            error: None,
            title: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_and_causes_round_trip() {
        for reference in [
            BlockerRef::Issue(IssueKey::new("Runkon", "Run.kon-2", 402)),
            BlockerRef::Part(3),
            BlockerRef::UnreadableLink,
        ] {
            let parsed: BlockerRef = reference.to_string().parse().unwrap();
            assert_eq!(parsed, reference);
        }
        assert_eq!(
            BlockerRef::Issue(IssueKey::new("Runkon", "Runkon", 402)).to_string(),
            "runkon/runkon#402"
        );
        for bad in ["", "o/r", "r#1", "part x", "o/r#x"] {
            assert!(bad.parse::<BlockerRef>().is_err(), "{bad}");
        }
        for cause in UnresolvedCause::ALL {
            let parsed: UnresolvedCause = cause.as_str().parse().unwrap();
            assert_eq!(parsed, cause);
        }
    }
}

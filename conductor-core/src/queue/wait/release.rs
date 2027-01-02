//! A release ready to ship (#4748): every issue of a release the runner watches is closed, and
//! the release hasn't shipped. The wait reads the runner's own record of it, the one behind
//! `runner.releases[].ready` of `queue status` ([`read_notes`]), and asks GitHub nothing.
//!
//! The wait returns `release_ready` once per release and set of issues, whoever waits: it records
//! the key `queue.release_ready` is deduped on ([`ready_key`]) under a `_conductor_meta` row of
//! the release. An issue added and closed later gives another key, so the release is reported
//! again.

use rusqlite::Connection;

use super::claim_meta_report;
use crate::config::Config;
use crate::error::Result;
use crate::queue::find_repo;
use crate::queue::release_queue::worktree_name;
use crate::queue::release_wait::{ready_key, repo_has_release_workflow, QueueRelease};
use crate::queue::runner::{read_notes, with_queued};

/// The start of the `_conductor_meta` key of the last ready key a wait reported for a release:
/// `queue_wait_release_ready:<repo slug>:<version>`.
const RELEASE_READY_REPORTED_KEY: &str = "queue_wait_release_ready";

/// What starts a queued release that is ready (#4454): the runner, with no command.
pub const QUEUED_START: &str = "queued: the runner starts it";

/// A release ready to ship, as the wait reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyRelease {
    /// The release, in the shape of `runner.releases` of `queue status --json`.
    pub release: QueueRelease,
    /// The commands that start the release, when the repo has a `release` workflow, or
    /// [`QUEUED_START`] for a queued one. `None` when it has none.
    pub start: Option<String>,
}

/// A ready release and the key of its set of issues.
pub(super) struct Ready {
    pub(super) release: QueueRelease,
    key: String,
}

/// The releases of `repos` (their slugs; every repo when empty) that the runner last found ready
/// and not shipped, in the runner's order, each with its ready key. A release the notes have no
/// key for, as a runner before #4748 wrote them, gets a key of its own, the same for each set of
/// issues.
pub(super) fn ready_releases(conn: &Connection, repos: &[String]) -> Result<Vec<Ready>> {
    let notes = read_notes(conn)?;
    Ok(with_queued(conn, notes.releases)?
        .into_iter()
        .filter(|r| r.ready && !r.shipped)
        .filter(|r| repos.is_empty() || repos.contains(&r.repo))
        .map(|release| {
            let key = notes
                .ready_keys
                .iter()
                .find(|k| k.repo == release.repo && k.version == release.version)
                .map(|k| k.key.clone())
                .unwrap_or_else(|| ready_key(&release.repo, &release.version, &[]));
            Ready { release, key }
        })
        .collect())
}

/// Record that `ready` is reported ([`claim_meta_report`]): whether no wait reported this release
/// with this set of issues before. A failed claim is logged and reports nothing.
pub(super) fn claim_release(conn: &Connection, ready: &Ready) -> bool {
    let r = &ready.release;
    let meta_key = format!("{RELEASE_READY_REPORTED_KEY}:{}:{}", r.repo, r.version);
    claim_meta_report(conn, &meta_key, &ready.key).unwrap_or_else(|e| {
        tracing::warn!(
            "could not record that release {} of {} was reported as ready: {e}",
            r.version,
            r.repo
        );
        false
    })
}

/// The commands that start release `version` of the repo `slug`, as `docs/releasing.md` gives
/// them, when the repo's checkout or its cached pipeline base has a `release` workflow. One that
/// is there but broken counts: its run reports it. Nothing is downloaded.
pub(super) fn start_command(
    conn: &Connection,
    config: &Config,
    slug: &str,
    version: &str,
) -> Option<String> {
    let repo = find_repo(conn, config, slug).ok()?;
    repo_has_release_workflow(&repo).then(|| {
        let worktree = worktree_name(version);
        format!(
            "conductor worktree create {slug} {worktree} --from release/{version}, \
             then conductor workflow run release {slug} {worktree}"
        )
    })
}

/// The ready releases of `readies`, each with the command that starts it.
pub(super) fn with_start(
    conn: &Connection,
    config: &Config,
    readies: Vec<Ready>,
) -> Vec<ReadyRelease> {
    readies
        .into_iter()
        .map(|Ready { release, .. }| {
            // A queued release is started by the runner (#4454).
            let start = match &release.queued {
                Some(_) => Some(QUEUED_START.to_string()),
                None => start_command(conn, config, &release.repo, &release.version),
            };
            ReadyRelease { release, start }
        })
        .collect()
}

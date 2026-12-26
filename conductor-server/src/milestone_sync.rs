//! Syncs the open milestones of the repos with GitHub in the background (#4323), so that
//! `GET /api/milestones` never waits for it.
//!
//! A request starts the syncs of the repos whose data is old, and [`sync_requested`] those the
//! queue asked for after a merge. [`MilestoneSyncs`] keeps it to one sync per repo at a time.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::Utc;
use conductor_core::config::Config;
use conductor_core::error::Result;
use conductor_core::milestones::{repos_to_sync, sync_repo, SyncReason};
use rusqlite::Connection;
use tokio::sync::RwLock;
use tokio::time::MissedTickBehavior;

use crate::events::ConductorEvent;
use crate::state::AppState;

/// How often the server looks for a sync that was asked for.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The IDs of the repos that are being synced.
#[derive(Default)]
pub struct MilestoneSyncs {
    running: Mutex<HashSet<String>>,
}

impl MilestoneSyncs {
    /// Take the repo's only place to sync, or `None` while a sync of it runs.
    fn claim(self: &Arc<Self>, repo_id: &str) -> Option<Claim> {
        let claimed = self.lock().insert(repo_id.to_string());
        claimed.then(|| Claim {
            syncs: self.clone(),
            repo_id: repo_id.to_string(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HashSet<String>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A repo's place, given back on drop, so also when its sync panicked.
struct Claim {
    syncs: Arc<MilestoneSyncs>,
    repo_id: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.syncs.lock().remove(&self.repo_id);
    }
}

/// Start a sync of each of `repo_ids`, which are due for `reason`, and return at once. A repo that
/// is being synced is left out.
pub fn start(state: &AppState, reason: SyncReason, repo_ids: Vec<String>) {
    for repo_id in repo_ids {
        let Some(claim) = state.milestone_syncs.claim(&repo_id) else {
            continue;
        };
        let db_path = state.db_path.clone();
        let config = state.config.clone();
        let events = state.events.clone();
        crate::timings::spawn_blocking(move || {
            let changed = sync_if_due(&db_path, &config, reason, &repo_id);
            // Before the event, so that who hears it can start the next sync.
            drop(claim);
            match changed {
                Ok(true) => events.emit(ConductorEvent::MilestonesChanged {}),
                Ok(false) => {}
                Err(e) => tracing::warn!("milestone sync of repo {repo_id} failed: {e}"),
            }
        });
    }
}

/// Sync the repo unless another sync ended since the caller found it due. `true` when something
/// changed.
fn sync_if_due(
    db_path: &Path,
    config: &RwLock<Config>,
    reason: SyncReason,
    repo_id: &str,
) -> Result<bool> {
    let conn = conductor_core::db::open_database(db_path)?;
    let due = repos_to_sync(&conn, reason, Utc::now())?;
    if !due.iter().any(|id| id == repo_id) {
        return Ok(false);
    }
    // A copy: the sync can take long, and a change of the config mustn't wait for it.
    let config = config.blocking_read().clone();
    sync_repo(&conn, &config, repo_id)
}

/// Start the syncs that the queue asks for, for as long as the server runs.
pub async fn sync_requested(state: AppState) {
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut own_conn: Option<Connection> = None;
    loop {
        interval.tick().await;
        let Some(conn) =
            crate::own_conn::take_or_open(&mut own_conn, &state.db_path, "milestone sync").await
        else {
            continue;
        };
        let looked = crate::timings::spawn_blocking(move || {
            let repo_ids = repos_to_sync(&conn, SyncReason::Requested, Utc::now());
            (conn, repo_ids)
        })
        .await;
        match looked {
            Ok((conn, Ok(repo_ids))) => {
                own_conn = Some(conn);
                start(&state, SyncReason::Requested, repo_ids);
            }
            Ok((conn, Err(e))) => {
                own_conn = Some(conn);
                tracing::warn!("looking for requested milestone syncs failed: {e}");
            }
            Err(e) => tracing::warn!("looking for requested milestone syncs panicked: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repo_has_one_place_which_a_panic_gives_back() {
        let syncs = Arc::new(MilestoneSyncs::default());
        let claim = syncs.claim("r1").unwrap();
        assert!(syncs.claim("r1").is_none());
        assert!(syncs.claim("r2").is_some());
        let panicked = std::thread::spawn(move || {
            let _claim = claim;
            panic!("a sync that panics");
        })
        .join();
        assert!(panicked.is_err());
        assert!(syncs.claim("r1").is_some());
    }
}

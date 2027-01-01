//! The driver's side of the build of conductor of each base branch (#4752): when it builds, what
//! the host holds while it does, and the park when it fails. What a build is and where it goes
//! is [`crate::queue::branch_build`].
//!
//! Each poll, before runkon's, for each lane (repo and base branch) with an item that isn't
//! finished:
//!
//! 1. A build that ended becomes the lane's build, or its failure.
//! 2. A failure whose parked item was retried, or left the queue, is forgotten, so the lane
//!    builds again.
//! 3. The branch's head and its `verify.toml` key are read when the lane is new, after a merge
//!    into it or a forgotten failure, and every [`READINESS_EVERY`] (a lane that doesn't build, ten times less often). A build that counts for the
//!    head is kept (the same commit, or only files [`keeps_build`] allows changed since), else a
//!    build starts. A lane whose branch has no key gets none.
//! 4. After a failure, the first item that would start its run on the branch is parked with the
//!    build's error, as an item whose run failed.
//!
//! What the pass found goes to the host ([`LaneBuildView`]): while a build runs, or after one
//! failed, new runs on the branch are held; the runs that start or resume get the lane's build.
//! All of it lives in memory: a restarted runner finds the kept builds on disk and tries a failed
//! one again.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use runkon_queue::{ItemId, QueueError};
use rusqlite::Connection;

use super::host::{ConductorQueueHost, LaneBuildView, Snapshot};
use super::mapping::before_start;
use crate::queue::branch_build::{
    building_reason, failed_reason, keeps_build, park_reason, BaseHead, BuildFailure, BuildOutcome,
    BuildRequest, PendingBuild,
};
use crate::queue::runner::READINESS_EVERY;
use crate::queue::QueueState;
use crate::repo::Repo;

type HostResult<T> = std::result::Result<T, QueueError>;

/// A lane that doesn't build reads its head this many times less often than one that does.
const OFF_READ_FACTOR: i32 = 10;

/// A lane: its repo id and base branch.
type LaneKey = (String, String);

/// The build of every lane the driver watches.
#[derive(Default)]
pub(super) struct BranchBuilds {
    lanes: HashMap<LaneKey, Lane>,
}

struct Lane {
    /// When the head was last read.
    read_at: Option<DateTime<Utc>>,
    /// Read the head at the next pass: a merge into the branch, or a forgotten failure.
    due: bool,
    build: Build,
    /// The last build that counted, which the runs resumed while a new one builds get.
    last_ready: Option<PathBuf>,
}

enum Build {
    /// Not known yet.
    Unknown,
    /// The branch has no key `conductor`, or origin has no such branch.
    Off,
    Building {
        sha: String,
        pending: Box<dyn PendingBuild>,
    },
    /// The build that counts for the head `sha`.
    Ready { sha: String, path: PathBuf },
    Failed {
        sha: String,
        failure: BuildFailure,
        /// The item parked for it, with its label; `None` until one is.
        parked: Option<(ItemId, String)>,
    },
}

impl Lane {
    fn new() -> Self {
        Self {
            read_at: None,
            due: true,
            build: Build::Unknown,
            last_ready: None,
        }
    }

    fn view(&self, base: &str) -> LaneBuildView {
        match &self.build {
            Build::Unknown | Build::Off => LaneBuildView::default(),
            Build::Ready { path, .. } => LaneBuildView {
                ready: Some(path.clone()),
                ..LaneBuildView::default()
            },
            Build::Building { .. } => LaneBuildView {
                hold: Some(building_reason(base)),
                parked: None,
                ready: self.last_ready.clone(),
            },
            Build::Failed { parked, .. } => LaneBuildView {
                hold: Some(match parked {
                    Some((_, label)) => failed_reason(base, label),
                    None => building_reason(base),
                }),
                parked: parked.as_ref().map(|(id, _)| *id),
                ready: self.last_ready.clone(),
            },
        }
    }
}

impl BranchBuilds {
    /// Read the head of `repo_id`'s `base` at the next pass: something merged into it.
    pub(super) fn merged_into(&mut self, repo_id: &str, base: &str) {
        if let Some(lane) = self.lanes.get_mut(&(repo_id.to_string(), base.to_string())) {
            lane.due = true;
        }
    }

    /// The pass. Returns what failed, one message each.
    pub(super) fn watch(
        &mut self,
        host: &ConductorQueueHost,
        conn: &Connection,
        now: DateTime<Utc>,
    ) -> HostResult<Vec<String>> {
        let mut notes = Vec::new();
        let snapshot = host.snapshot(conn)?;
        let mut keys: Vec<LaneKey> = Vec::new();
        for view in snapshot.views.iter().filter(|v| !v.state.is_finished()) {
            let key = (view.repo_id.clone(), view.base_branch.clone());
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        self.lanes.retain(|key, _| keys.contains(key));
        let in_use = in_use(host, &snapshot);
        let every = chrono::Duration::seconds(READINESS_EVERY.as_secs() as i64);
        let off_every = every * OFF_READ_FACTOR;
        for key in keys {
            let repo = match host.repo(conn, &key.0) {
                Ok(repo) => repo,
                Err(e) => {
                    notes.push(format!("the build of conductor from {}: {e}", key.1));
                    continue;
                }
            };
            let lane = self.lanes.entry(key.clone()).or_insert_with(Lane::new);
            let base = key.1.as_str();
            finish_build(host, lane, &repo, base, &in_use);
            forget_retried(lane, &snapshot);
            // A lane that never builds (no key, or no such branch) reads its head, a fetch, less
            // often; a merge into its branch still reads it at once.
            let wait = if matches!(lane.build, Build::Off) {
                off_every
            } else {
                every
            };
            let due = lane.due || lane.read_at.is_none_or(|t| now - t >= wait);
            if due && !matches!(lane.build, Build::Building { .. }) {
                match host.launcher.branch_build_head(&repo, base) {
                    Ok(head) => {
                        lane.read_at = Some(now);
                        lane.due = false;
                        let found = decide(host, conn, lane, &repo, base, head, &in_use);
                        notes.extend(found);
                    }
                    Err(e) => notes.push(format!("reading the head of origin/{base}: {e}")),
                }
            }
            if let Some(note) = park_next(host, lane, &snapshot, &key) {
                notes.push(note);
            }
        }
        let views = self
            .lanes
            .iter()
            .map(|(key, lane)| (key.clone(), lane.view(&key.1)))
            .collect();
        let mut state = host.state();
        state.branch_builds = views;
        let alive: HashSet<&str> = snapshot
            .views
            .iter()
            .filter(|v| !v.state.is_finished())
            .map(|v| v.id.as_str())
            .collect();
        state
            .build_users
            .retain(|id, _| alive.contains(id.as_str()));
        Ok(notes)
    }
}

/// The builds the runs of items still in the queue started or resumed with.
fn in_use(host: &ConductorQueueHost, snapshot: &Snapshot) -> HashSet<PathBuf> {
    let state = host.state();
    snapshot
        .views
        .iter()
        .filter(|v| !v.state.is_finished())
        .filter_map(|v| state.build_users.get(&v.id).cloned())
        .collect()
}

/// Step 1: a build that ended.
fn finish_build(
    host: &ConductorQueueHost,
    lane: &mut Lane,
    repo: &Repo,
    base: &str,
    in_use: &HashSet<PathBuf>,
) {
    let Build::Building { sha, pending } = &mut lane.build else {
        return;
    };
    let Some(outcome) = pending.poll() else {
        return;
    };
    let sha = sha.clone();
    lane.build = match outcome {
        BuildOutcome::Built(path) => {
            tracing::info!(
                "queue: built conductor from {base} at {sha}: {}",
                path.display()
            );
            let mut keep = in_use.clone();
            keep.insert(path.clone());
            host.launcher.prune_branch_builds(repo, base, &keep);
            lane.last_ready = Some(path.clone());
            Build::Ready { sha, path }
        }
        BuildOutcome::Failed(failure) => {
            tracing::warn!(
                "queue: the build of conductor from {base} at {sha} failed: {}",
                failure.first_error
            );
            Build::Failed {
                sha,
                failure,
                parked: None,
            }
        }
    };
}

/// Step 2: a failure whose parked item was retried or left the queue is forgotten.
fn forget_retried(lane: &mut Lane, snapshot: &Snapshot) {
    let Build::Failed {
        parked: Some((id, _)),
        ..
    } = &lane.build
    else {
        return;
    };
    let still_parked = snapshot
        .pairs()
        .any(|(item, _)| item.id == *id && item.is_parked());
    if !still_parked {
        lane.build = Build::Unknown;
        lane.due = true;
    }
}

/// Step 3: what the head `head` needs. Returns what failed.
fn decide(
    host: &ConductorQueueHost,
    conn: &Connection,
    lane: &mut Lane,
    repo: &Repo,
    base: &str,
    head: Option<BaseHead>,
    in_use: &HashSet<PathBuf>,
) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(head) = head else {
        // The branch is gone: so are its builds.
        if !matches!(lane.build, Build::Off | Build::Unknown) || lane.last_ready.is_some() {
            host.launcher.prune_branch_builds(repo, base, in_use);
        }
        lane.build = Build::Off;
        lane.last_ready = None;
        return notes;
    };
    let Some(spec) = head.spec else {
        lane.build = Build::Off;
        lane.last_ready = None;
        return notes;
    };
    let sha = head.sha;
    let earlier = match &lane.build {
        Build::Failed { sha: failed, .. } if *failed == sha => return notes,
        Build::Ready { sha, path } => Some((sha.clone(), path.clone())),
        Build::Building { .. } => return notes,
        Build::Unknown | Build::Off | Build::Failed { .. } => {
            host.launcher.find_branch_build(repo, base)
        }
    };
    if let Some((built, path)) = earlier {
        let counts = built == sha
            || match host.launcher.changed_files(repo, &built, &sha) {
                Ok(files) => keeps_build(&files),
                Err(e) => {
                    notes.push(format!(
                        "comparing the build of {base} at {built} with {sha}: {e}; building again"
                    ));
                    false
                }
            };
        if counts {
            lane.last_ready = Some(path.clone());
            lane.build = Build::Ready { sha, path };
            return notes;
        }
        lane.last_ready = Some(path);
    }
    let request = BuildRequest {
        repo,
        base,
        sha: &sha,
        spec: &spec,
    };
    lane.build = match host
        .launcher
        .start_branch_build(conn, &host.config, &request)
    {
        Ok(pending) => {
            tracing::info!("queue: building conductor from {base} at {sha}");
            Build::Building { sha, pending }
        }
        Err(e) => Build::Failed {
            sha,
            failure: BuildFailure {
                first_error: e.to_string(),
                log: None,
            },
            parked: None,
        },
    };
    notes
}

/// Step 4: park the first item that would start its run on the branch of a failed build. Returns
/// what failed.
fn park_next(
    host: &ConductorQueueHost,
    lane: &mut Lane,
    snapshot: &Snapshot,
    key: &LaneKey,
) -> Option<String> {
    let Build::Failed {
        sha,
        failure,
        parked: parked @ None,
    } = &mut lane.build
    else {
        return None;
    };
    let (item, view) = snapshot.pairs().find(|(item, view)| {
        view.repo_id == key.0
            && view.base_branch == key.1
            && view.state == QueueState::Ready
            && !item.is_parked()
            && before_start(item)
    })?;
    let reason = park_reason(&key.1, sha, failure);
    match host.park_failed(&item.id, None, &reason, |_| {}) {
        Ok(()) => {
            *parked = Some((item.id, view.label()));
            None
        }
        Err(e) => Some(format!(
            "parking {} for the failed build of {}: {e}",
            view.label(),
            key.1
        )),
    }
}

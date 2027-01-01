//! The GitHub and `git` lookups of the release watch (#4478), on a thread of their own.
//!
//! The release PR, the tag and the milestone of each watched release are read by one batch at a
//! time, off the poll, so that however long GitHub takes the runner goes on polling and its
//! heartbeat stays fresh. A batch starts no new release once [`RELEASE_LOOKUP_BUDGET`] has passed,
//! and hands the ones it didn't reach back, so that they go first in the next batch. What the
//! lookups found is applied on the poll thread
//! ([`QueueDriver`](super::passes::QueueDriver)), against the queue as it is then. The thread
//! opens no database connection.

use std::collections::HashSet;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use super::launcher::QueueLauncher;
use crate::queue::release_wait::{repo_release_tag, Milestone, ReleasePr, ReleaseState};
use crate::repo::Repo;

/// How long a poll waits for the batch it just started, so that a fast lookup is applied in the
/// same poll. A slower one is applied in a later poll.
pub(super) const RELEASE_LOOKUP_GRACE: Duration = Duration::from_secs(1);

/// How long a batch goes on starting releases: those it didn't reach by then go to the next.
pub(super) const RELEASE_LOOKUP_BUDGET: Duration = Duration::from_secs(30);

/// How long after its last item finished a release that no unfinished item waits for or targets
/// is still watched, in seconds: three days.
pub(super) const RELEASE_WATCH_AFTER_DONE_SECS: i64 = 3 * 24 * 60 * 60;

/// What the lookups found of one release.
#[derive(Debug, Clone)]
pub(super) struct Found {
    pub(super) state: ReleaseState,
    /// Its milestone, or why it couldn't be read.
    pub(super) milestone: Result<Option<Milestone>, String>,
    /// Whether origin has its branch or tag, asked only of a release with no PR (#4742); `None`
    /// when it wasn't asked or the lookup failed.
    pub(super) on_origin: Option<bool>,
}

/// One release looked up.
#[derive(Debug, Clone)]
pub(super) struct ReleaseLookup {
    pub(super) repo: Repo,
    pub(super) version: String,
    /// What was found, or why the release couldn't be checked.
    pub(super) found: Result<Found, String>,
}

/// What a batch found.
#[derive(Debug, Default)]
pub(super) struct Batch {
    pub(super) looked_up: Vec<ReleaseLookup>,
    /// The releases, by repo id and version, that the budget left out.
    pub(super) unchecked: Vec<(String, String)>,
    pub(super) took: Duration,
}

/// The batch on the thread.
struct Running {
    rx: mpsc::Receiver<Batch>,
    /// Dropped with it, which detaches the thread. Kept so that the tests can wait for the thread
    /// to end before their database goes.
    #[cfg_attr(not(test), allow(dead_code))]
    thread: std::thread::JoinHandle<()>,
}

/// The batch of release lookups in flight, at most one. Not stored: a restart starts over.
#[derive(Default)]
pub(super) struct ReleaseLookups {
    running: Option<Running>,
}

impl ReleaseLookups {
    /// Whether a batch is in flight.
    pub(super) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Look up `releases` on a thread, with `launcher`, starting none after `budget`. An error
    /// means no thread could be started.
    pub(super) fn start(
        &mut self,
        launcher: Arc<dyn QueueLauncher>,
        releases: Vec<(Repo, String)>,
        queued: HashSet<(String, String)>,
        budget: Duration,
    ) -> std::io::Result<()> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("queue-release-watch".to_string())
            .spawn(move || {
                let batch = look_up(launcher.as_ref(), releases, &queued, budget);
                // The runner may have stopped meanwhile.
                let _ = tx.send(batch);
            })?;
        self.running = Some(Running { rx, thread });
        Ok(())
    }

    /// The batch's result, waiting for it at most `wait`. `None` while it runs, or when none runs.
    /// A thread that ended without a result gives an empty batch, so that the next can start.
    pub(super) fn take(&mut self, wait: Duration) -> Option<Batch> {
        let running = self.running.take()?;
        // `Err(true)`: the thread ended without a result.
        let received = if wait.is_zero() {
            running
                .rx
                .try_recv()
                .map_err(|e| matches!(e, mpsc::TryRecvError::Disconnected))
        } else {
            running
                .rx
                .recv_timeout(wait)
                .map_err(|e| matches!(e, mpsc::RecvTimeoutError::Disconnected))
        };
        match received {
            Ok(batch) => Some(batch),
            Err(false) => {
                self.running = Some(running);
                None
            }
            Err(true) => {
                tracing::warn!("queue: the release watch's lookups ended without a result");
                Some(Batch::default())
            }
        }
    }

    /// Wait until the thread of the batch in flight, if there is one, has ended. Takes no result.
    /// Panics if it doesn't end within 30 s, unless the test is panicking already.
    #[cfg(test)]
    pub(super) fn wait_for_running(&self) {
        let Some(running) = &self.running else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !running.thread.is_finished() {
            if Instant::now() >= deadline {
                if std::thread::panicking() {
                    eprintln!("queue: a release lookup never ended");
                    return;
                }
                panic!("a release lookup never ended");
            }
            std::thread::park_timeout(Duration::from_millis(1));
        }
    }
}

/// Look up each of `releases` in turn, starting none once `budget` has passed.
fn look_up(
    launcher: &dyn QueueLauncher,
    releases: Vec<(Repo, String)>,
    queued: &HashSet<(String, String)>,
    budget: Duration,
) -> Batch {
    let began = Instant::now();
    let mut batch = Batch::default();
    for (repo, version) in releases {
        if began.elapsed() >= budget {
            batch.unchecked.push((repo.id.clone(), version));
            continue;
        }
        let found = look_up_one(
            launcher,
            &repo,
            &version,
            queued.contains(&(repo.id.clone(), version.clone())),
        );
        batch.looked_up.push(ReleaseLookup {
            repo,
            version,
            found,
        });
    }
    batch.took = began.elapsed();
    batch
}

/// The release PR of `version`, its tag once the PR merged, its milestone, and, with no PR,
/// whether origin has its branch or tag. The tag's name is
/// read from the registered checkout's `[release] tag` (#4476); a `pipeline.toml` that can't be
/// read makes the release one that couldn't be checked, as a failed GitHub lookup does.
fn look_up_one(
    launcher: &dyn QueueLauncher,
    repo: &Repo,
    version: &str,
    queue_goes_into: bool,
) -> Result<Found, String> {
    let tag = repo_release_tag(repo, version).map_err(|e| e.to_string())?;
    let pr = launcher
        .release_pr(repo, version)
        .map_err(|e| e.to_string())?;
    let tag_sha = match pr {
        ReleasePr::Merged(_) => launcher
            .tag_on_default(repo, &tag)
            .map_err(|e| e.to_string())?,
        _ => None,
    };
    let milestone = launcher
        .milestone_issues(repo, version)
        .map_err(|e| e.to_string());
    // A failed probe only leaves it unknown: the release was still checked.
    let on_origin = match pr {
        // The queue goes into the release: origin's answer is never read, so it isn't asked.
        ReleasePr::None if !queue_goes_into => match launcher.release_known(repo, version) {
            Ok(known) => Some(known),
            Err(e) => {
                tracing::warn!(
                    "queue: couldn't ask origin of {} about release {version}: {e}",
                    repo.slug
                );
                None
            }
        },
        _ => None,
    };
    Ok(Found {
        state: ReleaseState { pr, tag, tag_sha },
        milestone,
        on_origin,
    })
}

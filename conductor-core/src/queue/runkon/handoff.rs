//! One piece of work on a thread of its own, whose result the poll takes later.
//!
//! The release watch's lookups, the merged-worktree cleanups and the start of a queued release
//! all do slow work (git, network) off the poll and hand one result back over a channel. This is
//! that handoff, once: the spawn, the wait for the result and the test-only wait for the thread
//! to end. Each user keeps its own bookkeeping and decides what a lost result means.

use std::sync::mpsc;
use std::time::Duration;

/// What [`Handoff::poll`] found.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Polled<T> {
    /// The thread's result.
    Ready(T),
    /// The thread is still at it.
    Waiting,
    /// The thread ended without a result (it panicked).
    Lost,
}

/// A thread whose result comes over a channel.
pub(super) struct Handoff<T> {
    rx: mpsc::Receiver<T>,
    /// Dropped with it, which detaches the thread. Kept so that the tests can wait for the thread
    /// to end before their database goes.
    #[cfg_attr(not(test), allow(dead_code))]
    thread: std::thread::JoinHandle<()>,
}

impl<T: Send + 'static> Handoff<T> {
    /// Run `work` on a thread called `name`. An error means no thread could be started.
    pub(super) fn spawn(
        name: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                // The runner may have stopped meanwhile.
                let _ = tx.send(work());
            })?;
        Ok(Self { rx, thread })
    }

    /// The result, waiting for it at most `wait` (not at all when it is zero).
    pub(super) fn poll(&self, wait: Duration) -> Polled<T> {
        if wait.is_zero() {
            match self.rx.try_recv() {
                Ok(result) => Polled::Ready(result),
                Err(mpsc::TryRecvError::Empty) => Polled::Waiting,
                Err(mpsc::TryRecvError::Disconnected) => Polled::Lost,
            }
        } else {
            match self.rx.recv_timeout(wait) {
                Ok(result) => Polled::Ready(result),
                Err(mpsc::RecvTimeoutError::Timeout) => Polled::Waiting,
                Err(mpsc::RecvTimeoutError::Disconnected) => Polled::Lost,
            }
        }
    }

    /// Whether the thread has ended.
    #[cfg(test)]
    pub(super) fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Wait until the thread has ended, and with it its database connection, which is closed
    /// before the result is sent. Takes no result. Panics if it doesn't end within 30 s, unless
    /// the test is panicking already.
    #[cfg(test)]
    pub(super) fn wait_finished(&self, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !self.thread.is_finished() {
            if std::time::Instant::now() >= deadline {
                if std::thread::panicking() {
                    eprintln!("queue: {what} never ended");
                    return;
                }
                panic!("{what} never ended");
            }
            std::thread::park_timeout(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quick_result_is_ready_within_the_wait() {
        let handoff = Handoff::spawn("test-handoff", || 7).unwrap();
        assert_eq!(handoff.poll(Duration::from_secs(10)), Polled::Ready(7));
    }

    #[test]
    fn a_slow_result_is_waiting_until_it_is_sent() {
        let (release, gate) = mpsc::channel::<()>();
        let handoff = Handoff::spawn("test-handoff", move || {
            gate.recv().unwrap();
            8
        })
        .unwrap();
        assert_eq!(handoff.poll(Duration::ZERO), Polled::Waiting);
        assert_eq!(handoff.poll(Duration::from_millis(5)), Polled::Waiting);
        release.send(()).unwrap();
        handoff.wait_finished("the test thread");
        assert_eq!(handoff.poll(Duration::ZERO), Polled::Ready(8));
    }

    #[test]
    fn a_thread_that_panics_is_lost() {
        let handoff = Handoff::<u8>::spawn("test-handoff", || panic!("no result")).unwrap();
        handoff.wait_finished("the test thread");
        assert_eq!(handoff.poll(Duration::ZERO), Polled::Lost);
        let handoff = Handoff::<u8>::spawn("test-handoff", || panic!("no result")).unwrap();
        handoff.wait_finished("the test thread");
        assert_eq!(handoff.poll(Duration::from_millis(5)), Polled::Lost);
    }
}

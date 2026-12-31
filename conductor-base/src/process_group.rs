//! Ending a command's process group, shared by the verify runner and `conductor queue pool run`.
//!
//! The command runs in a process group of its own (`process_group(0)`), so its pgid is its pid.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// How often [`end_group`] looks at the child while the grace runs.
const TICK: Duration = Duration::from_millis(50);

/// Send `signal` to process group `pgid`. False when nothing is left in it (or `pgid` is one
/// that must never be signalled).
pub fn signal_group(pgid: u32, signal: libc::c_int) -> bool {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return false;
    };
    // SAFETY: kill(2) with a negative pid signals that process group; no memory is touched.
    pgid > 1 && unsafe { libc::kill(-pgid, signal) } == 0
}

/// End the process group of `child` and reap it: `first_signal`, then SIGKILL for what is left of
/// the group after `grace`. Returns the error of reaping the child, if any.
pub fn end_group(
    child: &mut Child,
    first_signal: libc::c_int,
    grace: Duration,
) -> std::io::Result<()> {
    let pgid = child.id();
    signal_group(pgid, first_signal);
    let deadline = Instant::now() + grace;
    let mut left = true;
    while left && Instant::now() < deadline {
        std::thread::sleep(TICK);
        // The leader counts as there until it is reaped. The rest of the group may outlive it.
        let reaped = !matches!(child.try_wait(), Ok(None));
        left = !reaped || signal_group(pgid, 0);
    }
    if left {
        signal_group(pgid, libc::SIGKILL);
    }
    child.wait().map(|_| ())
}

/// On Linux, have the kernel SIGKILL the command when this process dies, even by SIGKILL.
#[cfg(target_os = "linux")]
pub fn die_with_parent(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: the closure only calls prctl(2), which is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
}

/// macOS has no equivalent of `PR_SET_PDEATHSIG`: a command whose runner was killed with SIGKILL
/// goes on.
#[cfg(not(target_os = "linux"))]
pub fn die_with_parent(_cmd: &mut Command) {}

/// Make SIGTERM, SIGINT and SIGHUP call `handler` (which may only do async-signal-safe things).
/// With `keep_ignored_hup`, a SIGHUP that was ignored when the process started (`nohup`) stays
/// ignored.
pub fn install_handlers(handler: extern "C" fn(libc::c_int), keep_ignored_hup: bool) {
    let handler = handler as libc::sighandler_t;
    // SAFETY: the caller's handler is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        let before = libc::signal(libc::SIGHUP, handler);
        if keep_ignored_hup && before == libc::SIG_IGN {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn a_group_that_ignores_the_signal_is_killed_after_the_grace() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "trap '' TERM; sleep 30"]).process_group(0);
        let mut child = cmd.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        end_group(&mut child, libc::SIGTERM, Duration::from_millis(300)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        // The killed `sleep` is orphaned, and on Linux it counts as there until init reaps it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while signal_group(child.id(), 0) {
            assert!(Instant::now() < deadline, "something is left in the group");
            std::thread::sleep(TICK);
        }
    }

    #[test]
    fn a_group_that_follows_the_signal_ends_before_the_grace() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30").process_group(0);
        let mut child = cmd.spawn().unwrap();
        let started = Instant::now();
        end_group(&mut child, libc::SIGTERM, Duration::from_secs(20)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn group_ids_that_must_not_be_signalled_are_refused() {
        assert!(!signal_group(0, 0));
        assert!(!signal_group(1, 0));
    }
}

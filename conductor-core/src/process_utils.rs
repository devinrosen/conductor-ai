//! OS-level process utilities used by multiple modules.

use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

// Re-export moved functions from runkon-runtimes
pub use runkon_runtimes::process_utils::{cancel_subprocess, pid_is_alive};

/// Kill the whole process group led by `pid` (best effort).
#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // SAFETY: plain syscall; a negative pid targets the process group. ESRCH
    // (group already gone) is harmless and ignored.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

/// Kill the child's process group, then the child itself, and reap it.
fn kill_and_reap(child: &mut Child) {
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Why [`output_within`] returned no output.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BoundedError {
    #[error("{0}")]
    Spawn(std::io::Error),
    #[error("{0}")]
    Wait(std::io::Error),
    /// The child was still running at the deadline.
    #[error("timed out after {0:?}")]
    TimedOut(Duration),
    /// The child exited, but something it started kept a pipe open until the deadline.
    #[error("timed out after {0:?} with output pipes still open")]
    PipesOpen(Duration),
}

/// Run `cmd` for at most `timeout`, returning its exit status, stdout and stderr.
///
/// Both pipes are drained on helper threads so a large response can't fill one and look like a
/// hang. The child gets its own process group, which is killed on any error after the spawn, so
/// a grandchild (`ssh`, `git-remote-https`) doesn't outlive it or keep the pipes open.
pub(crate) fn output_within(cmd: &mut Command, timeout: Duration) -> Result<Output, BoundedError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let mut child = cmd.spawn().map_err(BoundedError::Spawn)?;
    fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            let _ = tx.send(buf);
        });
        rx
    }
    let out_reader = drain(child.stdout.take());
    let err_reader = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                kill_and_reap(&mut child);
                return Err(BoundedError::TimedOut(timeout));
            }
            Err(e) => {
                kill_and_reap(&mut child);
                return Err(BoundedError::Wait(e));
            }
        }
    };
    // The child has exited, but a grandchild may have inherited the pipes and
    // kept them open. Bound the drain by the same deadline; on expiry kill the
    // process group so the pipes close and the reader threads terminate.
    let remaining = |d: Instant| d.saturating_duration_since(Instant::now());
    let (Ok(stdout), Ok(stderr)) = (
        out_reader.recv_timeout(remaining(deadline)),
        err_reader.recv_timeout(remaining(deadline)),
    ) else {
        kill_process_group(child.id());
        return Err(BoundedError::PipesOpen(timeout));
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Returns the OS-recorded start time of the given process, or `None` if the
/// information is unavailable (sysctl error, process not found, or non-macOS).
///
/// Uses `sysctl CTL_KERN / KERN_PROC / KERN_PROC_PID` — macOS only.
///
/// # Layout note
/// `kinfo_proc.kp_proc` is an `extern_proc` whose first field is `p_un`, a union
/// whose `p_starttime` variant (`timeval`) lives at byte offset 0. Reading a
/// `timeval` from the start of the sysctl buffer gives the process start time
/// without needing the full (unexported) `kinfo_proc` struct definition.
#[cfg(target_os = "macos")]
pub fn process_started_at(pid: u32) -> Option<std::time::SystemTime> {
    use std::time::{Duration, SystemTime};

    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        pid as libc::c_int,
    ];

    // First call with a null buffer to obtain the required buffer size.
    let mut size: libc::size_t = 0;
    let ret = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 || size < std::mem::size_of::<libc::timeval>() {
        return None;
    }

    // Second call to populate the buffer.
    let mut buf = vec![0u8; size];
    let ret = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 || size < std::mem::size_of::<libc::timeval>() {
        return None;
    }

    // The first bytes of kinfo_proc are kp_proc.p_un.p_starttime (a timeval at offset 0).
    // SAFETY: buf has at least size_of::<timeval>() bytes, allocated above.
    let tv: libc::timeval =
        unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const libc::timeval) };

    // tv_sec == 0 indicates the kernel returned a zeroed struct (non-existent PID).
    if tv.tv_sec == 0 {
        return None;
    }

    let secs = tv.tv_sec as u64;
    let nanos = (tv.tv_usec as u32).saturating_mul(1_000);
    Some(SystemTime::UNIX_EPOCH + Duration::new(secs, nanos))
}

/// The OS-reported start time of `pid` as an RFC 3339 string (macOS only).
///
/// Returns `None` on other platforms or if the process does not exist.
#[cfg(target_os = "macos")]
pub fn process_started_at_rfc3339(pid: u32) -> Option<String> {
    let t = process_started_at(pid)?;
    Some(chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
}

/// Always `None` on non-macOS platforms.
#[cfg(not(target_os = "macos"))]
pub fn process_started_at_rfc3339(_pid: u32) -> Option<String> {
    None
}

/// Returns `true` if the process with the given PID appears to have been recycled by the OS
/// after the original subprocess (whose start time was recorded as `recorded_started_at`)
/// exited.
///
/// Compares the OS-recorded process start time against `recorded_started_at`, the recorded
/// start of the process that owns the PID (not the run's start). If they differ by
/// more than 60 seconds the PID was almost certainly reused for a different process.
///
/// Always returns `false` on non-macOS platforms (only macOS exposes `process_started_at`).
/// Returns `false` if `recorded_started_at` cannot be parsed as RFC 3339 (logs a warning).
/// Returns `false` if the OS start time is unavailable.
#[cfg(target_os = "macos")]
pub fn pid_was_recycled(pid: u32, recorded_started_at: &str) -> bool {
    let proc_start = match process_started_at(pid) {
        Some(t) => t,
        None => return false,
    };
    let run_start = match chrono::DateTime::parse_from_rfc3339(recorded_started_at) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                "pid_was_recycled: failed to parse recorded started_at {:?}: {e}",
                recorded_started_at
            );
            return false;
        }
    };
    let proc_secs = proc_start
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (proc_secs - run_start.timestamp()).abs() > 60
}

/// Always returns `false` on non-macOS platforms.
#[cfg(not(target_os = "macos"))]
pub fn pid_was_recycled(_pid: u32, _recorded_started_at: &str) -> bool {
    false
}

/// Reads a `struct timeval` sysctl by name. `None` on any error, a short read or a
/// zero time (the kernel reports `kern.waketime` as zero when the machine has never
/// slept).
#[cfg(target_os = "macos")]
fn sysctl_timeval(name: &std::ffi::CStr) -> Option<std::time::SystemTime> {
    use std::time::{Duration, SystemTime};

    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size: libc::size_t = std::mem::size_of::<libc::timeval>();
    // SAFETY: `tv` is a valid, writable `timeval` and `size` holds its exact size;
    // the kernel writes at most `size` bytes and reports how many it wrote.
    let ret = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            &mut tv as *mut libc::timeval as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 {
        tracing::warn!(
            sysctl = %name.to_string_lossy(),
            error = %std::io::Error::last_os_error(),
            "sysctlbyname failed; the wake-time lease guard (#3551) may be disabled"
        );
        return None;
    }
    if size != std::mem::size_of::<libc::timeval>() || tv.tv_sec <= 0 {
        tracing::warn!(
            sysctl = %name.to_string_lossy(),
            size,
            tv_sec = tv.tv_sec,
            "sysctl returned an unusable timeval; the wake-time lease guard (#3551) may be disabled"
        );
        return None;
    }
    let nanos = (tv.tv_usec.max(0) as u32).saturating_mul(1_000);
    Some(SystemTime::UNIX_EPOCH + Duration::new(tv.tv_sec as u64, nanos))
}

/// How long the machine has been awake since it last woke from sleep (or since boot
/// when it has never slept), from the kernel's `kern.waketime` / `kern.boottime`.
///
/// Lease readers use it to tell a lease that went stale because the machine slept
/// from one whose engine died (#3551). `None` when the time is unavailable.
#[cfg(target_os = "macos")]
pub fn awake_for() -> Option<std::time::Duration> {
    let since = sysctl_timeval(c"kern.waketime").or_else(|| sysctl_timeval(c"kern.boottime"))?;
    std::time::SystemTime::now().duration_since(since).ok()
}

/// Always `None` on non-macOS platforms: they expose no last-wake time.
#[cfg(not(target_os = "macos"))]
pub fn awake_for() -> Option<std::time::Duration> {
    None
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn output_within_captures_status_and_both_pipes() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let output = super::output_within(&mut cmd, std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }

    #[cfg(unix)]
    #[test]
    fn output_within_tells_its_failures_apart() {
        use super::{output_within, BoundedError};
        let run = |program: &str, script: &str| {
            let mut cmd = std::process::Command::new(program);
            cmd.args(["-c", script]);
            output_within(&mut cmd, std::time::Duration::from_millis(300)).unwrap_err()
        };
        assert!(matches!(
            run("/nonexistent/sh", ""),
            BoundedError::Spawn(_)
        ));
        assert!(matches!(run("sh", "sleep 5"), BoundedError::TimedOut(_)));
        assert!(matches!(run("sh", "sleep 5 &"), BoundedError::PipesOpen(_)));
    }

    #[test]
    #[cfg(unix)]
    fn pid_is_alive_current_process() {
        // The current process must be alive.
        assert!(super::pid_is_alive(std::process::id()));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn process_started_at_rfc3339_current_process_not_recycled() {
        let own = std::process::id();
        let ts = super::process_started_at_rfc3339(own).expect("start time unavailable");
        assert!(chrono::DateTime::parse_from_rfc3339(&ts).is_ok());
        assert!(!super::pid_was_recycled(own, &ts));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn awake_for_is_within_time_since_boot() {
        let awake = super::awake_for().expect("awake time unavailable");
        let boot = super::sysctl_timeval(c"kern.boottime").expect("boot time unavailable");
        let since_boot = std::time::SystemTime::now()
            .duration_since(boot)
            .expect("boot time is in the past");
        // Allow a second of slack between the two clock reads.
        assert!(awake <= since_boot + std::time::Duration::from_secs(1));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn process_started_at_current_process() {
        // The current process must have a recorded start time strictly before now.
        let start = super::process_started_at(std::process::id()).expect("start time unavailable");
        assert!(
            start < std::time::SystemTime::now(),
            "process start time should be in the past"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn process_started_at_dead_process() {
        // Spawn a short-lived child, wait for it to exit, then confirm that
        // process_started_at returns None for the now-dead PID.
        // Note: there is a theoretical PID-reuse race, but it is negligible in practice.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // Give the OS a moment to fully reap the child.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            super::process_started_at(pid).is_none(),
            "process_started_at should return None for a dead PID"
        );
    }

    #[test]
    #[cfg(unix)]
    fn pid_is_alive_after_child_exits() {
        // Spawn a short-lived child, wait for it to exit, then confirm its PID
        // is no longer alive. Note: there is a theoretical PID-reuse race, but
        // it is negligible in practice under test conditions.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!super::pid_is_alive(pid));
    }
}

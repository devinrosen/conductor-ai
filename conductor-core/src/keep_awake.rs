//! Holds a macOS idle-sleep assertion while a workflow run's engine is active.
//!
//! Spawns `/usr/bin/caffeinate -i -w <pid>`: `-i` prevents idle system sleep only
//! (the display may still sleep), and `-w` makes caffeinate exit when the engine
//! process does, so a crash can't leak the assertion. No-op on other platforms.

use std::io;
use std::process::{Child, Command, Stdio};

/// RAII guard: kills and reaps the caffeinate child on drop.
pub struct KeepAwake {
    child: Option<Child>,
}

impl KeepAwake {
    pub fn is_held(&self) -> bool {
        self.child.is_some()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn caffeinate_args(pid: u32) -> [String; 3] {
    ["-i".into(), "-w".into(), pid.to_string()]
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn spawn_caffeinate(pid: u32) -> io::Result<Child> {
    Command::new("/usr/bin/caffeinate")
        .args(caffeinate_args(pid))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Hold the assertion until the returned guard is dropped. A spawn failure is
/// logged and never fails the run.
pub fn hold(enabled: bool) -> KeepAwake {
    if !enabled {
        return KeepAwake { child: None };
    }
    #[cfg(target_os = "macos")]
    {
        match spawn_caffeinate(std::process::id()) {
            Ok(child) => {
                tracing::debug!(
                    "holding idle-sleep assertion (caffeinate pid {})",
                    child.id()
                );
                KeepAwake { child: Some(child) }
            }
            Err(e) => {
                tracing::warn!("keep_awake: could not start caffeinate: {e}");
                KeepAwake { child: None }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        KeepAwake { child: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_are_exactly_idle_and_watch_pid() {
        assert_eq!(caffeinate_args(42), ["-i", "-w", "42"]);
    }

    #[test]
    fn disabled_holds_nothing() {
        assert!(!hold(false).is_held());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_macos_holds_nothing() {
        assert!(!hold(true).is_held());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn drop_stops_caffeinate() {
        let guard = hold(true);
        assert!(guard.is_held());
        let pid = guard.child.as_ref().unwrap().id() as i32;
        drop(guard);
        let r = unsafe { libc::kill(pid, 0) };
        assert_eq!(r, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn caffeinate_exits_when_watched_pid_dies() {
        let mut sleeper = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let mut caf = spawn_caffeinate(sleeper.id()).unwrap();
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        let start = std::time::Instant::now();
        loop {
            if caf.try_wait().unwrap().is_some() {
                break;
            }
            if start.elapsed() > std::time::Duration::from_secs(5) {
                let _ = caf.kill();
                let _ = caf.wait();
                panic!("caffeinate did not exit after watched pid died");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

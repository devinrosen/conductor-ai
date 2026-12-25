//! The Remote Control link of a running Claude Code session (#3764).
//!
//! Claude Code writes `<claude dir>/sessions/<pid>.json` for each running session. Once Remote
//! Control is connected the file holds a `bridgeSessionId`, and
//! `https://claude.ai/code/<bridgeSessionId>` opens the session in the Claude app. The format is
//! undocumented, so anything missing or unexpected means "no link yet", never an error.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use crate::error::{ConductorError, Result};
use crate::process_utils::pid_is_alive;

/// How much older than its process a session file's `startedAt` may be. A bigger gap means the
/// file was left behind by an earlier process with the same pid.
const START_TOLERANCE_MS: i64 = 2_000;

/// Identifies one running Claude process: its pid plus its start time, so a recycled pid is never
/// taken for the session. Several sessions can share a folder, so the folder can't identify one.
///
/// Written as `<pid>-<start in epoch seconds>`, with `0` for an unknown start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionHandle {
    pid: u32,
    /// `None` when the OS doesn't report start times (only macOS does).
    started: Option<i64>,
}

impl SessionHandle {
    /// The handle of the process running as `pid` now.
    pub fn for_pid(pid: u32) -> Self {
        Self {
            pid,
            started: process_start_secs(pid),
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// True while the process runs and its pid hasn't been recycled.
    pub fn is_live(&self) -> bool {
        pid_is_alive(self.pid)
            && self
                .started
                .is_none_or(|s| process_start_secs(self.pid) == Some(s))
    }

    /// The session's Remote Control URL, or `None` when the process is gone, Remote Control isn't
    /// connected, or the session file can't be used.
    pub fn remote_control_url(&self, claude_dir: &Path) -> Option<String> {
        if !self.is_live() {
            return None;
        }
        let path = claude_dir
            .join("sessions")
            .join(format!("{}.json", self.pid));
        let contents = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "no Claude session file");
                return None;
            }
        };
        url_from_session_file(&contents, self.pid, self.started)
    }
}

impl fmt::Display for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.pid, self.started.unwrap_or(0))
    }
}

impl FromStr for SessionHandle {
    type Err = ConductorError;

    fn from_str(s: &str) -> Result<Self> {
        let parse = || {
            let (pid, started) = s.split_once('-')?;
            // Above i32::MAX a pid would turn negative, which `kill` reads as a process group.
            let pid = u32::try_from(pid.parse::<i32>().ok()?).ok()?;
            let started = i64::try_from(started.parse::<u64>().ok()?).ok()?;
            (pid != 0).then_some(Self {
                pid,
                started: (started != 0).then_some(started),
            })
        };
        parse().ok_or_else(|| ConductorError::InvalidInput(format!("invalid session handle '{s}'")))
    }
}

#[cfg(target_os = "macos")]
fn process_start_secs(pid: u32) -> Option<i64> {
    crate::process_utils::process_started_at(pid)?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
}

#[cfg(not(target_os = "macos"))]
fn process_start_secs(_pid: u32) -> Option<i64> {
    None
}

/// The URL in a session file's `contents`, if the file belongs to process `pid` started at
/// `started` (epoch seconds).
fn url_from_session_file(contents: &str, pid: u32, started: Option<i64>) -> Option<String> {
    let file: serde_json::Value = serde_json::from_str(contents).ok()?;
    if file.get("pid")?.as_u64()? != u64::from(pid) {
        return None;
    }
    if let Some(started) = started {
        let file_started_ms = file.get("startedAt")?.as_i64()?;
        if file_started_ms < started.saturating_mul(1_000) - START_TOLERANCE_MS {
            return None;
        }
    }
    let id = file.get("bridgeSessionId")?.as_str()?;
    let url_safe = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    url_safe.then(|| format!("https://claude.ai/code/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const START: i64 = 1_700_000_000;

    fn session_file(pid: u32, bridge: &str) -> serde_json::Value {
        json!({
            "pid": pid,
            "sessionId": format!("s-{pid}"),
            "cwd": "/same/folder",
            "startedAt": START * 1_000 + 500,
            "bridgeSessionId": bridge,
        })
    }

    fn url(file: &serde_json::Value) -> Option<String> {
        url_from_session_file(&file.to_string(), 42, Some(START))
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn connected_session_gives_its_link() {
        assert_eq!(
            url(&session_file(42, "session_01Ab-c")).as_deref(),
            Some("https://claude.ai/code/session_01Ab-c")
        );
    }

    #[test]
    fn unusable_files_give_no_link() {
        for contents in ["", "not json", "[]", "null", "{}"] {
            assert_eq!(
                url_from_session_file(contents, 42, None),
                None,
                "{contents}"
            );
        }
        assert_eq!(url(&session_file(43, "session_1")), None, "other pid");

        for bridge in [json!(null), json!(7), json!(""), json!("a/b"), json!("a?b")] {
            let mut file = session_file(42, "");
            file["bridgeSessionId"] = bridge.clone();
            assert_eq!(url(&file), None, "{bridge}");
        }
        for key in ["pid", "startedAt", "bridgeSessionId"] {
            let mut file = session_file(42, "session_1");
            file.as_object_mut().unwrap().remove(key);
            assert_eq!(url(&file), None, "without {key}");
        }
    }

    #[test]
    fn a_file_older_than_the_process_is_stale() {
        let mut file = session_file(42, "session_1");
        file["startedAt"] = json!(START * 1_000 - START_TOLERANCE_MS);
        assert!(url(&file).is_some());
        file["startedAt"] = json!(START * 1_000 - START_TOLERANCE_MS - 1);
        assert_eq!(url(&file), None);
        // With an unknown process start there is nothing to compare.
        assert!(url_from_session_file(&file.to_string(), 42, None).is_some());
    }

    #[test]
    fn sessions_in_the_same_folder_keep_their_own_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sessions")).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        // A fixed time after the start of both processes, which the OS gives at the real clock
        // (#4448): far ahead of it, so the files are never older than their processes.
        let now_ms = crate::test_helpers::at("2100-01-01T00:00:00Z").timestamp_millis();
        let handles = [std::process::id(), child.id()].map(SessionHandle::for_pid);
        for h in &handles {
            let mut file = session_file(h.pid(), &format!("session_{}", h.pid()));
            file["startedAt"] = json!(now_ms);
            std::fs::write(
                dir.path().join(format!("sessions/{}.json", h.pid())),
                file.to_string(),
            )
            .unwrap();
        }
        let urls = handles.map(|h| h.remote_control_url(dir.path()));
        child.kill().unwrap();
        child.wait().unwrap();

        for (h, url) in handles.iter().zip(urls) {
            assert_eq!(
                url,
                Some(format!("https://claude.ai/code/session_{}", h.pid()))
            );
        }
        // The child has exited, so its leftover file no longer gives a link.
        assert_eq!(handles[1].remote_control_url(dir.path()), None);
    }

    #[test]
    fn missing_file_gives_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let own = SessionHandle::for_pid(std::process::id());
        assert!(own.is_live());
        assert_eq!(own.remote_control_url(dir.path()), None);
    }

    #[test]
    fn handle_round_trips() {
        let own = SessionHandle::for_pid(std::process::id());
        assert_eq!(own.to_string().parse::<SessionHandle>().unwrap(), own);
        let unknown: SessionHandle = "42-0".parse().unwrap();
        assert_eq!(unknown.started, None);
        assert_eq!(unknown.to_string(), "42-0");
    }

    #[test]
    fn malformed_handles_are_rejected() {
        for s in [
            "",
            "42",
            "42-",
            "-42",
            "0-5",
            "x-5",
            "42-x",
            "42--5",
            "42-5-6",
            "4294967295-0",
            "../42-0",
        ] {
            assert!(
                matches!(
                    s.parse::<SessionHandle>(),
                    Err(ConductorError::InvalidInput(_))
                ),
                "{s}"
            );
        }
    }

    #[test]
    fn exited_process_is_not_live() {
        assert!(!SessionHandle::for_pid(dead_pid()).is_live());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn recycled_pid_is_not_live() {
        let own = SessionHandle::for_pid(std::process::id());
        let earlier = SessionHandle {
            started: own.started.map(|s| s - 1),
            ..own
        };
        assert!(!earlier.is_live());
    }
}

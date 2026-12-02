//! The usage probe (#3490): a minimal headless `claude -p` whose only purpose
//! is to carry a `rate_limit_event`, so a fresh reading can be recorded between
//! agent runs.
//!
//! The probe's own (tiny) cost is not in `agent_runs`, and its reading has no
//! `agent_run_id`.

use std::io::{BufRead, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{parse_rate_limit_line, UsageReading};
use crate::config::Config;
use crate::error::{ConductorError, Result};

/// Something that can fetch a fresh reading. Injectable so tests can count calls.
pub trait UsageProber {
    fn probe(&self) -> Result<UsageReading>;
}

/// A prober that never succeeds; for callers that must not spawn a model call.
pub struct NoProbe;

impl UsageProber for NoProbe {
    fn probe(&self) -> Result<UsageReading> {
        Err(ConductorError::Agent("probing is disabled".into()))
    }
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs `claude -p "reply ok"` with Haiku, no tools and no settings, from a
/// temp directory so no project CLAUDE.md, settings or hooks load. `--bare` is
/// not used: it skips OAuth/keychain auth, and the probe must run on the
/// subscription to get its windows.
pub struct ClaudeProber {
    pub binary: PathBuf,
    pub claude_config_dir: Option<PathBuf>,
    pub timeout: Duration,
}

impl ClaudeProber {
    pub fn from_config(config: &Config) -> Self {
        Self {
            binary: PathBuf::from("claude"),
            claude_config_dir: config.general.resolve_optional_claude_dir(),
            timeout: PROBE_TIMEOUT,
        }
    }

    /// The arguments after the binary name.
    pub fn args() -> Vec<&'static str> {
        vec![
            "-p",
            "reply ok",
            "--model",
            "haiku",
            "--output-format",
            "stream-json",
            "--verbose",
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--no-session-persistence",
        ]
    }
}

fn probe_err(msg: impl Into<String>) -> ConductorError {
    ConductorError::Agent(format!("usage probe: {}", msg.into()))
}

impl UsageProber for ClaudeProber {
    fn probe(&self) -> Result<UsageReading> {
        let dir = tempfile::tempdir()?;
        let mut cmd = Command::new(&self.binary);
        cmd.args(Self::args())
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(d) = &self.claude_config_dir {
            cmd.env("CLAUDE_CONFIG_DIR", d);
        }
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                probe_err(format!("{} not found on PATH", self.binary.display()))
            } else {
                probe_err(format!("could not start {}: {e}", self.binary.display()))
            }
        })?;

        let stdout = child.stdout.take().expect("stdout piped");
        let mut stderr = child.stderr.take().expect("stderr piped");
        let reader = std::thread::spawn(move || {
            let mut last = None;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some(r) = parse_rate_limit_line(&line) {
                    last = Some(r);
                }
            }
            last
        });
        let err_reader = std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait()? {
                Some(status) => break Some(status),
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let reading = reader.join().ok().flatten();
        let stderr_text = err_reader.join().unwrap_or_default();

        let Some(status) = status else {
            return Err(probe_err(format!(
                "timed out after {}s",
                self.timeout.as_secs()
            )));
        };
        match reading {
            Some(r) => Ok(r),
            None if !status.success() => {
                let tail: String = stderr_text
                    .trim()
                    .lines()
                    .rev()
                    .take(5)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ");
                Err(probe_err(format!("claude exited with {status}: {tail}")))
            }
            None => Err(probe_err("claude's output had no rate_limit_event")),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn stub(dir: &std::path::Path, body: &str) -> PathBuf {
        let p = dir.join("claude");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn prober(binary: PathBuf, timeout: Duration) -> ClaudeProber {
        ClaudeProber {
            binary,
            claude_config_dir: None,
            timeout,
        }
    }

    #[test]
    fn keeps_the_last_rate_limit_event() {
        let dir = tempfile::tempdir().unwrap();
        let bin = stub(
            dir.path(),
            r#"echo '{"type":"rate_limit_event","rate_limit_info":{"unifiedWindows":{"five_hour":{"utilization":0.1,"resetsAt":1796227800}}}}'
echo '{"type":"rate_limit_event","rate_limit_info":{"unifiedWindows":{"five_hour":{"utilization":0.2,"resetsAt":1796227800}}}}'
echo '{"type":"result"}'"#,
        );
        let r = prober(bin, Duration::from_secs(10)).probe().unwrap();
        assert_eq!(r.five_hour.utilization, Some(0.2));
    }

    #[test]
    fn errors_are_clear() {
        let dir = tempfile::tempdir().unwrap();
        let none = prober(dir.path().join("missing"), Duration::from_secs(5))
            .probe()
            .unwrap_err()
            .to_string();
        assert!(none.contains("not found"), "{none}");

        let bin = stub(dir.path(), "echo '{\"type\":\"result\"}'");
        let e = prober(bin, Duration::from_secs(5))
            .probe()
            .unwrap_err()
            .to_string();
        assert!(e.contains("no rate_limit_event"), "{e}");

        let bin = stub(dir.path(), "echo bad flag >&2; exit 2");
        let e = prober(bin, Duration::from_secs(5))
            .probe()
            .unwrap_err()
            .to_string();
        assert!(e.contains("bad flag"), "{e}");

        let bin = stub(dir.path(), "exec sleep 5");
        let e = prober(bin, Duration::from_millis(200))
            .probe()
            .unwrap_err()
            .to_string();
        assert!(e.contains("timed out"), "{e}");
    }
}

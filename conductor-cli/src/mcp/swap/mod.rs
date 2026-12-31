//! `conductor mcp serve` goes on as a newly installed build, on the same connection (#4699).
//!
//! When the server's own file on disk is another build than the one running, and no request is
//! being answered, it `exec`s that file with the same arguments and the protocol streams on
//! fd 0/1. It looks before it passes on a request and every 30 seconds in between. A handoff
//! goes with it in an unlinked temp file, whose fd is in [`HANDOFF_ENV`]: what the client sent
//! at `initialize`, the input read and not yet handled, and the run subscriptions. The new
//! process goes on without a new handshake (rmcp's `serve_directly`), and tells the client to
//! fetch the tools and resources again.
//!
//! The new file must start first: `--version` must name its commit, and `mcp handoff-check`
//! must name the handoff format this build writes. One that doesn't, a build from before this
//! change included, is left alone until the file changes again.

mod transport;

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use super::server::ConductorMcpServer;
use super::stdio;
use super::subscriptions::{Subscription, SubscriptionHub};
use super::HANDOFF_FORMAT;
use transport::SwapTransport;

/// The variable that names the fd of the handoff in the new process.
pub const HANDOFF_ENV: &str = "CONDUCTOR_MCP_HANDOFF_FD";

/// How long `mcp handoff-check` may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// What a server hands to the build it switches to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Handoff {
    pub format: u32,
    /// The commit of the build that wrote it.
    pub from_build: String,
    /// The params of the client's `initialize`; `None` when the server that wrote it didn't
    /// know them either.
    pub peer_info: Option<serde_json::Value>,
    /// Input read and not yet handled, from the start of a line.
    pub pending_input: Vec<u8>,
    pub subscriptions: Vec<Subscription>,
}

/// What this process was handed by the build before it: the handoff, or why it couldn't be read.
pub type Resumed = Result<Handoff, String>;

/// The handoff of the build before this one, when this process is one that a server switched to.
/// Removes [`HANDOFF_ENV`] from the environment, so call it before any thread starts.
pub fn take_handoff() -> Option<Resumed> {
    let raw = std::env::var_os(HANDOFF_ENV)?;
    std::env::remove_var(HANDOFF_ENV);
    Some(read_handoff(&raw))
}

fn read_handoff(raw: &OsString) -> Resumed {
    let fd: RawFd = raw
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| format!("{HANDOFF_ENV} names no fd: {raw:?}"))?;
    // SAFETY: F_GETFD only reads the fd's flags; the result is checked before the fd is used.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(format!(
            "{HANDOFF_ENV}={fd} is not open: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: the former build left this fd open for this process alone, and nothing else in
    // this process knows of it.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut bytes = Vec::new();
    file.rewind()
        .and_then(|()| file.read_to_end(&mut bytes))
        .map_err(|e| format!("cannot read the handoff: {e}"))?;
    let handoff: Handoff =
        serde_json::from_slice(&bytes).map_err(|e| format!("cannot parse the handoff: {e}"))?;
    if handoff.format != HANDOFF_FORMAT {
        return Err(format!(
            "the handoff has format {}, this build reads {HANDOFF_FORMAT}",
            handoff.format
        ));
    }
    Ok(handoff)
}

/// A file as far as a look at it goes: it changed when any of these did.
type FileKey = (SystemTime, u64, u64);

fn file_key(path: &Path) -> Option<FileKey> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len(), meta.ino()))
}

/// A look at the installed file: its key, and its commit when it is another build that can take
/// over.
type Look = (Option<FileKey>, Option<String>);

/// Decides when to switch, and makes the switch.
pub(super) struct Swapper {
    exe: PathBuf,
    args: Vec<OsString>,
    running_sha: String,
    hub: SubscriptionHub,
    /// The file as last looked at, when it is no build to switch to.
    looked: Option<FileKey>,
    /// The file that passed the last look, and its commit: a switch that was dropped before it
    /// was done takes it up again without a new look.
    ready: Option<(FileKey, String)>,
    /// A look in progress, kept when a receive is dropped meanwhile.
    pending: Option<tokio::task::JoinHandle<Look>>,
}

impl Swapper {
    /// `None` when this process can't switch: its file can't be found, or it doesn't know its
    /// own commit, so another build can't be told apart.
    fn new(hub: SubscriptionHub) -> Option<Self> {
        let running_sha = conductor_core::build_info::get().git_sha.to_string();
        if running_sha == "unknown" {
            return None;
        }
        // Read now: once the file is replaced, Linux names it `… (deleted)`.
        let exe = conductor_core::process_registry::current_exe_path().ok()?;
        let args: Vec<OsString> = std::env::args_os().collect();
        if args.is_empty() {
            return None;
        }
        let looked = file_key(&exe);
        Some(Self {
            exe,
            args,
            running_sha,
            hub,
            looked,
            ready: None,
            pending: None,
        })
    }

    fn hub(&self) -> &SubscriptionHub {
        &self.hub
    }

    fn running_sha(&self) -> &str {
        &self.running_sha
    }

    /// The commit of the installed build, when it is another one and it can take over. A stat
    /// unless the file changed since the last look.
    async fn ready_build(&mut self) -> Option<String> {
        if self.pending.is_none() {
            let key = file_key(&self.exe)?;
            if self.looked == Some(key) {
                return None;
            }
            if let Some((ready, sha)) = &self.ready {
                if *ready == key {
                    return Some(sha.clone());
                }
            }
            self.ready = None;
            let (exe, running) = (self.exe.clone(), self.running_sha.clone());
            self.pending = Some(tokio::task::spawn_blocking(move || look(&exe, &running)));
        }
        let handle = self.pending.as_mut()?;
        let result = handle.await;
        self.pending = None;
        match result {
            Ok((key, Some(sha))) => {
                self.ready = key.map(|k| (k, sha.clone()));
                Some(sha)
            }
            Ok((key, None)) => {
                self.looked = key;
                None
            }
            Err(e) => {
                tracing::warn!("the look for a new conductor build failed: {e}");
                None
            }
        }
    }

    /// Don't try the file that passed the last look again until it changes.
    fn mark_failed(&mut self) {
        self.looked = self.ready.take().map(|(key, _)| key);
    }

    fn handoff(&self, peer_info: Option<serde_json::Value>, pending_input: Vec<u8>) -> Handoff {
        Handoff {
            format: HANDOFF_FORMAT,
            from_build: self.running_sha.clone(),
            peer_info,
            pending_input,
            subscriptions: self.hub.snapshot(),
        }
    }

    /// Replace this process with the installed build, with the protocol streams `reader` and
    /// `writer` on fd 0/1 and `handoff` in an fd of its own. Returns only when that failed, with
    /// everything as it was.
    fn exec(&self, handoff: &Handoff, reader: RawFd, writer: RawFd) -> std::io::Error {
        let file = match write_handoff(handoff) {
            Ok(file) => file,
            Err(e) => return e,
        };
        let fd = file.as_raw_fd();
        let prepared = stdio::set_nonblocking(reader, false)
            .and_then(|()| stdio::put_protocol_on_stdio(reader, writer));
        let err = match prepared {
            Ok(()) => Command::new(&self.exe)
                .arg0(&self.args[0])
                .args(&self.args[1..])
                .env(HANDOFF_ENV, fd.to_string())
                .exec(),
            Err(e) => e,
        };
        if let Err(e) = stdio::point_stdio_away() {
            tracing::warn!("cannot isolate the MCP stdio again: {e}");
        }
        if let Err(e) = stdio::set_nonblocking(reader, true) {
            tracing::warn!("cannot make the MCP input non-blocking again: {e}");
        }
        drop(file);
        err
    }
}

/// The handoff in an unlinked temp file, left open across `exec`.
fn write_handoff(handoff: &Handoff) -> std::io::Result<File> {
    let mut file = tempfile::tempfile()?;
    serde_json::to_writer(&mut file, handoff)?;
    file.flush()?;
    stdio::set_cloexec(file.as_raw_fd(), false)?;
    Ok(file)
}

/// Look at the installed file: is it another build, and does it start and read this build's
/// handoff? Blocking: it may run the file twice.
fn look(exe: &Path, running_sha: &str) -> Look {
    // Before the probes, so that a change while they run is looked at again.
    let key = file_key(exe);
    let Some(sha) = conductor_core::process_registry::other_build_on_disk(exe, running_sha) else {
        return (key, None);
    };
    match handoff_check(exe) {
        Ok(()) => (key, Some(sha)),
        Err(e) => {
            eprintln!(
                "conductor mcp serve: the installed build {sha} ({}) can't take over this \
                 connection: {e}; going on as build {running_sha}",
                exe.display()
            );
            (key, None)
        }
    }
}

/// Run `<exe> mcp handoff-check`: it must name the handoff format this build writes.
fn handoff_check(exe: &Path) -> Result<(), String> {
    let mut child = Command::new(exe)
        .args(["mcp", "handoff-check"])
        .env_remove(HANDOFF_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("`mcp handoff-check` didn't start: {e}"))?;
    let deadline = Instant::now() + CHECK_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "`mcp handoff-check` didn't finish within {CHECK_TIMEOUT:?}"
                ));
            }
        }
    };
    if !status.success() {
        return Err(format!("`mcp handoff-check` exited with {status}"));
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut out);
    }
    if reads_format(&out, HANDOFF_FORMAT) {
        Ok(())
    } else {
        Err(format!(
            "`mcp handoff-check` doesn't read handoff format {HANDOFF_FORMAT}: {:?}",
            out.trim()
        ))
    }
}

/// Whether the output of `mcp handoff-check` names `format`: one format per line.
fn reads_format(out: &str, format: u32) -> bool {
    out.lines()
        .any(|line| line.trim().parse::<u32>() == Ok(format))
}

/// Serve on `reader` and `writer`, switching to a newly installed build when there is one. When
/// `resumed`, a former build of this server handed the connection over.
pub async fn serve(
    server: ConductorMcpServer,
    reader: File,
    writer: File,
    resumed: Option<Resumed>,
) -> anyhow::Result<()> {
    let hub = server.hub();
    let swapper = Swapper::new(hub.clone());
    let Some(resumed) = resumed else {
        let transport = SwapTransport::new(reader, writer, swapper, Vec::new(), None, false);
        let service = rmcp::serve_server(server, transport).await?;
        service.waiting().await?;
        return Ok(());
    };
    let handoff = resumed.unwrap_or_else(|e| {
        // The client is past its handshake, so a new one would break the connection: go on
        // without what the handoff held.
        eprintln!("conductor mcp serve: {e}; going on without the former build's state");
        Handoff {
            format: HANDOFF_FORMAT,
            from_build: "unknown".to_string(),
            peer_info: None,
            pending_input: Vec::new(),
            subscriptions: Vec::new(),
        }
    });
    let peer_info: Option<rmcp::model::ClientInfo> =
        handoff
            .peer_info
            .clone()
            .and_then(|v| match serde_json::from_value(v) {
                Ok(info) => Some(info),
                Err(e) => {
                    eprintln!(
                        "conductor mcp serve: cannot restore the client's initialize params from the handoff: {e}; going on without them"
                    );
                    None
                }
            });
    let transport = SwapTransport::new(
        reader,
        writer,
        swapper,
        handoff.pending_input,
        handoff.peer_info,
        true,
    );
    let service = rmcp::service::serve_directly(server, transport, peer_info);
    hub.restore(service.peer(), handoff.subscriptions);
    if let Err(e) = service.peer().notify_tool_list_changed().await {
        tracing::warn!("cannot tell the client the tools changed: {e}");
    }
    if let Err(e) = service.peer().notify_resource_list_changed().await {
        tracing::warn!("cannot tell the client the resources changed: {e}");
    }
    eprintln!(
        "conductor mcp serve: continuing as build {} (from {})",
        conductor_core::build_info::get().git_sha,
        handoff.from_build
    );
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handoff() -> Handoff {
        Handoff {
            format: HANDOFF_FORMAT,
            from_build: "abc1234".into(),
            peer_info: Some(serde_json::json!({"clientInfo": {"name": "c", "version": "1"}})),
            pending_input: b"{\"jsonrpc\":\"2.0\",\"id\":1,\"me".to_vec(),
            subscriptions: vec![Subscription {
                run_id: "r1".into(),
                uri: "conductor://run/r1".into(),
            }],
        }
    }

    /// What one build writes, the next reads back, through the fd it is handed.
    #[test]
    fn handoff_round_trips_through_its_fd() {
        let written = handoff();
        let file = write_handoff(&written).unwrap();
        // SAFETY: F_GETFD only reads the flags.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, 0, "the fd must survive exec");
        let fd = std::os::fd::IntoRawFd::into_raw_fd(file);
        let read = read_handoff(&OsString::from(fd.to_string())).unwrap();
        assert_eq!(read, written);
    }

    #[test]
    fn a_handoff_of_another_format_or_fd_is_refused() {
        let mut other = handoff();
        other.format = HANDOFF_FORMAT + 1;
        let fd = std::os::fd::IntoRawFd::into_raw_fd(write_handoff(&other).unwrap());
        let err = read_handoff(&OsString::from(fd.to_string())).unwrap_err();
        assert!(err.contains("format"), "{err}");
        assert!(
            read_handoff(&OsString::from("1")).is_err(),
            "stdio is no handoff"
        );
        assert!(read_handoff(&OsString::from("x")).is_err());
    }

    #[test]
    fn handoff_check_output_names_the_formats() {
        assert!(reads_format("1\n", 1));
        assert!(reads_format("2\n1\n", 1));
        assert!(!reads_format("conductor 0.52.0\n", 1));
        assert!(!reads_format("", 1));
    }

    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("conductor");
        let tmp = dir.join("conductor.tmp");
        std::fs::write(&tmp, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Renamed over, as an install does, so a running file is never written.
        std::fs::rename(&tmp, &path).unwrap();
        path
    }

    const VERSION: &str = "echo 'conductor 0.0.0 (def5678 2026-01-01T00:00:00Z)'";

    /// Another build that reads the handoff is ready; one whose check fails isn't, and is
    /// remembered until the file changes.
    #[tokio::test]
    async fn a_file_that_fails_its_check_is_tried_again_only_once_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("checks");
        let failing = format!(
            "case \"$1\" in --version) {VERSION};; *) echo x >> '{}'; exit 2;; esac",
            counter.display()
        );
        let exe = script(dir.path(), &failing);
        let (hub, poller) = SubscriptionHub::new();
        let mut swapper = Swapper {
            exe: exe.clone(),
            args: vec!["conductor".into()],
            running_sha: "abc1234".into(),
            hub,
            looked: None,
            ready: None,
            pending: None,
        };
        let checks = || {
            std::fs::read_to_string(&counter)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        assert_eq!(swapper.ready_build().await, None);
        assert_eq!(swapper.ready_build().await, None);
        assert_eq!(checks(), 1, "a failed file is looked at once");

        script(
            dir.path(),
            &format!("case \"$1\" in --version) {VERSION};; *) echo 1;; esac"),
        );
        assert_eq!(swapper.ready_build().await.as_deref(), Some("def5678"));
        // An exec that fails marks the file, so it isn't tried again either.
        swapper.mark_failed();
        assert_eq!(swapper.ready_build().await, None);
        poller.abort();
    }

    /// The same build on disk is no reason to switch.
    #[tokio::test]
    async fn the_same_build_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), VERSION);
        let (hub, poller) = SubscriptionHub::new();
        let mut swapper = Swapper {
            exe,
            args: vec!["conductor".into()],
            running_sha: "def5678".into(),
            hub,
            looked: None,
            ready: None,
            pending: None,
        };
        assert_eq!(swapper.ready_build().await, None);
        poller.abort();
    }
}

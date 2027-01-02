//! A service's log, which launchd opens and the server or the queue runner writes to through
//! stdout and stderr: where it is, how it stays bounded, and its last lines for an error message.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// A log larger than this is moved aside when the server or the runner starts.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;

/// How much of the end of a log [`tail`] reads.
const TAIL_BYTES: u64 = 64 * 1024;

/// The server's log in the conductor directory.
pub fn path(conductor_dir: &Path) -> PathBuf {
    conductor_dir.join("logs").join("conductor-server.log")
}

/// The queue runner's log in the conductor directory: its launchd agent's, and that of the
/// detached runner `conductor queue run` starts without one.
pub fn runner_path(conductor_dir: &Path) -> PathBuf {
    conductor_dir.join("logs").join("queue-runner.log")
}

/// Move the log at `log` to `<log>.1` when this process writes to it and it is over
/// [`MAX_BYTES`], and go on in a new file. Nothing happens on a terminal, or when the output goes
/// elsewhere.
///
/// launchd, or the process that started this one, opens the log before it starts, so a rename
/// alone would leave this process writing to the old file. Call it before anything else writes
/// or starts a thread.
pub fn rotate_own_at(log: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        rotate(log, libc::STDOUT_FILENO, libc::STDERR_FILENO, MAX_BYTES)
    }
    #[cfg(not(unix))]
    {
        let _ = log;
        Ok(false)
    }
}

/// [`rotate_own_at`] for the log at `log`, written through the descriptors `out` and `err`.
#[cfg(unix)]
fn rotate(log: &Path, out: i32, err: i32, max: u64) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    let Ok(meta) = std::fs::metadata(log) else {
        return Ok(false);
    };
    let id = (meta.dev(), meta.ino());
    if !meta.is_file() || meta.len() <= max || file_id(out) != Some(id) {
        return Ok(false);
    }
    let err_too = file_id(err) == Some(id);
    let mut old = log.as_os_str().to_os_string();
    old.push(".1");
    std::fs::rename(log, &old)?;
    let new = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .inspect_err(|_| {
            // Keep writing to a file with the name the user knows.
            let _ = std::fs::rename(&old, log);
        })?;
    for fd in [Some(out), err_too.then_some(err)].into_iter().flatten() {
        // SAFETY: both are open descriptors of this process.
        if unsafe { libc::dup2(new.as_raw_fd(), fd) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(true)
}

/// Device and inode of the file open at `fd`.
#[cfg(unix)]
fn file_id(fd: i32) -> Option<(u64, u64)> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;

    // SAFETY: only asks for the metadata; ManuallyDrop leaves the descriptor open.
    let file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = file.metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

/// How far a log had come at some moment, for [`tail`].
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Mark {
    len: u64,
    inode: u64,
}

fn inode(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::ino(meta)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

/// Where `log` ends now.
pub(super) fn mark(log: &Path) -> Mark {
    std::fs::metadata(log).map_or(Mark::default(), |meta| Mark {
        len: meta.len(),
        inode: inode(&meta),
    })
}

/// The last `lines` lines of `log` written after `since`; when nothing was, or the file is
/// another one by now, its last lines. An error when the log can't be read.
pub(super) fn tail(log: &Path, since: Mark, lines: usize) -> std::io::Result<String> {
    let read = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(log)?;
        let meta = file.metadata()?;
        let len = meta.len();
        let earliest = len.saturating_sub(TAIL_BYTES);
        let same_file = inode(&meta) == since.inode && since.len < len;
        let start = if same_file {
            earliest.max(since.len)
        } else {
            earliest
        };
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    let text = read()?;
    let all: Vec<&str> = text.trim_end().lines().collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;

    fn append(path: &Path) -> File {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
    }

    /// A log of `len` bytes in `dir`, without writing them all.
    fn log_of(dir: &Path, len: u64) -> PathBuf {
        let log = path(dir);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        File::create(&log).unwrap().set_len(len).unwrap();
        log
    }

    #[test]
    fn a_log_over_the_limit_moves_aside_and_writes_go_to_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_of(dir.path(), MAX_BYTES + 1);
        let old = log.with_file_name("conductor-server.log.1");
        std::fs::write(&old, "the one before").unwrap();
        let (mut out, mut err) = (append(&log), append(&log));

        assert!(rotate(&log, out.as_raw_fd(), err.as_raw_fd(), MAX_BYTES).unwrap());
        writeln!(out, "from stdout").unwrap();
        writeln!(err, "from stderr").unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "from stdout\nfrom stderr\n"
        );
        assert_eq!(std::fs::metadata(&old).unwrap().len(), MAX_BYTES + 1);
        // The new one is small, so the next start leaves it.
        assert!(!rotate(&log, out.as_raw_fd(), err.as_raw_fd(), MAX_BYTES).unwrap());
    }

    #[test]
    fn a_log_at_the_limit_stays() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_of(dir.path(), MAX_BYTES);
        let out = append(&log);
        assert!(!rotate(&log, out.as_raw_fd(), out.as_raw_fd(), MAX_BYTES).unwrap());
        assert!(!log.with_file_name("conductor-server.log.1").exists());
    }

    #[test]
    fn output_that_goes_elsewhere_leaves_the_log_and_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = log_of(dir.path(), MAX_BYTES + 1);
        let elsewhere = dir.path().join("elsewhere");
        let (out, mut err) = (append(&elsewhere), append(&elsewhere));
        assert!(!rotate(&log, out.as_raw_fd(), err.as_raw_fd(), MAX_BYTES).unwrap());

        // Only stdout is the log: stderr stays where it was.
        let out = append(&log);
        assert!(rotate(&log, out.as_raw_fd(), err.as_raw_fd(), MAX_BYTES).unwrap());
        writeln!(err, "kept").unwrap();
        assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "kept\n");
    }

    #[test]
    fn the_tail_shows_what_came_after_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        // A log that can't be read is an error, not an empty log.
        assert!(tail(&log, mark(&log), 20).is_err());
        std::fs::write(&log, "").unwrap();
        assert_eq!(tail(&log, mark(&log), 20).unwrap(), "");
        std::fs::write(&log, "old 1\nold 2\n").unwrap();
        let before = mark(&log);
        // Nothing new: the end of what there is.
        assert_eq!(tail(&log, before, 1).unwrap(), "old 2");
        write!(append(&log), "new 1\nnew 2\nnew 3\n").unwrap();
        assert_eq!(tail(&log, before, 20).unwrap(), "new 1\nnew 2\nnew 3");
        assert_eq!(tail(&log, before, 2).unwrap(), "new 2\nnew 3");
        // Another file under the name.
        std::fs::rename(&log, dir.path().join("log.1")).unwrap();
        std::fs::write(&log, "a rotated log is longer than the mark was\n").unwrap();
        assert_eq!(
            tail(&log, before, 20).unwrap(),
            "a rotated log is longer than the mark was"
        );
    }
}

//! Free disk space (#4449): how much a file system has left, and whether a command's output says
//! the disk was full.
//!
//! The queue runner reads [`free_bytes`] each poll and starts nothing new while the build disk is
//! nearly full. A failed step whose output [`mentions_full_disk`] is named as a full disk.

use std::io;
use std::path::Path;
use std::sync::Arc;

/// How much space a path's file system has free, in bytes. The queue host is given one, so tests
/// use a fake.
pub type FreeSpace = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

/// The bytes in a GB, as `df -h` and `[queue] min_free_disk_gb` count them.
pub const GB: u64 = 1024 * 1024 * 1024;

/// The free space an unprivileged process may use on the file system of `path`. A path that
/// doesn't exist yet is read at its nearest existing ancestor. Off unix there is no reading.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let existing = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.exists())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} and every folder above it are missing", path.display()),
            )
        })?;
    statvfs_free(existing)
}

#[cfg(unix)]
fn statvfs_free(path: &Path) -> io::Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `stat` is plain old data that statvfs fills in, and `c_path` is a valid C string
    // that outlives the call.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // The field types differ between platforms (u32 on macOS, u64 on Linux).
    #[allow(clippy::unnecessary_cast)]
    let (available, fragment) = (stat.f_bavail as u64, stat.f_frsize as u64);
    Ok(available.saturating_mul(fragment))
}

#[cfg(not(unix))]
fn statvfs_free(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free disk space can only be read on unix",
    ))
}

/// `bytes` in GB, rounded down to one decimal.
pub fn gb_of(bytes: u64) -> f64 {
    ((bytes as f64 / GB as f64) * 10.0).floor() / 10.0
}

/// The texts that say a write failed on a full disk: the C library's message, and Rust's
/// `os error 28` (`ENOSPC`).
const FULL_DISK_PATTERNS: [&str; 2] = ["no space left on device", "os error 28"];

/// The longest pattern, less one: what [`FullDiskScan`] keeps of a chunk for the next one.
const CARRY: usize = {
    let mut longest = 0;
    let mut i = 0;
    while i < FULL_DISK_PATTERNS.len() {
        if FULL_DISK_PATTERNS[i].len() > longest {
            longest = FULL_DISK_PATTERNS[i].len();
        }
        i += 1;
    }
    longest - 1
};

/// Whether `text` says that a write failed because the disk was full. Case doesn't matter.
pub fn mentions_full_disk(text: &str) -> bool {
    let mut scan = FullDiskScan::default();
    scan.feed(text.as_bytes());
    scan.found()
}

/// [`mentions_full_disk`] over output read in chunks: a match split between two chunks is found.
#[derive(Debug, Default)]
pub struct FullDiskScan {
    tail: Vec<u8>,
    found: bool,
}

impl FullDiskScan {
    /// Scan the next chunk.
    pub fn feed(&mut self, chunk: &[u8]) {
        if self.found {
            return;
        }
        let mut joined = std::mem::take(&mut self.tail);
        joined.extend_from_slice(chunk);
        let lower = joined.to_ascii_lowercase();
        self.found = FULL_DISK_PATTERNS
            .iter()
            .any(|p| lower.windows(p.len()).any(|w| w == p.as_bytes()));
        let keep = joined.len().saturating_sub(CARRY);
        self.tail = joined.split_off(keep);
    }

    /// Whether a chunk so far said the disk was full.
    pub fn found(&self) -> bool {
        self.found
    }

    /// Scan the file at `path`. A file that can't be read says nothing.
    pub fn file(path: &Path) -> bool {
        use std::io::Read;
        let Ok(mut file) = std::fs::File::open(path) else {
            return false;
        };
        let mut scan = Self::default();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match file.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => scan.feed(&buf[..n]),
            }
            if scan.found {
                break;
            }
        }
        scan.found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_texts_of_a_full_disk_are_found_in_any_case() {
        assert!(mentions_full_disk(
            "error: failed to write `target/debug/deps/x.o`: No space left on device"
        ));
        assert!(mentions_full_disk(
            "Error: Os { code: 28 } (os error 28) while linking"
        ));
        assert!(mentions_full_disk("NO SPACE LEFT ON DEVICE"));
        assert!(!mentions_full_disk("test result: FAILED. 1 failed"));
        assert!(!mentions_full_disk("os error 2"));
    }

    #[test]
    fn a_match_split_between_two_chunks_is_found() {
        let text = b"cargo: write failed: No space left on device\n";
        for cut in 0..text.len() {
            let mut scan = FullDiskScan::default();
            scan.feed(&text[..cut]);
            scan.feed(&text[cut..]);
            assert!(scan.found(), "cut at {cut}");
        }
        let mut scan = FullDiskScan::default();
        scan.feed(b"No space ");
        scan.feed(b"left");
        assert!(!scan.found());
    }

    #[test]
    fn a_file_is_scanned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log");
        std::fs::write(&path, "x".repeat(200_000) + "(os error 28)").unwrap();
        assert!(FullDiskScan::file(&path));
        std::fs::write(&path, "all fine").unwrap();
        assert!(!FullDiskScan::file(&path));
        assert!(!FullDiskScan::file(&dir.path().join("missing")));
    }

    #[test]
    fn gb_are_rounded_down_to_one_decimal() {
        assert_eq!(gb_of(0), 0.0);
        assert_eq!(gb_of(20 * GB), 20.0);
        assert_eq!(gb_of(12 * GB + GB / 3), 12.3);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_path_is_read_at_its_nearest_folder() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not").join("yet");
        assert_eq!(free_bytes(&missing).is_ok(), free_bytes(dir.path()).is_ok());
        assert!(free_bytes(dir.path()).is_ok());
    }
}

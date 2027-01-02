//! Files only their owner may read: the server token ([`crate::server_token`]) and the other
//! servers' keys ([`crate::server_remotes`]).
//!
//! A file is made with mode 0600 from the start, replaced by a rename so that no reader sees half
//! of it, and refused when its group or others can read it. Each error names `what` the file is,
//! such as `the server token file`, and its path, never its content.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::error::{ConductorError, Result};

/// Open a new file at `path` that only its owner can read and write. Fails if it exists.
pub(crate) fn create(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Wraps an I/O error with what was being done and to which path, keeping its kind.
pub(crate) fn io_context<'a>(
    action: &'a str,
    path: &'a Path,
) -> impl FnOnce(std::io::Error) -> ConductorError + 'a {
    move |e| {
        ConductorError::Io(std::io::Error::new(
            e.kind(),
            format!("failed to {action} {}: {e}", path.display()),
        ))
    }
}

/// Write `content` to `file`, which is open at `path`, and sync it.
pub(crate) fn write(mut file: File, content: &str, what: &str, path: &Path) -> Result<()> {
    file.write_all(content.as_bytes())
        .map_err(io_context(&format!("write {what}"), path))?;
    file.sync_all()
        .map_err(io_context(&format!("sync {what}"), path))
}

/// Put `content` at `path` with mode 0600, in place of what is there: written to a temporary file
/// beside it, then renamed. A failure leaves the old file as it was, and no temporary file.
pub(crate) fn replace(path: &Path, content: &str, what: &str) -> Result<()> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "private".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", ulid::Ulid::new()));
    let result = (|| -> Result<()> {
        let file = create(&tmp).map_err(io_context(&format!("create {what}"), &tmp))?;
        write(file, content, what, &tmp)?;
        std::fs::rename(&tmp, path).map_err(io_context(&format!("replace {what}"), path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The content of `path`, refused when its group or others have any access to it.
pub(crate) fn read(path: &Path, what: &str) -> Result<String> {
    let action = format!("read {what}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(io_context(&action, path))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(ConductorError::Config(format!(
                "{what} {} can be read by other users (mode {:o}); run `chmod 600 {}`",
                path.display(),
                mode & 0o777,
                path.display()
            )));
        }
    }
    std::fs::read_to_string(path).map_err(io_context(&action, path))
}

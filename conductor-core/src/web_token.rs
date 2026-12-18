//! The optional bearer token that conductor-web requires when one is configured.
//!
//! The token comes from `CONDUCTOR_WEB_TOKEN` or the file `~/.conductor/web-token` (mode 0600),
//! and the variable wins. `conductor web token` creates and rotates the file. conductor-web
//! reads the token once at startup, so a rotated token takes effect when it restarts.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config;
use crate::error::{ConductorError, Result};

/// The environment variable that sets the token, overriding the file.
pub const ENV_VAR: &str = "CONDUCTOR_WEB_TOKEN";

/// Where the token file lives: `~/.conductor/web-token`.
pub fn token_path() -> PathBuf {
    config::conductor_dir().join("web-token")
}

/// A new token: 32 random bytes, hex-encoded (64 characters).
pub fn generate() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| ConductorError::Io(std::io::Error::other(format!("random bytes: {e}"))))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Open a new file at `path` that only its owner can read and write. Fails if it exists.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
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
fn io_context<'a>(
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

/// Write `token` and a newline to `file`, which is open at `path`, and sync it.
fn write_token(mut file: std::fs::File, token: &str, path: &Path) -> Result<()> {
    writeln!(file, "{token}").map_err(io_context("write the web token file", path))?;
    file.sync_all()
        .map_err(io_context("sync the web token file", path))
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(io_context("create the web token directory", parent))?;
        }
    }
    Ok(())
}

/// Read the token file, refusing one that group or other can read and one that is empty.
fn read_file(path: &Path) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(io_context("read the web token file", path))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(ConductorError::Config(format!(
                "the web token file {} can be read by other users (mode {:o}); \
                 run `chmod 600 {}`",
                path.display(),
                mode & 0o777,
                path.display()
            )));
        }
    }
    let token = std::fs::read_to_string(path)
        .map_err(io_context("read the web token file", path))?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(ConductorError::Config(format!(
            "the web token file {} is empty; run `conductor web token --rotate`",
            path.display()
        )));
    }
    Ok(token)
}

/// The token in `path`, creating the file (mode 0600) with a new token when there is none.
/// The `bool` is true when this call created it.
pub fn get_or_create(path: &Path) -> Result<(String, bool)> {
    ensure_parent(path)?;
    let token = generate()?;
    match create_private(path) {
        Ok(file) => {
            write_token(file, &token, path)?;
            Ok((token, true))
        }
        // Another call created it first, or it was already there: read it.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok((read_file(path)?, false)),
        Err(e) => Err(io_context("create the web token file", path)(e)),
    }
}

/// Replace the token in `path` with a new one (mode 0600), and return it.
pub fn rotate(path: &Path) -> Result<String> {
    ensure_parent(path)?;
    let token = generate()?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "web-token".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", ulid::Ulid::new()));
    let result = (|| -> Result<()> {
        let file = create_private(&tmp).map_err(io_context("create the web token file", &tmp))?;
        write_token(file, &token, &tmp)?;
        std::fs::rename(&tmp, path).map_err(io_context("replace the web token file", path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| token)
}

/// The token conductor-web should require, if any: a non-empty `env` value, else the file at
/// `path` when it exists. A missing file gives `None`.
pub fn load_configured(env: Option<OsString>, path: &Path) -> Result<Option<String>> {
    if let Some(value) = env {
        let value = value.to_string_lossy().trim().to_string();
        if !value.is_empty() {
            return Ok(Some(value));
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => read_file(path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_context("read the web token file", path)(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn generate_is_64_hex_chars_and_random() {
        let a = generate().unwrap();
        let b = generate().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn get_or_create_creates_once_then_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("web-token");
        let (first, created) = get_or_create(&path).unwrap();
        assert!(created);
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        let (second, created) = get_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(first, second);
    }

    #[test]
    fn rotate_changes_the_token_and_keeps_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        let (old, _) = get_or_create(&path).unwrap();
        let new = rotate(&path).unwrap();
        assert_ne!(old, new);
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        assert_eq!(load_configured(None, &path).unwrap(), Some(new));
        // No temp file left behind.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn missing_file_and_no_env_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        assert_eq!(load_configured(None, &path).unwrap(), None);
    }

    #[test]
    fn env_beats_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        get_or_create(&path).unwrap();
        let got = load_configured(Some(" from-env \n".into()), &path).unwrap();
        assert_eq!(got.as_deref(), Some("from-env"));
    }

    #[test]
    fn empty_env_counts_as_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        assert_eq!(load_configured(Some("  ".into()), &path).unwrap(), None);
        let (token, _) = get_or_create(&path).unwrap();
        assert_eq!(
            load_configured(Some("".into()), &path).unwrap(),
            Some(token)
        );
    }

    #[cfg(unix)]
    #[test]
    fn readable_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        std::fs::write(&path, "abc\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load_configured(None, &path).unwrap_err().to_string();
        assert!(err.contains("chmod 600"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn empty_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        std::fs::write(&path, "\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = load_configured(None, &path).unwrap_err().to_string();
        assert!(err.contains("empty"), "{err}");
    }

    /// Assert that `err` says what failed and on which path.
    fn assert_names(err: ConductorError, action: &str, path: &Path) {
        let err = err.to_string();
        let expected = format!("failed to {action} {}: ", path.display());
        assert!(err.contains(&expected), "{err}");
    }

    #[test]
    fn parent_directory_failure_names_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("not-a-dir");
        std::fs::write(&parent, "").unwrap();
        let path = parent.join("web-token");
        let action = "create the web token directory";
        assert_names(get_or_create(&path).unwrap_err(), action, &parent);
        assert_names(rotate(&path).unwrap_err(), action, &parent);
    }

    #[cfg(unix)]
    #[test]
    fn stat_and_create_failures_name_the_file() {
        let dir = tempfile::tempdir().unwrap();
        // Longer than any file system allows, so it fails with something other than NotFound.
        let path = dir.path().join("x".repeat(300));
        assert_names(
            load_configured(None, &path).unwrap_err(),
            "read the web token file",
            &path,
        );
        assert_names(
            get_or_create(&path).unwrap_err(),
            "create the web token file",
            &path,
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        std::os::unix::fs::symlink(dir.path().join("gone"), &path).unwrap();
        let action = "read the web token file";
        assert_names(load_configured(None, &path).unwrap_err(), action, &path);
        assert_names(get_or_create(&path).unwrap_err(), action, &path);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_content_names_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // A private directory passes the mode check and then can't be read as a file.
        let path = dir.path().join("web-token");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_names(
            load_configured(None, &path).unwrap_err(),
            "read the web token file",
            &path,
        );
    }

    #[test]
    fn failed_rename_names_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("web-token");
        std::fs::create_dir(&path).unwrap();
        assert_names(
            rotate(&path).unwrap_err(),
            "replace the web token file",
            &path,
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

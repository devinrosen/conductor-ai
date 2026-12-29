//! The optional bearer token of conductor's API server, from before the named keys.
//!
//! The token comes from `CONDUCTOR_SERVER_TOKEN` or the file `~/.conductor/server-token` (mode
//! 0600), and the variable wins. `conductor server token` creates and rotates the file.
//! `conductor server run` reads the token once at startup and stores it as the key
//! `server-token` ([`crate::server_keys::adopt_token`]), so a rotated token takes effect when it
//! restarts.
//!
//! Until 0.42 the file was `web-token` and the variable `CONDUCTOR_WEB_TOKEN`: [`resolve_file`]
//! renames the old file, and [`refuse_old_env`] refuses the old variable.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{ConductorError, Result};

/// The environment variable that sets the token, overriding the file.
pub const ENV_VAR: &str = "CONDUCTOR_SERVER_TOKEN";

/// What [`ENV_VAR`] was called until 0.42. Setting it is an error ([`refuse_old_env`]).
pub const OLD_ENV_VAR: &str = "CONDUCTOR_WEB_TOKEN";

const FILE_NAME: &str = "server-token";

/// What [`FILE_NAME`] was called until 0.42.
const OLD_FILE_NAME: &str = "web-token";

/// The token file, as [`resolve_file`] found it.
#[derive(Debug, PartialEq, Eq)]
pub struct TokenFile {
    /// `server-token` in the conductor directory. It may not exist.
    pub path: PathBuf,
    /// What the user should know: a `web-token` that is no longer used is still there.
    pub warning: Option<String>,
}

/// The token file in `dir` (`~/.conductor`). A `web-token` of an older conductor becomes
/// `server-token` first, by a rename, so its content and mode stay the same. When both exist,
/// `server-token` is the one used and the warning names the other.
///
/// Every command that reads or writes the token calls this first, so no `server-token` is made
/// while a `web-token` waits to be moved, and the rename can't replace a newer token.
pub fn resolve_file(dir: &Path) -> Result<TokenFile> {
    let path = dir.join(FILE_NAME);
    let old = dir.join(OLD_FILE_NAME);
    let mut warning = None;
    if exists(&old)? {
        if exists(&path)? {
            warning = Some(format!(
                "both {} and {} exist: using {}; delete the other, which is no longer used",
                path.display(),
                old.display(),
                path.display()
            ));
        } else {
            match std::fs::rename(&old, &path) {
                Ok(()) => tracing::info!("Renamed {} to {}", old.display(), path.display()),
                // Another process renamed it first.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_context("rename to server-token", &old)(e)),
            }
        }
    }
    Ok(TokenFile { path, warning })
}

/// Whether something is at `path`, a dangling symlink included.
fn exists(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_context("read the server token file", path)(e)),
    }
}

/// Refuse `value`, the value of [`OLD_ENV_VAR`], unless it is unset or blank. A server that
/// ignored it would start without the token its user set.
pub fn refuse_old_env(value: Option<OsString>) -> Result<()> {
    match value {
        Some(value) if !value.to_string_lossy().trim().is_empty() => {
            Err(ConductorError::Config(format!(
                "{OLD_ENV_VAR} is now {ENV_VAR}: set {ENV_VAR} instead and unset {OLD_ENV_VAR}"
            )))
        }
        _ => Ok(()),
    }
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
    writeln!(file, "{token}").map_err(io_context("write the server token file", path))?;
    file.sync_all()
        .map_err(io_context("sync the server token file", path))
}

fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(io_context("create the server token directory", parent))?;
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
            .map_err(io_context("read the server token file", path))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(ConductorError::Config(format!(
                "the server token file {} can be read by other users (mode {:o}); \
                 run `chmod 600 {}`",
                path.display(),
                mode & 0o777,
                path.display()
            )));
        }
    }
    let token = std::fs::read_to_string(path)
        .map_err(io_context("read the server token file", path))?
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(ConductorError::Config(format!(
            "the server token file {} is empty; run `conductor server token --rotate`",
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
        Err(e) => Err(io_context("create the server token file", path)(e)),
    }
}

/// The token in `dir` (`~/.conductor`), under either name of the file, changing nothing: unlike
/// [`resolve_file`], it leaves a `web-token` where a running `conductor-web` finds it. `None`
/// when there is no file.
pub fn peek(dir: &Path) -> Result<Option<String>> {
    for name in [FILE_NAME, OLD_FILE_NAME] {
        let path = dir.join(name);
        if exists(&path)? {
            return read_file(&path).map(Some);
        }
    }
    Ok(None)
}

/// Write `token` to a new token file in `dir` (mode 0600), and return its path. Fails when there
/// is one.
pub fn store_new(dir: &Path, token: &str) -> Result<PathBuf> {
    let path = dir.join(FILE_NAME);
    ensure_parent(&path)?;
    let file = create_private(&path).map_err(io_context("create the server token file", &path))?;
    write_token(file, token, &path)?;
    Ok(path)
}

/// Replace the token in `path` with a new one (mode 0600), and return it.
pub fn rotate(path: &Path) -> Result<String> {
    ensure_parent(path)?;
    let token = generate()?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| FILE_NAME.to_string());
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", ulid::Ulid::new()));
    let result = (|| -> Result<()> {
        let file =
            create_private(&tmp).map_err(io_context("create the server token file", &tmp))?;
        write_token(file, &token, &tmp)?;
        std::fs::rename(&tmp, path).map_err(io_context("replace the server token file", path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| token)
}

/// Whether [`ENV_VAR`] is set to something other than blanks, which the server uses as its token.
pub fn env_token_set() -> bool {
    std::env::var_os(ENV_VAR).is_some_and(|v| !v.to_string_lossy().trim().is_empty())
}

/// The token the server should require, if any: a non-empty `env` value, else the file at
/// `path` when it exists. A missing file gives `None`.
pub fn load_configured(env: Option<OsString>, path: &Path) -> Result<Option<String>> {
    if let Some(value) = env {
        let value = value.to_string_lossy().trim().to_string();
        if !value.is_empty() {
            return Ok(Some(value));
        }
    }
    if exists(path)? {
        read_file(path).map(Some)
    } else {
        Ok(None)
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
        let path = dir.path().join("sub").join("server-token");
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
        let path = dir.path().join("server-token");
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
        let path = dir.path().join("server-token");
        assert_eq!(load_configured(None, &path).unwrap(), None);
    }

    #[test]
    fn env_beats_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server-token");
        get_or_create(&path).unwrap();
        let got = load_configured(Some(" from-env \n".into()), &path).unwrap();
        assert_eq!(got.as_deref(), Some("from-env"));
    }

    #[test]
    fn empty_env_counts_as_unset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server-token");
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
        let path = dir.path().join("server-token");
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
        let path = dir.path().join("server-token");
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
        let path = parent.join("server-token");
        let action = "create the server token directory";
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
            "read the server token file",
            &path,
        );
        assert_names(
            get_or_create(&path).unwrap_err(),
            "create the server token file",
            &path,
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server-token");
        std::os::unix::fs::symlink(dir.path().join("gone"), &path).unwrap();
        let action = "read the server token file";
        assert_names(load_configured(None, &path).unwrap_err(), action, &path);
        assert_names(get_or_create(&path).unwrap_err(), action, &path);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_content_names_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // A private directory passes the mode check and then can't be read as a file.
        let path = dir.path().join("server-token");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_names(
            load_configured(None, &path).unwrap_err(),
            "read the server token file",
            &path,
        );
    }

    #[test]
    fn failed_rename_names_the_file_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server-token");
        std::fs::create_dir(&path).unwrap();
        assert_names(
            rotate(&path).unwrap_err(),
            "replace the server token file",
            &path,
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    /// Write `token` to `name` in `dir` with mode 0600.
    fn put(dir: &Path, name: &str, token: &str) -> PathBuf {
        let path = dir.join(name);
        write_token(create_private(&path).unwrap(), token, &path).unwrap();
        path
    }

    #[test]
    fn an_old_token_file_is_renamed_with_its_content_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let old = put(dir.path(), OLD_FILE_NAME, "paired");
        let file = resolve_file(dir.path()).unwrap();
        assert_eq!(file.path, dir.path().join(FILE_NAME));
        assert_eq!(file.warning, None);
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(&file.path).unwrap(), "paired\n");
        #[cfg(unix)]
        assert_eq!(mode(&file.path), 0o600);
        // The second call finds nothing to move, and the token is still the same.
        assert_eq!(resolve_file(dir.path()).unwrap(), file);
        let (token, created) = get_or_create(&file.path).unwrap();
        assert_eq!((token.as_str(), created), ("paired", false));
    }

    #[test]
    fn with_both_token_files_the_new_one_is_used_and_the_warning_names_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let old = put(dir.path(), OLD_FILE_NAME, "old");
        let new = put(dir.path(), FILE_NAME, "new");
        let file = resolve_file(dir.path()).unwrap();
        assert_eq!(file.path, new);
        let warning = file.warning.unwrap();
        assert!(warning.contains(&old.display().to_string()), "{warning}");
        assert_eq!(load_configured(None, &new).unwrap().as_deref(), Some("new"));
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old\n");
    }

    #[test]
    fn peek_reads_either_file_and_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(peek(dir.path()).unwrap(), None);
        let old = put(dir.path(), OLD_FILE_NAME, "old");
        assert_eq!(peek(dir.path()).unwrap().as_deref(), Some("old"));
        assert!(old.exists());
        put(dir.path(), FILE_NAME, "new");
        assert_eq!(peek(dir.path()).unwrap().as_deref(), Some("new"));
    }

    #[test]
    fn a_given_token_is_stored_once_in_a_private_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let path = store_new(&home, "paired").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "paired\n");
        #[cfg(unix)]
        assert_eq!(mode(&path), 0o600);
        store_new(&home, "other").unwrap_err();
        assert_eq!(peek(&home).unwrap().as_deref(), Some("paired"));
    }

    #[test]
    fn without_a_token_file_nothing_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let file = resolve_file(dir.path()).unwrap();
        assert_eq!(file.warning, None);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        // Nor when the directory doesn't exist yet.
        assert!(resolve_file(&dir.path().join("none")).is_ok());
    }

    #[test]
    fn the_old_variable_is_refused_unless_blank() {
        let err = refuse_old_env(Some("x".into())).unwrap_err().to_string();
        assert!(err.contains("CONDUCTOR_WEB_TOKEN"), "{err}");
        assert!(err.contains("CONDUCTOR_SERVER_TOKEN"), "{err}");
        refuse_old_env(None).unwrap();
        refuse_old_env(Some("".into())).unwrap();
        refuse_old_env(Some("  \n".into())).unwrap();
    }
}

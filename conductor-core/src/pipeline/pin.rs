//! `.conductor/pipeline.toml`: the pipeline base version a repo pins.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::{ConductorError, Result};

/// Path of the pin file relative to a repo root.
pub const PIN_FILE: &str = ".conductor/pipeline.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PipelineConfig {
    base: Option<String>,
}

/// Where a repo's pin file lives.
pub fn pin_path(repo_root: &Path) -> PathBuf {
    repo_root.join(PIN_FILE)
}

/// A pipeline base version is `X.Y.Z`, digits only. It becomes a cache path component and
/// part of a download URL, so nothing else is accepted.
pub fn validate_version(version: &str) -> Result<()> {
    let parts: Vec<&str> = version.split('.').collect();
    let ok = parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err(ConductorError::InvalidInput(format!(
            "invalid pipeline base version '{version}': expected X.Y.Z, for example 0.24.0"
        )))
    }
}

/// An io failure that names the action and the path, which a bare `ConductorError::Io`
/// (just the OS message) does not: `failed to <action> <path>: <error>`.
pub(super) fn io_err(action: &str, path: &Path, e: std::io::Error) -> ConductorError {
    ConductorError::InvalidInput(format!("failed to {action} {}: {e}", path.display()))
}

/// Read the pinned base version from `<repo_root>/.conductor/pipeline.toml`. `Ok(None)` when
/// the file doesn't exist; an error naming the file when it is malformed.
pub fn read_pin(repo_root: &Path) -> Result<Option<String>> {
    let path = pin_path(repo_root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err("read", &path, e)),
    };
    let config: PipelineConfig = toml::from_str(&text)
        .map_err(|e| ConductorError::InvalidInput(format!("invalid {}: {e}", path.display())))?;
    let base = config.base.ok_or_else(|| {
        ConductorError::InvalidInput(format!("{} has no `base` version", path.display()))
    })?;
    validate_version(&base)
        .map_err(|e| ConductorError::InvalidInput(format!("{}: {e}", path.display())))?;
    Ok(Some(base))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_with(pin: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
        if let Some(text) = pin {
            std::fs::write(pin_path(dir.path()), text).unwrap();
        }
        dir
    }

    fn err_of(pin: &str) -> String {
        let dir = repo_with(Some(pin));
        read_pin(dir.path()).unwrap_err().to_string()
    }

    #[test]
    fn no_file_means_no_pin() {
        let dir = repo_with(None);
        assert_eq!(read_pin(dir.path()).unwrap(), None);
    }

    #[test]
    fn reads_a_valid_pin() {
        let dir = repo_with(Some("base = \"0.24.0\"\n"));
        assert_eq!(read_pin(dir.path()).unwrap().as_deref(), Some("0.24.0"));
    }

    #[test]
    fn unknown_key_is_refused_and_named() {
        let msg = err_of("base = \"0.24.0\"\nbse = \"1\"\n");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("bse"), "{msg}");
    }

    #[test]
    fn missing_base_is_reported() {
        let msg = err_of("");
        assert!(msg.contains("pipeline.toml"), "{msg}");
        assert!(msg.contains("no `base` version"), "{msg}");
    }

    #[test]
    fn bad_versions_are_refused() {
        for bad in ["v0.24", "../x", "0.24", "0.24.0.1", "0.24.x", "", "1.2.-3"] {
            let msg = err_of(&format!("base = \"{bad}\"\n"));
            assert!(msg.contains("pipeline.toml"), "{bad}: {msg}");
            assert!(msg.contains("X.Y.Z"), "{bad}: {msg}");
        }
    }

    #[test]
    fn non_string_base_is_refused() {
        assert!(err_of("base = 24\n").contains("pipeline.toml"));
    }

    #[test]
    fn invalid_toml_names_the_file() {
        assert!(err_of("base = = 1").contains("pipeline.toml"));
    }
}

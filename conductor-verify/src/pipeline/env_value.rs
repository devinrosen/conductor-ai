//! Read a script step's value that may arrive in a file instead of the environment (#4413).
//!
//! On Linux one environment string (`NAME=value`) may be at most 131,072 bytes. A script step
//! whose value is longer gets `NAME_FILE`, the path of a file holding the value, with `NAME`
//! unset (runkon/runkon#469). In practice that is `PRIOR_CONTEXTS`. The conductor commands a
//! pipeline script runs inherit both, so they read the value by the rule the scripts'
//! `env_value` (`.conductor/scripts/lib-env-value.sh`) uses:
//!
//! - `NAME_FILE` set and not empty: the file's contents. A file that can't be read is an error
//!   that names it, never an empty value.
//! - otherwise `NAME`, with an unset or non-UTF-8 value read as `""`.

use std::ffi::OsString;
use std::path::Path;

/// The value of the environment variable `name`, or of the file `{name}_FILE` names.
/// The error is a message naming the file.
pub fn env_value(name: &str) -> std::result::Result<String, String> {
    env_value_from(name, |k| std::env::var_os(k))
}

/// [`env_value`] with the environment given as `lookup`, so tests need no process environment.
pub fn env_value_from(
    name: &str,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> std::result::Result<String, String> {
    let file_var = format!("{name}_FILE");
    match lookup(&file_var) {
        Some(path) if !path.is_empty() => {
            let path = Path::new(&path);
            std::fs::read_to_string(path)
                .map_err(|e| format!("could not read {file_var} {}: {e}", path.display()))
        }
        _ => Ok(lookup(name)
            .and_then(|v| v.into_string().ok())
            .unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn the_file_wins_over_the_variable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prior.json");
        let big = format!(
            "[{{\"step\":\"x\",\"context\":\"{}\"}}]\n",
            "p".repeat(300_000)
        );
        std::fs::write(&file, &big).unwrap();
        let got = env_value_from(
            "PRIOR_CONTEXTS",
            env(&[
                ("PRIOR_CONTEXTS", "[]"),
                ("PRIOR_CONTEXTS_FILE", file.to_str().unwrap()),
            ]),
        );
        assert_eq!(got.unwrap(), big);
    }

    #[test]
    fn an_empty_file_variable_falls_back_to_the_variable() {
        let got = env_value_from(
            "PRIOR_CONTEXTS",
            env(&[("PRIOR_CONTEXTS", "[1]"), ("PRIOR_CONTEXTS_FILE", "")]),
        );
        assert_eq!(got.unwrap(), "[1]");
        let got = env_value_from("PRIOR_CONTEXTS", env(&[("PRIOR_CONTEXTS", "[2]")]));
        assert_eq!(got.unwrap(), "[2]");
    }

    #[test]
    fn both_unset_is_empty() {
        assert_eq!(env_value_from("PRIOR_CONTEXTS", env(&[])).unwrap(), "");
    }

    #[test]
    fn a_missing_file_is_an_error_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gone.json");
        let err = env_value_from(
            "PRIOR_CONTEXTS",
            env(&[
                ("PRIOR_CONTEXTS", "[]"),
                ("PRIOR_CONTEXTS_FILE", file.to_str().unwrap()),
            ]),
        )
        .unwrap_err();
        assert!(err.contains("PRIOR_CONTEXTS_FILE"), "{err}");
        assert!(err.contains(file.to_str().unwrap()), "{err}");
    }
}

//! `[scripts] extensions` in `.conductor/pipeline.toml` (#4162): the script endings a repo adds
//! to runkon's default list.
//!
//! ```toml
//! [scripts]
//! extensions = ["kts"]
//! ```
//!
//! A script named without its ending (`run = ".conductor/scripts/verify"`, or `lib_path verify`)
//! is then also found as `verify.kts`, so the repo's file replaces the base's `verify.sh`. The
//! key only adds: the list stays an allowlist, so a stray file such as the `verify.sh-E` that
//! `sed -i -E` leaves behind never counts as a script.

use std::path::Path;

use runkon_flow::dsl::ScriptExtensions;

use super::pin::read_pipeline_toml;
use super::resolve::layered_pipeline_setting;
use crate::error::Result;

/// The effective list for a table's `extensions`: the defaults plus `extras`. An ending has only
/// ASCII letters, digits, `_` and `-`, which is stricter than runkon: shell code reads the list
/// too, where a `*` would be a pattern. The caller adds the file to the error.
pub(super) fn parse_script_extensions(
    extras: &[String],
) -> std::result::Result<ScriptExtensions, String> {
    let explain = |problem: String| {
        format!(
            "`[scripts] extensions`: {problem}. The key adds script extensions to the default \
             list, each written without its dot, for example \"kts\""
        )
    };
    let extensions = ScriptExtensions::with_extras(extras)
        .map_err(|e| explain(e.to_string()))?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if let Some(bad) = extras.iter().find(|e| !e.chars().all(allowed)) {
        return Err(explain(format!(
            "script extension {bad:?} may have only ASCII letters, digits, `_` and `-`"
        )));
    }
    Ok(extensions)
}

/// The script endings that apply in `working_dir`: the default list plus the `[scripts]
/// extensions` of the worktree's `pipeline.toml` when the file exists (it shadows the repo's as
/// a whole), else of the repo's. An invalid file is an error.
pub fn script_extensions(working_dir: &Path, repo_path: &Path) -> Result<ScriptExtensions> {
    let read = |root: &Path| Ok(read_pipeline_toml(root)?.map(|p| p.script_extensions));
    Ok(layered_pipeline_setting(working_dir, repo_path, read)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::write_fixture;

    fn root(toml: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(text) = toml {
            write_fixture(dir.path(), ".conductor/pipeline.toml", text);
        }
        dir
    }

    #[test]
    fn the_worktrees_file_wins_over_the_repos_as_a_whole() {
        let repo = root(Some("[scripts]\nextensions = [\"kts\"]\n"));
        let own = root(Some("[scripts]\nextensions = [\"scala\"]\n"));
        let got = script_extensions(own.path(), repo.path()).unwrap();
        assert_eq!(got.extras(), ["scala"]);
        // A worktree file without the key still shadows the repo's.
        let without = root(Some("base = \"9.9.9\"\n"));
        let got = script_extensions(without.path(), repo.path()).unwrap();
        assert_eq!(got, ScriptExtensions::default());
        // A worktree with no `.conductor/` uses the repo's.
        let bare = root(None);
        let got = script_extensions(bare.path(), repo.path()).unwrap();
        assert_eq!(got.extras(), ["kts"]);
    }

    #[test]
    fn no_file_gives_the_default_list_and_a_bad_one_is_an_error() {
        let bare = root(None);
        assert_eq!(
            script_extensions(bare.path(), bare.path()).unwrap(),
            ScriptExtensions::default()
        );
        let bad = root(Some("[scripts]\nextensions = [\".kts\"]\n"));
        let err = script_extensions(bad.path(), bad.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("pipeline.toml"), "{err}");
        assert!(err.contains(".kts"), "{err}");
    }
}

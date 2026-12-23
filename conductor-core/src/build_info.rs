//! Build identity, supplied at runtime by each binary.
//!
//! The git SHA and commit time change on every commit, so they must not be
//! compile-time inputs of conductor-core (that would recompile core and every
//! dependent crate per commit). Each binary crate computes them in its own
//! `build.rs` (see `build-support/git_info.rs`) and calls [`init`] first thing
//! in `main()`. Until then [`get`] reports `"unknown"`.

use std::sync::OnceLock;

/// Git identity of the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildInfo {
    /// Short git commit SHA (`"unknown"` outside a git checkout).
    pub git_sha: &'static str,
    /// Commit time (ISO 8601) of that commit.
    pub commit_time: &'static str,
}

impl BuildInfo {
    pub const UNKNOWN: BuildInfo = BuildInfo {
        git_sha: "unknown",
        commit_time: "unknown",
    };
}

static BUILD_INFO: OnceLock<BuildInfo> = OnceLock::new();

/// Record the build identity for this process. The first call wins.
pub fn init(info: BuildInfo) {
    set_in(&BUILD_INFO, info);
}

fn set_in(lock: &OnceLock<BuildInfo>, info: BuildInfo) {
    let _ = lock.set(info);
}

fn get_from(lock: &OnceLock<BuildInfo>) -> BuildInfo {
    lock.get().copied().unwrap_or(BuildInfo::UNKNOWN)
}

/// The recorded build identity, or [`BuildInfo::UNKNOWN`] if [`init`] was never called.
pub fn get() -> BuildInfo {
    get_from(&BUILD_INFO)
}

/// Cargo package version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Build a [`BuildInfo`] from the calling crate's `CONDUCTOR_GIT_*` env
/// (emitted by its `build.rs`).
#[macro_export]
macro_rules! git_build_info {
    () => {
        $crate::build_info::BuildInfo {
            git_sha: env!("CONDUCTOR_GIT_SHA"),
            commit_time: env!("CONDUCTOR_GIT_COMMIT_TIME"),
        }
    };
}

/// `<version> (<sha> <commit time>)`, for `--version` output.
#[macro_export]
macro_rules! long_version {
    () => {
        concat!(
            env!("CARGO_PKG_VERSION"),
            " (",
            env!("CONDUCTOR_GIT_SHA"),
            " ",
            env!("CONDUCTOR_GIT_COMMIT_TIME"),
            ")"
        )
    };
}

/// `<version>+<sha>` semver with build metadata.
#[macro_export]
macro_rules! semver_with_build {
    () => {
        concat!(env!("CARGO_PKG_VERSION"), "+", env!("CONDUCTOR_GIT_SHA"))
    };
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    const A: BuildInfo = BuildInfo {
        git_sha: "abc1234",
        commit_time: "2026-01-01T00:00:00+00:00",
    };
    const B: BuildInfo = BuildInfo {
        git_sha: "def5678",
        commit_time: "2026-02-02T00:00:00+00:00",
    };

    #[test]
    fn uninitialised_lock_reports_unknown() {
        let lock = OnceLock::new();
        assert_eq!(get_from(&lock), BuildInfo::UNKNOWN);
    }

    #[test]
    fn set_then_get_returns_exact_values() {
        let lock = OnceLock::new();
        set_in(&lock, A);
        assert_eq!(get_from(&lock), A);
    }

    #[test]
    fn first_set_wins_and_second_does_not_override() {
        let lock = OnceLock::new();
        set_in(&lock, A);
        set_in(&lock, B);
        assert_eq!(get_from(&lock), A);
    }

    #[test]
    fn public_init_and_get_are_consistent() {
        // Process-global: another test may have initialised it first, so only
        // assert that `get()` matches whichever value won.
        init(A);
        let got = get();
        assert_ne!(got, BuildInfo::UNKNOWN);
        init(B);
        assert_eq!(get(), got);
        assert!(VERSION.len() > 1);
    }

    /// How a test reads the version. Split, so that this file's own tests don't contain it.
    const VERSION_ENV: &str = concat!("CARGO_PKG", "_VERSION");

    /// The test functions in `source` that contain [`VERSION_ENV`] outside a
    /// `mod release_version` block. It reads lines, not syntax: rustfmt closes a block at the
    /// indentation of the line that opened it.
    fn version_tests_outside_module(source: &str) -> Vec<String> {
        let mut found = Vec::new();
        // The line that closes the `release_version` module or the test function being read.
        let mut module_end: Option<String> = None;
        let mut test: Option<(String, String)> = None;
        let mut after_test_attribute = false;
        for line in source.lines() {
            let text = line.trim_start();
            let closing = format!("{}}}", &line[..line.len() - text.len()]);
            if let Some(end) = &module_end {
                if line == end {
                    module_end = None;
                }
            } else if let Some((name, end)) = &test {
                if line.contains(VERSION_ENV) && found.last() != Some(name) {
                    found.push(name.clone());
                }
                if line == end {
                    test = None;
                }
            } else if text == "mod release_version {" {
                module_end = Some(closing);
            } else if text.starts_with("#[test]") || text.starts_with("#[tokio::test") {
                after_test_attribute = true;
            } else if after_test_attribute && !text.starts_with("//") {
                let Some((_, rest)) = text.split_once("fn ") else {
                    continue;
                };
                after_test_attribute = false;
                // An empty body is closed on the same line.
                if !text.ends_with('}') {
                    let name = rest.split(['(', '<']).next().unwrap_or(rest);
                    test = Some((name.to_string(), closing));
                }
            }
        }
        found
    }

    #[test]
    fn version_tests_are_found_only_outside_the_module() {
        let read = format!("    assert_eq!(v, env!(\"{VERSION_ENV}\"));");
        let source = |lines: &[&str]| lines.join("\n");

        let hit = source(&["#[test]", "#[cfg(unix)]", "fn hit() {", &read, "}"]);
        assert_eq!(version_tests_outside_module(&hit), ["hit"]);
        let hit = source(&[
            "#[tokio::test(flavor = \"multi_thread\")]",
            "async fn hit() {",
            &read,
            "}",
        ]);
        assert_eq!(version_tests_outside_module(&hit), ["hit"]);

        let indented = format!("    {read}");
        let in_module = [
            "mod release_version {",
            "    #[test]",
            "    fn fine() {",
            &indented,
            "    }",
            "}",
        ];
        assert!(version_tests_outside_module(&source(&in_module)).is_empty());
        // The module's end is seen: a test after it counts again.
        let mut after = in_module.to_vec();
        after.extend(["#[test]", "fn hit() {", &read, "}"]);
        assert_eq!(version_tests_outside_module(&source(&after)), ["hit"]);

        let helper = source(&[
            "#[test]",
            "fn empty() {}",
            "#[test]",
            "fn fine() {",
            "    helper();",
            "}",
            "fn helper() {",
            &read,
            "}",
        ]);
        assert!(version_tests_outside_module(&helper).is_empty());
    }

    fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
        // Not every crate has a `tests` directory.
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.expect("read a source directory").path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }

    /// The release runs the tests in modules named `release_version` again after it raises the
    /// version (#4322), so a test that reads the version must be in one.
    #[test]
    fn tests_reading_the_version_are_in_release_version() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&root).expect("read the workspace") {
            let entry = entry.expect("read the workspace");
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("conductor-") {
                rust_files(&entry.path().join("src"), &mut files);
                rust_files(&entry.path().join("tests"), &mut files);
            }
        }
        assert!(
            files.iter().any(|f| f.ends_with("src/build_info.rs")),
            "no sources found under {}",
            root.display()
        );
        files.sort();
        let mut problems = Vec::new();
        for file in files {
            let source = std::fs::read_to_string(&file).expect("read a source file");
            for test in version_tests_outside_module(&source) {
                problems.push(format!("{}: {test}", file.display()));
            }
        }
        assert!(
            problems.is_empty(),
            "these tests read {VERSION_ENV} outside a `mod release_version` block, so the release \
             wouldn't run them after it raises the version. Move each into one \
             (docs/development.md, \"Tests that depend on the version\").\n{}",
            problems.join("\n")
        );
    }
}

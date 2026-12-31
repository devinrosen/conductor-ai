//! Which pipeline fixture test files verify's `pipeline script tests` check runs (#4275).
//!
//! CI's `Pipeline Scripts` job, the release suite and a hand `run.sh` run every
//! `.conductor/tests/test-*.sh`. Verify runs only the files a change can affect, found by a
//! static scan of the test files (and of `.conductor/scripts/` for `source` lines) each time
//! the check runs. There is no hand-kept list.
//!
//! A test file *names* a string when the string occurs in its text with no character of
//! `[A-Za-z0-9_.-]` right before or right after it. Each changed path under `.conductor/` or
//! `pipeline/` maps to test files (other paths are ignored):
//!
//! - **a test file** `.conductor/tests/test-X.sh`: itself, while it exists, and the tests that
//!   name `test-X.sh`;
//! - **a fixture** `.conductor/tests/fixtures/<rel>`: the tests that name `fixtures/<p>` for a
//!   non-empty component prefix `<p>` of `<rel>` (`release`, `release/x.json`);
//! - **a script** `.conductor/scripts/<B>` (stem `S`, `B` without its ending): the tests that
//!   reference `B` or `S` through `$SCRIPTS/`, `${SCRIPTS}/`, `"$SCRIPTS"/`, `run_script`,
//!   `lib_path` or `.conductor/scripts/`; and, through one level of `source`, the tests that
//!   reference a script with a `source` (or `.`) line naming `B`, or `lib_path S`. A comment
//!   line is not a `source` line;
//! - **any other file**: the tests that name its file name or its repo-relative path.
//!
//! The whole suite runs ([`Selection::All`]) when the diff is unknown, when
//! `.conductor/tests/lib.sh`, `.conductor/tests/run.sh` or this file ([`SCAN_SOURCE`])
//! changed, when the tests can't be read, when a changed path under `.conductor/` or
//! `pipeline/` maps to no existing test file (a change that maps to nothing can't skip tests),
//! or when every test file is affected anyway.
//!
//! [`run_jobs`] gives run.sh a fair share of the cores: the CPU count divided by the size the
//! `compute` pool has now, which the caller passes in (at least 2), unless `RUN_JOBS` is already set.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// This module's own source: a change to it changes the selection, so it runs every file.
pub const SCAN_SOURCE: &str = "conductor-verify/src/pipeline/verify_run/script_select.rs";

const TESTS_DIR: &str = ".conductor/tests";
const SCRIPTS_DIR: &str = ".conductor/scripts";
const TESTS_PREFIX: &str = ".conductor/tests/";
const SCRIPTS_PREFIX: &str = ".conductor/scripts/";
const FIXTURES_PREFIX: &str = ".conductor/tests/fixtures/";
/// Changes to these run every file: every test file loads them.
const RUN_ALL_FILES: [&str; 2] = [".conductor/tests/lib.sh", ".conductor/tests/run.sh"];

/// The test files the check runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// These test files (basenames, sorted), out of `total`; `why` pairs each changed path
    /// under `.conductor/` or `pipeline/` with the tests it mapped to.
    Files {
        files: Vec<String>,
        total: usize,
        why: Vec<(String, Vec<String>)>,
    },
    /// Every test file (run.sh with no file arguments), and why.
    All { reason: String },
}

impl Selection {
    /// The files to pass to run.sh: none for [`Selection::All`].
    pub fn args(&self) -> &[String] {
        match self {
            Selection::Files { files, .. } => files,
            Selection::All { .. } => &[],
        }
    }

    /// The result line's part: `N of M files: <changed> → <tests>; …` or `all: <reason>`.
    pub fn describe(&self) -> String {
        match self {
            Selection::Files { files, total, why } => {
                let pairs: Vec<String> = why
                    .iter()
                    .map(|(changed, tests)| format!("{changed} → {}", tests.join(", ")))
                    .collect();
                format!("{} of {total} files: {}", files.len(), pairs.join("; "))
            }
            Selection::All { reason } => format!("all: {reason}"),
        }
    }
}

fn all(reason: impl Into<String>) -> Selection {
    Selection::All {
        reason: reason.into(),
    }
}

/// The test files of `repo` that the change `changed` (repo-relative paths) can affect.
pub fn select(repo: &Path, changed: &[String], unknown_diff: bool) -> Selection {
    if unknown_diff {
        return all("the diff is unknown");
    }
    if let Some(p) = changed
        .iter()
        .find(|p| RUN_ALL_FILES.contains(&p.as_str()) || p.as_str() == SCAN_SOURCE)
    {
        return all(format!("{p} changed"));
    }
    let tests = match read_tests(&repo.join(TESTS_DIR)) {
        Ok(t) if t.is_empty() => return all(format!("no test-*.sh in {TESTS_DIR}")),
        Ok(t) => t,
        Err(e) => return all(format!("can't read {TESTS_DIR}: {e}")),
    };
    let scripts = match read_scripts(&repo.join(SCRIPTS_DIR)) {
        Ok(s) => s,
        Err(e) => return all(format!("can't read {SCRIPTS_DIR}: {e}")),
    };

    let mut selected = BTreeSet::new();
    let mut why = Vec::new();
    for path in changed
        .iter()
        .filter(|p| p.starts_with(".conductor/") || p.starts_with("pipeline/"))
    {
        let hits = map_path(path, &tests, &scripts);
        if hits.is_empty() {
            return all(format!("{path} maps to no test file"));
        }
        selected.extend(hits.iter().cloned());
        why.push((path.clone(), hits.into_iter().collect()));
    }
    if selected.is_empty() {
        return all("no changed file under .conductor/ or pipeline/");
    }
    if selected.len() == tests.len() {
        return all("every test file is affected");
    }
    Selection::Files {
        files: selected.into_iter().collect(),
        total: tests.len(),
        why,
    }
}

/// The `test-*.sh` files of `dir`: basename → text.
fn read_tests(dir: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("test-") && name.ends_with(".sh")) || !entry.path().is_file() {
            continue;
        }
        let text = std::fs::read(entry.path())?;
        out.insert(name, String::from_utf8_lossy(&text).into_owned());
    }
    Ok(out)
}

/// The files of `dir` (the scripts): basename → text. A missing `dir` is empty (a repo on the
/// pipeline base may have no scripts of its own); any other read error is returned, so the
/// caller runs the whole suite instead of scanning an incomplete set.
fn read_scripts(dir: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    let mut out = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        if !entry.path().is_file() {
            continue;
        }
        let text = std::fs::read(entry.path())?;
        out.insert(
            entry.file_name().to_string_lossy().into_owned(),
            String::from_utf8_lossy(&text).into_owned(),
        );
    }
    Ok(out)
}

/// The existing test files one changed path maps to.
fn map_path(
    path: &str,
    tests: &BTreeMap<String, String>,
    scripts: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let naming = |needles: &[String]| -> BTreeSet<String> {
        tests
            .iter()
            .filter(|(_, text)| needles.iter().any(|n| names(text, n)))
            .map(|(name, _)| name.clone())
            .collect()
    };

    if let Some(rel) = path.strip_prefix(FIXTURES_PREFIX) {
        let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        let needles: Vec<String> = (1..=parts.len())
            .map(|n| format!("fixtures/{}", parts[..n].join("/")))
            .collect();
        return naming(&needles);
    }
    if let Some(rest) = path.strip_prefix(TESTS_PREFIX) {
        if !rest.contains('/') && base.starts_with("test-") && base.ends_with(".sh") {
            let mut hits = naming(&[base.to_string()]);
            if tests.contains_key(base) {
                hits.insert(base.to_string());
            }
            return hits;
        }
    }
    if let Some(rel) = path.strip_prefix(SCRIPTS_PREFIX) {
        let mut hits = naming(&script_refs(rel));
        let stem = stem(base);
        let sourcers: Vec<&String> = scripts
            .iter()
            .filter(|(name, text)| name.as_str() != base && sources(text, base, stem))
            .map(|(name, _)| name)
            .collect();
        for s in sourcers {
            hits.extend(naming(&script_refs(s)));
        }
        return hits;
    }
    naming(&[base.to_string(), path.to_string()])
}

/// `name` without its last ending (`lib-x.sh` → `lib-x`); `name` itself when it has none.
fn stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

/// The strings by which a test references the script `rel` (under `.conductor/scripts/`),
/// with and without its ending.
fn script_refs(rel: &str) -> Vec<String> {
    const PREFIXES: [&str; 10] = [
        "$SCRIPTS/",
        "${SCRIPTS}/",
        "\"$SCRIPTS\"/",
        "run_script ",
        "run_script \"",
        "run_script '",
        "lib_path ",
        "lib_path \"",
        "lib_path '",
        ".conductor/scripts/",
    ];
    let mut forms = vec![rel.to_string()];
    let s = stem(rel);
    if s != rel {
        forms.push(s.to_string());
    }
    PREFIXES
        .iter()
        .flat_map(|p| forms.iter().map(move |f| format!("{p}{f}")))
        .collect()
}

/// Whether a script's text has a `source` (or `.`) line naming `base`, or `lib_path <stem>`.
/// Comment lines don't count.
fn sources(text: &str, base: &str, stem: &str) -> bool {
    let lib_path_stem = [
        format!("lib_path {stem}"),
        format!("lib_path \"{stem}"),
        format!("lib_path '{stem}"),
    ];
    text.lines().map(str::trim_start).any(|line| {
        (line.starts_with("source ") || line.starts_with(". "))
            && (names(line, base) || lib_path_stem.iter().any(|n| names(line, n)))
    })
}

/// A character that continues a name: a needle must not have one on either side.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

/// Whether `text` names `needle`: an occurrence with no name character right before or after.
fn names(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    text.match_indices(needle).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + needle.len()..].chars().next();
        !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char)
    })
}

/// `RUN_JOBS` for run.sh: the caller's when set (non-empty), else the CPU count divided by
/// the `compute` pool's size (0 counts as 1), at least 2.
pub fn run_jobs(existing: Option<&str>, cpus: usize, compute: u32) -> String {
    if let Some(v) = existing.filter(|v| !v.is_empty()) {
        return v.to_string();
    }
    let share = cpus / (compute.max(1) as usize);
    share.max(2).to_string()
}

/// The CPU count, 1 when it can't be read.
pub fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A fixture tree:
    /// - scripts `a.sh` (sources `lib-x.sh` through `lib_path`), `b.sh`, `lib-x.sh`,
    ///   `lib-y.sh` (sourced by nothing), `c.sh` (mentions `lib-y.sh` only in a comment);
    /// - tests `test-a.sh` (`run_script a.sh`), `test-b.sh` (`$SCRIPTS/b`), `test-y.sh`
    ///   (`${SCRIPTS}/lib-y.sh`), `test-c.sh` (`run_script c.sh`), `test-fix.sh` (names
    ///   `fixtures/rel`), `test-wf.sh` (names `w.wf`), `test-other.sh` (names nothing).
    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        write(r, ".conductor/tests/lib.sh", "# lib\n");
        write(r, ".conductor/tests/run.sh", "# run\n");
        write(
            r,
            ".conductor/scripts/a.sh",
            "#!/usr/bin/env bash\nsource \"$(lib_path lib-x.sh)\"\necho a\n",
        );
        write(r, ".conductor/scripts/b.sh", "echo b\n");
        write(r, ".conductor/scripts/lib-x.sh", "x() { :; }\n");
        write(r, ".conductor/scripts/lib-y.sh", "y() { :; }\n");
        write(
            r,
            ".conductor/scripts/c.sh",
            "# source \"$(lib_path lib-y.sh)\" is not needed here\necho c\n",
        );
        write(r, ".conductor/workflows/w.wf", "workflow w {}\n");
        write(r, ".conductor/agents/z.md", "agent\n");
        write(r, ".conductor/tests/fixtures/rel/one.json", "{}\n");
        write(r, ".conductor/tests/test-a.sh", "run_script a.sh X=1\n");
        write(r, ".conductor/tests/test-b.sh", "bash \"$SCRIPTS/b\"\n");
        write(
            r,
            ".conductor/tests/test-y.sh",
            "source \"${SCRIPTS}/lib-y.sh\"\n",
        );
        write(r, ".conductor/tests/test-c.sh", "run_script c.sh\n");
        write(
            r,
            ".conductor/tests/test-fix.sh",
            "cp \"$TESTS_DIR/fixtures/rel\"/*.json .\n",
        );
        write(
            r,
            ".conductor/tests/test-wf.sh",
            "cat \"$WORKFLOWS/w.wf\"\n",
        );
        write(r, ".conductor/tests/test-other.sh", "true # fixtures/\n");
        dir
    }

    fn sel(dir: &tempfile::TempDir, changed: &[&str]) -> Selection {
        let changed: Vec<String> = changed.iter().map(|s| s.to_string()).collect();
        select(dir.path(), &changed, false)
    }

    fn files(s: &Selection) -> Vec<&str> {
        match s {
            Selection::Files { files, .. } => files.iter().map(String::as_str).collect(),
            Selection::All { reason } => panic!("expected files, got all: {reason}"),
        }
    }

    fn reason(s: &Selection) -> &str {
        match s {
            Selection::All { reason } => reason,
            Selection::Files { files, .. } => panic!("expected all, got {files:?}"),
        }
    }

    #[test]
    fn a_script_selects_the_tests_that_reference_it_with_or_without_its_ending() {
        let t = tree();
        assert_eq!(files(&sel(&t, &[".conductor/scripts/a.sh"])), ["test-a.sh"]);
        assert_eq!(files(&sel(&t, &[".conductor/scripts/b.sh"])), ["test-b.sh"]);
        assert_eq!(
            files(&sel(&t, &[".conductor/scripts/lib-y.sh"])),
            ["test-y.sh"]
        );
    }

    #[test]
    fn a_library_selects_the_tests_of_the_scripts_that_source_it() {
        let t = tree();
        assert_eq!(
            files(&sel(&t, &[".conductor/scripts/lib-x.sh"])),
            ["test-a.sh"]
        );
    }

    #[test]
    fn a_comment_is_not_a_source_line() {
        let t = tree();
        // c.sh mentions lib-y.sh only in a comment, so test-c.sh isn't selected.
        let s = sel(&t, &[".conductor/scripts/lib-y.sh"]);
        assert!(!files(&s).contains(&"test-c.sh"), "{s:?}");
    }

    #[test]
    fn a_test_file_selects_itself() {
        let t = tree();
        assert_eq!(
            files(&sel(&t, &[".conductor/tests/test-b.sh"])),
            ["test-b.sh"]
        );
    }

    #[test]
    fn a_fixture_selects_the_tests_that_name_it() {
        let t = tree();
        assert_eq!(
            files(&sel(&t, &[".conductor/tests/fixtures/rel/one.json"])),
            ["test-fix.sh"]
        );
    }

    #[test]
    fn a_workflow_selects_the_tests_that_name_it() {
        let t = tree();
        assert_eq!(
            files(&sel(&t, &[".conductor/workflows/w.wf"])),
            ["test-wf.sh"]
        );
    }

    #[test]
    fn the_result_line_names_the_changed_file_and_its_tests() {
        let t = tree();
        let s = sel(&t, &[".conductor/scripts/a.sh", ".conductor/scripts/b.sh"]);
        assert_eq!(
            s.describe(),
            "2 of 7 files: .conductor/scripts/a.sh → test-a.sh; .conductor/scripts/b.sh → test-b.sh"
        );
        assert_eq!(s.args(), ["test-a.sh", "test-b.sh"]);
    }

    #[test]
    fn a_file_outside_conductor_and_pipeline_is_ignored() {
        let t = tree();
        assert_eq!(
            files(&sel(
                &t,
                &["conductor-core/src/lib.rs", ".conductor/scripts/a.sh"]
            )),
            ["test-a.sh"]
        );
    }

    #[test]
    fn a_file_no_test_names_runs_every_file() {
        let t = tree();
        let s = sel(&t, &[".conductor/scripts/a.sh", ".conductor/agents/z.md"]);
        assert_eq!(reason(&s), ".conductor/agents/z.md maps to no test file");
        assert!(s.args().is_empty());
        assert_eq!(
            s.describe(),
            "all: .conductor/agents/z.md maps to no test file"
        );
    }

    #[test]
    fn lib_sh_run_sh_and_the_scan_itself_run_every_file() {
        let t = tree();
        for p in [
            ".conductor/tests/lib.sh",
            ".conductor/tests/run.sh",
            SCAN_SOURCE,
        ] {
            let s = sel(&t, &[".conductor/scripts/a.sh", p]);
            assert_eq!(reason(&s), format!("{p} changed"));
        }
    }

    #[test]
    fn an_unknown_diff_runs_every_file() {
        let t = tree();
        let s = select(t.path(), &[], true);
        assert_eq!(reason(&s), "the diff is unknown");
    }

    #[test]
    fn lib_gh_retry_in_the_real_tree_selects_few_files_including_every_one_that_names_it() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let s = select(
            &repo,
            &[".conductor/scripts/lib-gh-retry.sh".to_string()],
            false,
        );
        let chosen = files(&s);
        let tests = read_tests(&repo.join(TESTS_DIR)).unwrap();
        // Relative, not a fixed count: more scripts come to use the library as the tree grows.
        assert!(
            chosen.len() * 2 < tests.len(),
            "{} of {} files: {chosen:?}",
            chosen.len(),
            tests.len()
        );
        let naming: Vec<&String> = tests
            .iter()
            .filter(|(_, text)| text.contains("lib-gh-retry"))
            .map(|(name, _)| name)
            .collect();
        assert!(!naming.is_empty());
        for name in naming {
            assert!(
                chosen.contains(&name.as_str()),
                "{name} missing: {chosen:?}"
            );
        }
    }

    #[test]
    fn run_jobs_is_a_fair_share_of_cores_unless_set() {
        assert_eq!(run_jobs(None, 12, 2), "6");
        assert_eq!(run_jobs(None, 12, 1), "12");
        assert_eq!(run_jobs(None, 4, 4), "2");
        assert_eq!(run_jobs(None, 1, 2), "2");
        assert_eq!(run_jobs(None, 12, 0), "12");
        assert_eq!(run_jobs(Some(""), 12, 2), "6");
        assert_eq!(run_jobs(Some("3"), 12, 2), "3");
    }

    #[test]
    fn missing_scripts_dir_is_empty_but_unreadable_one_runs_everything() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("none");
        assert!(read_scripts(&missing).unwrap().is_empty());
        // A path that is a file, not a directory, can't be listed: an error, not "no scripts".
        let file = dir.path().join("f");
        std::fs::write(&file, "x").unwrap();
        assert!(read_scripts(&file).is_err());

        let t = tree();
        std::fs::remove_dir_all(t.path().join(SCRIPTS_DIR)).unwrap();
        std::fs::write(t.path().join(SCRIPTS_DIR), "not a dir").unwrap();
        let s = select(t.path(), &[".conductor/tests/test-a.sh".to_string()], false);
        assert!(
            matches!(&s, Selection::All { reason } if reason.contains("can't read")),
            "{s:?}"
        );
    }
}

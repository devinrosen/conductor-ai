//! What is known on this commit about the tests a PR lists as the proof of its criteria
//! (#4365): `conductor pipeline acceptance-checks --proof-tests`. check-proof.sh shows the
//! answers to the acceptance agent, which reads a test that passed instead of running it.
//!
//! Each test gets one [`ProofState`]. Existence is read from the files at HEAD, with the test
//! names of [`extract_tests`]. Whether a test ran is told as closely as its kind allows:
//!
//! | Kind | `passed` when |
//! |------|---------------|
//! | Rust | CI's list of passed tests has it, or its crate's nextest check passed and `cargo nextest list` with the plan's own filter selects it |
//! | Shell fixture (`.conductor/tests/test-*.sh`) | `pipeline script tests` passed and its selection includes the file; a case the file skips can't be seen |
//! | Swift, JS, `[[test_pattern]]`, any other file | never: a passing command doesn't say which tests it ran, so a passed test command gives `unclear` |
//!
//! Nothing here runs a test. `cargo nextest list` runs at most once per crate, and only for a
//! crate whose check passed and whose listed tests CI's list doesn't settle.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::acceptance::AcceptanceCheck;
use super::evidence::NEXTEST_PREFIX;
use super::gate::job_name;
use super::script_select::{self, Selection};
use super::test_list::TestId;
use super::Run;
use crate::pipeline::removed_tests::{compile_patterns, extract_tests, git_show, CompiledPattern};
use crate::pipeline::verify_plan::TEST_WHEN_CHECK_PREFIX;

/// The check that runs the shell fixture tests.
const SCRIPT_TESTS: &str = "pipeline script tests";
/// Where the shell fixture tests are.
const SCRIPT_TESTS_DIR: &str = ".conductor/tests/";

/// A listed test: its file, from the repo root, and its name in that file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ProofTest {
    pub file: String,
    pub name: String,
}

/// What is known about a listed test on this commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofState {
    /// HEAD has no such file, or the file has no such test.
    Missing,
    /// It ran and failed.
    Failed,
    /// It ran and passed.
    Passed,
    /// It exists, and no suite of this part ran it.
    NotRun,
    /// Nothing says whether a suite that ran included it.
    Unclear,
}

/// A listed test with its state and the reason for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProofTestState {
    pub file: String,
    pub name: String,
    pub state: ProofState,
    pub why: String,
}

type Answer = (ProofState, String);

/// The list in the file at `path`, a JSON array of `{file, name}`.
pub(super) fn load(path: &Path) -> Result<Vec<ProofTest>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// The state of each of `tests` after this part's `checks`. Leaves `run` marked cancelled when
/// a cancel signal ended a listing.
pub(super) fn evaluate(
    run: &mut Run<'_>,
    checks: &[AcceptanceCheck],
    tests: &[ProofTest],
) -> Vec<ProofTestState> {
    // A pattern that doesn't compile was refused when the config was read.
    let patterns = compile_patterns(&run.cfg.test_patterns).unwrap_or_default();
    let mut cache = Cache::default();
    let mut out = Vec::new();
    for t in tests {
        let (state, why) = answer(run, checks, &patterns, &mut cache, t);
        if run.cancelled {
            break;
        }
        out.push(ProofTestState {
            file: t.file.clone(),
            name: t.name.clone(),
            state,
            why,
        });
    }
    out
}

/// What `cargo nextest list` selects, by crate.
type Lists = BTreeMap<String, Result<BTreeSet<TestId>, String>>;

/// A file at HEAD and the test names found in it; `None` when HEAD has no such file.
type HeadFile = Result<Option<(String, Vec<(String, usize)>)>, String>;

/// What one `evaluate` reads once and reuses for every listed test.
#[derive(Default)]
struct Cache {
    lists: Lists,
    files: BTreeMap<String, HeadFile>,
    packages: BTreeMap<String, Option<String>>,
    selection: Option<Selection>,
}

fn answer(
    run: &mut Run<'_>,
    checks: &[AcceptanceCheck],
    patterns: &[CompiledPattern],
    cache: &mut Cache,
    t: &ProofTest,
) -> Answer {
    let missing = |why: &str| (ProofState::Missing, why.to_string());
    let file = t.file.strip_prefix("./").unwrap_or(&t.file);
    let name = t.name.trim();
    if name.is_empty() || !in_repo(file) {
        return missing("it names no test in a file of the repo");
    }
    let repo = run.opts.repo.clone();
    let script = script_test(file);
    let head = cache.files.entry(file.to_string()).or_insert_with(|| {
        git_show(&repo, "HEAD", file).map(|c| {
            c.map(|c| {
                let found = extract_tests(file, &c, patterns);
                (c, found)
            })
        })
    });
    let exists = match head {
        Ok(Some((content, found))) => match script {
            Some(_) => has_case(content, name),
            None => has_found(file, found, content, name),
        },
        Ok(None) => return missing("the commit has no such file"),
        Err(e) => return (ProofState::Unclear, format!("its file can't be read: {e}")),
    };
    if !exists {
        return missing("the file has no test of that name");
    }
    if let Some(base) = script {
        return script_answer(run, checks, cache, base, name);
    }
    if file.ends_with(".rs") {
        let krate = cache
            .packages
            .entry(file.to_string())
            .or_insert_with(|| package_of(&repo, file))
            .clone();
        if let Some(krate) = krate {
            if let Some(a) = rust_answer(run, checks, &mut cache.lists, &krate, name) {
                return a;
            }
        }
    }
    command_answer(checks, name)
}

/// Whether `file` is a path inside the repo, as git names it.
fn in_repo(file: &str) -> bool {
    !file.is_empty()
        && file
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
}

/// The base name of a shell fixture test, `None` for another file.
fn script_test(file: &str) -> Option<&str> {
    file.strip_prefix(SCRIPT_TESTS_DIR)
        .filter(|b| b.starts_with("test-") && b.ends_with(".sh") && !b.contains('/'))
}

/// Whether a `case_begin` line of a shell fixture test holds `name`, as written in the file or
/// with the escapes of a double-quoted string undone.
fn has_case(content: &str, name: &str) -> bool {
    content
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("case_begin "))
        .filter_map(|rest| quoted(rest.trim_start()))
        .any(|(raw, text)| raw == name || text == name)
}

/// The quoted string `s` starts with: as written, and with its escapes undone.
fn quoted(s: &str) -> Option<(String, String)> {
    let mut chars = s.chars();
    let quote = chars.next().filter(|c| matches!(c, '"' | '\''))?;
    let (mut raw, mut text) = (String::new(), String::new());
    while let Some(c) = chars.next() {
        if c == quote {
            return Some((raw, text));
        }
        raw.push(c);
        if c == '\\' && quote == '"' {
            let next = chars.next()?;
            raw.push(next);
            if !matches!(next, '"' | '\\' | '$' | '`') {
                text.push(c);
            }
            text.push(next);
        } else {
            text.push(c);
        }
    }
    None
}

/// Whether `content` has the test `name`: one of the names [`extract_tests`] finds, or, in a
/// file it finds none in, the name anywhere in the text.
#[cfg(test)]
fn has_test(file: &str, content: &str, name: &str, patterns: &[CompiledPattern]) -> bool {
    has_found(file, &extract_tests(file, content, patterns), content, name)
}

/// [`has_test`], with the names [`extract_tests`] found in `content`.
fn has_found(file: &str, found: &[(String, usize)], content: &str, name: &str) -> bool {
    let is = |wanted: &str| found.iter().any(|(n, _)| n == wanted);
    let bare = strip_parens(name);
    if is(name) || is(bare) {
        return true;
    }
    if file.ends_with(".rs") {
        return is(fn_name(bare));
    }
    if file.ends_with(".swift") {
        // `CardTests/testHeight` and `CardTests.testHeight` name `testHeight`.
        return is(bare.rsplit(['/', '.']).next().unwrap_or(bare));
    }
    found.is_empty() && content.contains(name)
}

/// The function of a Rust test name: its last segment, without rstest's `case_…`.
fn fn_name(name: &str) -> &str {
    let mut segs = name.rsplit("::");
    let last = segs.next().unwrap_or(name);
    match segs.next() {
        Some(f) if last.starts_with("case_") => f,
        _ => last,
    }
}

/// The package of the nearest `Cargo.toml` with one above `file`, at HEAD.
fn package_of(repo: &Path, file: &str) -> Option<String> {
    let mut dir = file;
    loop {
        dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
        let manifest = if dir.is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{dir}/Cargo.toml")
        };
        if let Ok(Some(text)) = git_show(repo, "HEAD", &manifest) {
            let name = text.parse::<toml::Table>().ok().and_then(|t| {
                let name = t.get("package")?.get("name")?.as_str()?;
                Some(name.to_string())
            });
            if name.is_some() {
                return name;
            }
        }
        if dir.is_empty() {
            return None;
        }
    }
}

/// The tests of `set` that `name` means in `krate`'s binaries: the test itself, one whose path
/// ends in it, or its rstest cases.
fn matching<'a>(set: &'a BTreeSet<TestId>, krate: &str, name: &str) -> Vec<&'a TestId> {
    let in_crate = |binary: &str| {
        binary
            .strip_prefix(krate)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    };
    set.iter()
        .filter(|t| in_crate(&t.binary) && names_rust_test(&t.name, name))
        .collect()
}

/// `name` without a trailing `()`.
fn strip_parens(name: &str) -> &str {
    name.strip_suffix("()").unwrap_or(name)
}

/// Whether `text` ends in `name` at a boundary: all of it, or after a character `sep` accepts
/// as the end of what comes before.
fn ends_at_boundary(text: &str, name: &str, sep: impl Fn(&str) -> bool) -> bool {
    text.strip_suffix(name)
        .is_some_and(|rest| rest.is_empty() || sep(rest))
}

fn names_rust_test(test: &str, name: &str) -> bool {
    let is = |test: &str| ends_at_boundary(test, name, |rest| rest.ends_with("::"));
    is(test)
        || test
            .rsplit_once("::")
            .is_some_and(|(f, last)| last.starts_with("case_") && is(f))
}

/// The answer for a Rust test, `None` when no nextest check can tell (command mode).
fn rust_answer(
    run: &mut Run<'_>,
    checks: &[AcceptanceCheck],
    lists: &mut Lists,
    krate: &str,
    name: &str,
) -> Option<Answer> {
    if let Some(Ok(ci)) = run.gate.as_ref().map(|g| g.evidence.ci_tests()) {
        let job = job_name(&ci.job);
        if !matching(&ci.failed, krate, name).is_empty() {
            return Some((
                ProofState::Failed,
                format!("{job} failed it on this commit"),
            ));
        }
        if !matching(&ci.passed, krate, name).is_empty() {
            return Some((
                ProofState::Passed,
                format!("{job} passed it on this commit"),
            ));
        }
    }
    if run.cfg.commands.is_some() {
        return None;
    }
    let check_name = format!("{NEXTEST_PREFIX}{krate}");
    let check = checks.iter().find(|c| c.name == check_name);
    let names_it = |entry: &str| {
        let test = entry.split_once(' ').map_or(entry, |(_, n)| n);
        // `… (timed out)`
        let test = test.split(" (").next().unwrap_or(test);
        names_rust_test(test, name)
    };
    if let Some(a) = check_verdict(
        check,
        &check_name,
        &format!("the tests of `{krate}` didn't run"),
        names_it,
    ) {
        return Some(a);
    }
    let list = match lists.entry(krate.to_string()) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(e) => {
            let filter = run.plan.filter_for(krate).map(str::to_string);
            run.begin(&format!("list the tests of {krate}"));
            e.insert(run.list_tests(krate, filter.as_deref()))
        }
    };
    Some(match list {
        Ok(l) if matching(l, krate, name).is_empty() => (
            ProofState::NotRun,
            format!("`{check_name}` leaves it out: it is ignored, or its filter doesn't match it"),
        ),
        Ok(_) => (
            ProofState::Passed,
            format!("`{check_name}` passed on this commit, and runs it"),
        ),
        Err(e) => (
            ProofState::Unclear,
            format!("`{check_name}` passed, but its tests can't be listed: {e}"),
        ),
    })
}

/// The answer a check settles on its own, `None` when it passed: `Failed` when it names the
/// test (`names_it` on each entry), `Unclear` when it failed without naming it, and `NotRun`
/// (`not_run`) when it isn't there or didn't pass.
fn check_verdict(
    check: Option<&AcceptanceCheck>,
    label: &str,
    not_run: &str,
    names_it: impl Fn(&str) -> bool,
) -> Option<Answer> {
    if check.is_some_and(|c| c.tests.iter().any(|t| names_it(t))) {
        return Some((ProofState::Failed, format!("`{label}` failed on it")));
    }
    match check.map(|c| c.status.as_str()) {
        Some("pass") => None,
        Some("fail") => Some((
            ProofState::Unclear,
            format!("`{label}` failed, and doesn't name it"),
        )),
        _ => Some((ProofState::NotRun, not_run.to_string())),
    }
}

fn script_answer(
    run: &Run<'_>,
    checks: &[AcceptanceCheck],
    cache: &mut Cache,
    base: &str,
    name: &str,
) -> Answer {
    let check = checks.iter().find(|c| c.name == SCRIPT_TESTS);
    if let Some(a) = check_verdict(
        check,
        SCRIPT_TESTS,
        &format!("`{SCRIPT_TESTS}` didn't run"),
        |t| t == name,
    ) {
        return a;
    }
    let selected = cache.selection.get_or_insert_with(|| {
        script_select::select(&run.opts.repo, &run.plan.changed, run.plan.unknown_diff)
    });
    match selected {
        Selection::Files { files, .. } if !files.iter().any(|f| f == base) => (
            ProofState::NotRun,
            format!("`{SCRIPT_TESTS}` left its file out: the change doesn't affect it"),
        ),
        _ => (
            ProofState::Passed,
            format!("`{SCRIPT_TESTS}` passed on this commit, and runs its file"),
        ),
    }
}

/// The answer for a test only a configured command can have run.
fn command_answer(checks: &[AcceptanceCheck], name: &str) -> Answer {
    let bare = strip_parens(name);
    if let Some(c) = checks
        .iter()
        .find(|c| c.tests.iter().any(|t| names_test(t, bare)))
    {
        return (ProofState::Failed, format!("`{}` failed on it", c.name));
    }
    let passed: Vec<String> = checks
        .iter()
        .filter(|c| c.status == "pass" && runs_tests(&c.name))
        .map(|c| format!("`{}`", c.name))
        .collect();
    if passed.is_empty() {
        return (
            ProofState::NotRun,
            "no test command that could include it passed".to_string(),
        );
    }
    (
        ProofState::Unclear,
        format!(
            "{} passed, which doesn't say whether it ran this test",
            passed.join(", ")
        ),
    )
}

/// Whether check `name` is a `test` or `device` command or a `[[test_when]]` entry.
fn runs_tests(name: &str) -> bool {
    ["test: ", "device: ", TEST_WHEN_CHECK_PREFIX]
        .iter()
        .any(|p| name.starts_with(p))
}

/// Whether a failing test, as a reader prints it (`AppTests.CardTests testHeight`,
/// `Test height()`, `card.test.ts › renders`), is the test `name`.
fn names_test(entry: &str, name: &str) -> bool {
    ends_at_boundary(strip_parens(entry), name, |rest| {
        rest.ends_with([' ', '.', '/', ':', '"'])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::verify_run::test_list::parse_lines;

    fn check(name: &str, status: &str, tests: &[&str]) -> AcceptanceCheck {
        AcceptanceCheck {
            name: name.to_string(),
            stage: "test".to_string(),
            status: status.to_string(),
            summary: String::new(),
            reason: String::new(),
            commit: String::new(),
            source: String::new(),
            step: String::new(),
            run_id: String::new(),
            job: String::new(),
            url: String::new(),
            tests: tests.iter().map(|t| t.to_string()).collect(),
            detail: String::new(),
            seconds: 0,
        }
    }

    #[test]
    fn a_check_settles_a_test_it_names_fails_or_didnt_run() {
        let verdict =
            |c: Option<&AcceptanceCheck>| check_verdict(c, "chk", "chk didn't run", |t| t == "x");
        let named = check("chk", "fail", &["x"]);
        assert_eq!(
            verdict(Some(&named)),
            Some((ProofState::Failed, "`chk` failed on it".to_string()))
        );
        let unnamed = check("chk", "fail", &["y"]);
        assert_eq!(
            verdict(Some(&unnamed)).map(|a| a.0),
            Some(ProofState::Unclear)
        );
        let skipped = check("chk", "skip", &[]);
        assert_eq!(
            verdict(Some(&skipped)),
            Some((ProofState::NotRun, "chk didn't run".to_string()))
        );
        assert_eq!(verdict(None).map(|a| a.0), Some(ProofState::NotRun));
        assert_eq!(verdict(Some(&check("chk", "pass", &[]))), None);
    }

    #[test]
    fn a_name_matches_only_at_a_boundary() {
        assert!(ends_at_boundary("a::b", "b", |r| r.ends_with("::")));
        assert!(ends_at_boundary("b", "b", |r| r.ends_with("::")));
        assert!(!ends_at_boundary("a::xb", "b", |r| r.ends_with("::")));
        assert_eq!(strip_parens("t()"), "t");
        assert_eq!(strip_parens("t"), "t");
    }

    #[test]
    fn a_shell_case_is_found_by_its_literal_name() {
        let text = "case_begin \"a \\\"quoted\\\" name (#1)\"\n  case_begin 'plain' # note\n\
                    case_begin \"$x: many\"\n# case_begin_not \"other\"\n";
        assert!(has_case(text, "a \"quoted\" name (#1)"));
        assert!(has_case(text, "a \\\"quoted\\\" name (#1)"));
        assert!(has_case(text, "plain"));
        assert!(has_case(text, "$x: many"));
        for absent in ["a", "other", "one: many", "plain' # note"] {
            assert!(!has_case(text, absent), "{absent}");
        }
    }

    #[test]
    fn a_rust_test_is_found_by_its_function() {
        let text = "mod tests {\n    #[test]\n    fn holds() {}\n    fn helper() {}\n}\n";
        let has = |name: &str| has_test("core/src/a.rs", text, name, &[]);
        assert!(has("a::tests::holds"));
        assert!(has("holds"));
        assert!(has("a::tests::holds::case_2_empty"));
        assert!(!has("a::tests::helper"));
        assert!(!has("old"));
    }

    #[test]
    fn a_swift_test_is_found_with_or_without_its_class() {
        let text = "func testHeight() {}\n@Test func width() {}\n";
        let has = |name: &str| has_test("ios/CardTests.swift", text, name, &[]);
        for name in [
            "testHeight",
            "testHeight()",
            "CardTests/testHeight",
            "width",
        ] {
            assert!(has(name), "{name}");
        }
        assert!(!has("testDepth"));
    }

    #[test]
    fn a_file_of_an_unknown_kind_holds_the_name_somewhere() {
        assert!(has_test(
            "t/card.py",
            "def test_card():\n",
            "test_card",
            &[]
        ));
        assert!(!has_test("t/card.py", "def test_card():\n", "test_x", &[]));
    }

    #[test]
    fn a_rust_name_matches_in_its_own_crate_only() {
        let set = parse_lines(
            "core a::tests::holds\ncore b::tests::upholds\ncore::cli holds\n\
             core-x a::tests::holds\ncore c::sizes::case_1\ncore c::sizes::case_2_big",
        )
        .unwrap();
        let names = |name: &str| -> Vec<String> {
            matching(&set, "core", name)
                .iter()
                .map(|t| t.to_string())
                .collect()
        };
        assert_eq!(names("a::tests::holds"), ["core a::tests::holds"]);
        assert_eq!(names("holds"), ["core a::tests::holds", "core::cli holds"]);
        assert_eq!(
            names("c::sizes"),
            ["core c::sizes::case_1", "core c::sizes::case_2_big"]
        );
        assert_eq!(names("c::sizes::case_1"), ["core c::sizes::case_1"]);
        assert!(names("tests::old").is_empty());
    }

    #[test]
    fn a_passing_command_never_says_a_test_passed() {
        let state = |checks: &[AcceptanceCheck]| command_answer(checks, "testHeight()").0;
        let ran = check("test_when: xcodebuild test", "pass", &[]);
        assert_eq!(state(&[ran]), ProofState::Unclear);
        let lint = check("lint: swiftlint", "pass", &[]);
        assert_eq!(state(&[lint]), ProofState::NotRun);
        let left = check("device: xcodebuild test", "not_run", &[]);
        assert_eq!(state(&[left]), ProofState::NotRun);
        for entry in ["AppTests.CardTests testHeight", "Test testHeight()"] {
            let failed = check("device: xcodebuild test", "fail", &[entry]);
            assert_eq!(state(&[failed]), ProofState::Failed, "{entry}");
        }
        let other = check("device: xcodebuild test", "fail", &["A.B testMyHeight"]);
        assert_eq!(state(&[other]), ProofState::NotRun);
    }

    #[test]
    fn a_path_outside_the_repo_names_no_file() {
        assert!(in_repo("a/b.rs"));
        for bad in ["", "/etc/passwd", "../a.rs", "a/../../b.rs", "a//b.rs"] {
            assert!(!in_repo(bad), "{bad}");
        }
    }
}

//! The removed and flipped tests a person accepted, and whether each acceptance still holds
//! (#4312), behind `conductor pipeline accepted-tests`.
//!
//! An acceptance is recorded per test ([`AcceptedTest`]) in the output of the script step that
//! posts it, and read back from conductor's database by `workflow::review_acceptance`. Nothing
//! here reads a comment or a review as a record. The tests always come from
//! [`super::removed_tests`] at the accepted commit, never from a finding's text:
//!
//! - **A gate** covers the listed tests that the sign-off findings it showed are about
//!   ([`TestHistory::gate_covers`]).
//! - **A person's reply** that answers a sign-off finding covers every test of that file listed
//!   at the last review's commit ([`TestHistory::replies_cover`]).
//!
//! An acceptance holds at a commit when the same test (file, name, kind and new name) is listed
//! there, no more often than was accepted, and git history shows that it was never restored and
//! removed again since ([`TestHistory::state_at`]). Any git error means "not accepted", with a
//! warning: the test is asked about again.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;

use serde::{Deserialize, Serialize};

use super::removed_tests::{
    base_patterns, is_candidate, list_tests, CompiledPattern, RemovedTestsReport,
};
use super::review_state::SignOffReplies;
use super::verify_plan::git;
use crate::usage::parse_time;

/// The most commits checked for one acceptance; past it the test is asked about again.
const MAX_COMMITS: usize = 200;

/// What happened to a test that needs a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestChange {
    Removed,
    Flipped,
}

/// How a person accepted a test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptedVia {
    /// iterate-pr's review stop.
    ReviewStop,
    /// iterate-pr's gate after a triage pushback.
    Pushback,
    /// The merge gate. Nothing records it yet (#4301).
    MergeGate,
    /// A reply on the PR.
    Reply,
}

impl AcceptedVia {
    pub fn label(self) -> &'static str {
        match self {
            AcceptedVia::ReviewStop => "review stop",
            AcceptedVia::Pushback => "pushback gate",
            AcceptedVia::MergeGate => "merge gate",
            AcceptedVia::Reply => "reply",
        }
    }
}

/// A person's acceptance of one removed or flipped test: the record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedTest {
    pub file: String,
    /// The test's name in the base.
    pub name: String,
    pub kind: TestChange,
    /// The new name of a flipped test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_name: Option<String>,
    /// How many identical entries were accepted (a file can have two tests of one name).
    pub count: usize,
    pub accepted_by: String,
    pub accepted_at: String,
    pub via: AcceptedVia,
    /// The commit the list was made at, the full SHA.
    pub commit: String,
    /// The reply, for [`AcceptedVia::Reply`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl AcceptedTest {
    fn key(&self) -> TestKey {
        (
            self.file.clone(),
            self.name.clone(),
            self.kind,
            self.new_name.clone(),
        )
    }
}

/// An acceptance that holds, with the lines the test is listed at now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldAcceptance {
    #[serde(flatten)]
    pub test: AcceptedTest,
    pub lines: Vec<usize>,
}

/// One removed or flipped test of a [`RemovedTestsReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedTest {
    pub file: String,
    pub name: String,
    pub kind: TestChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_name: Option<String>,
    /// The line in the base for a removed test, at the head for a flipped one.
    pub line: usize,
}

type TestKey = (String, String, TestChange, Option<String>);

impl ListedTest {
    fn key(&self) -> TestKey {
        (
            self.file.clone(),
            self.name.clone(),
            self.kind,
            self.new_name.clone(),
        )
    }
}

/// The removed and flipped tests of a report, removed ones first.
pub fn listed_tests(report: &RemovedTestsReport) -> Vec<ListedTest> {
    let removed = report.removed.iter().map(|t| ListedTest {
        file: t.file.clone(),
        name: t.name.clone(),
        kind: TestChange::Removed,
        new_name: None,
        line: t.line,
    });
    let flipped = report.flipped.iter().map(|t| ListedTest {
        file: t.file.clone(),
        name: t.old_name.clone(),
        kind: TestChange::Flipped,
        new_name: Some(t.new_name.clone()),
        line: t.line,
    });
    removed.chain(flipped).collect()
}

/// A sign-off finding, as far as it says which test it is about.
#[derive(Debug, Clone, Copy)]
pub struct AboutTest<'a> {
    pub file: &'a str,
    pub line: i64,
    pub message: &'a str,
}

impl AboutTest<'_> {
    fn at_line(&self, t: &ListedTest) -> bool {
        self.line > 0 && usize::try_from(self.line).is_ok_and(|l| l == t.line)
    }

    fn named(&self, tests: &[ListedTest]) -> Vec<usize> {
        named_tests(self.message, tests)
            .into_iter()
            .filter(|&i| tests[i].file == self.file)
            .collect()
    }

    /// The indices of the tests a finding of this round is about: those at its line and those
    /// its message names.
    pub fn at_line_or_named(&self, tests: &[ListedTest]) -> Vec<usize> {
        let named = self.named(tests);
        (0..tests.len())
            .filter(|i| {
                named.contains(i) || (tests[*i].file == self.file && self.at_line(&tests[*i]))
            })
            .collect()
    }

    /// The indices of the tests its message names, else those at its line: for a finding whose
    /// line may be from an earlier round, when another test can be there now.
    pub fn named_else_at_line(&self, tests: &[ListedTest]) -> Vec<usize> {
        let named = self.named(tests);
        if !named.is_empty() {
            return named;
        }
        (0..tests.len())
            .filter(|&i| tests[i].file == self.file && self.at_line(&tests[i]))
            .collect()
    }
}

/// The indices of the tests whose old or new name is in `message` as a whole token. The longest
/// name wins where one contains another (`allows access` in `allows access for admins`), and a
/// name that is one ordinary word (`works`) counts only in quotes.
fn named_tests(message: &str, tests: &[ListedTest]) -> Vec<usize> {
    let mut names: Vec<&str> = tests
        .iter()
        .flat_map(|t| std::iter::once(t.name.as_str()).chain(t.new_name.as_deref()))
        .filter(|n| !n.is_empty())
        .collect();
    names.sort_by_key(|n| (Reverse(n.len()), *n));
    names.dedup();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let quote = |c: char| matches!(c, '`' | '\'' | '"' | '“' | '”' | '‘' | '’');
    let mut claimed: Vec<Range<usize>> = Vec::new();
    let mut found: Vec<&str> = Vec::new();
    for name in names {
        let plain = name.chars().all(|c| c.is_ascii_lowercase());
        for (start, _) in message.match_indices(name) {
            let end = start + name.len();
            let before = message[..start].chars().next_back();
            let after = message[end..].chars().next();
            let whole = !before.is_some_and(word) && !after.is_some_and(word);
            let quoted = before.is_some_and(quote) && after.is_some_and(quote);
            let free = claimed.iter().all(|r| end <= r.start || start >= r.end);
            if whole && free && (quoted || !plain) {
                claimed.push(start..end);
                found.push(name);
            }
        }
    }
    (0..tests.len())
        .filter(|&i| {
            found.contains(&tests[i].name.as_str())
                || tests[i]
                    .new_name
                    .as_deref()
                    .is_some_and(|n| found.contains(&n))
        })
        .collect()
}

/// Who accepted tests, when and how.
#[derive(Debug, Clone, Copy)]
pub struct AcceptedBy<'a> {
    pub who: &'a str,
    pub at: &'a str,
    pub via: AcceptedVia,
    pub url: Option<&'a str>,
}

/// One record per distinct test, in list order.
fn records<'a>(
    tests: impl Iterator<Item = &'a ListedTest>,
    commit: &str,
    by: &AcceptedBy,
) -> Vec<AcceptedTest> {
    let mut out: Vec<AcceptedTest> = Vec::new();
    for t in tests {
        match out.iter_mut().find(|a| a.key() == t.key()) {
            Some(a) => a.count += 1,
            None => out.push(AcceptedTest {
                file: t.file.clone(),
                name: t.name.clone(),
                kind: t.kind,
                new_name: t.new_name.clone(),
                count: 1,
                accepted_by: by.who.to_string(),
                accepted_at: by.at.to_string(),
                via: by.via,
                commit: commit.to_string(),
                url: by.url.map(str::to_string),
            }),
        }
    }
    out
}

/// The removed and flipped tests at a commit, split by whether an acceptance holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AcceptedState {
    pub head: String,
    pub accepted_tests: Vec<HeldAcceptance>,
    /// The tests that still need a decision.
    pub open_tests: Vec<ListedTest>,
    /// The PR body's `## Removed or changed tests` section, with who accepted each test.
    pub section: String,
    /// Why an acceptance could not be checked; its test is in `open_tests`.
    pub warnings: Vec<String>,
}

/// The commits to check for one acceptance, oldest first.
struct Walk {
    /// The accepted commit is an ancestor of the head, so the list starts from what it held.
    from_accepted: bool,
    commits: Vec<String>,
}

type Cached<T> = RefCell<HashMap<String, Result<Rc<T>, String>>>;

/// The removed-tests lists of a PR's commits against `base`, each made once.
pub struct TestHistory<'a> {
    repo: &'a Path,
    base: &'a str,
    patterns: Vec<CompiledPattern>,
    config_error: String,
    reports: Cached<RemovedTestsReport>,
}

impl<'a> TestHistory<'a> {
    /// `patterns_from` as in [`super::removed_tests::removed_tests`].
    pub fn new(repo: &'a Path, base: &'a str, patterns_from: Option<&str>) -> Self {
        let (patterns, config_error) = base_patterns(repo, patterns_from);
        Self {
            repo,
            base,
            patterns,
            config_error,
            reports: RefCell::default(),
        }
    }

    fn report(&self, commit: &str) -> Result<Rc<RemovedTestsReport>, String> {
        if let Some(hit) = self.reports.borrow().get(commit) {
            return hit.clone();
        }
        let made = list_tests(self.repo, self.base, commit, &self.patterns).map(|mut r| {
            r.config_error.clone_from(&self.config_error);
            Rc::new(r)
        });
        self.reports
            .borrow_mut()
            .insert(commit.to_string(), made.clone());
        made
    }

    /// The tests a gate's approval accepts: those listed at `commit` that a sign-off finding it
    /// showed is about. A listed test it didn't show isn't accepted.
    pub fn gate_covers(
        &self,
        commit: &str,
        shown: &[AboutTest],
        by: &AcceptedBy,
    ) -> Result<Vec<AcceptedTest>, String> {
        if shown.is_empty() {
            return Ok(Vec::new());
        }
        check_sha(commit)?;
        let listed = listed_tests(&*self.report(commit)?);
        let mut covered = vec![false; listed.len()];
        for finding in shown {
            for i in finding.named_else_at_line(&listed) {
                covered[i] = true;
            }
        }
        let tests = listed.iter().zip(covered).filter(|(_, c)| *c);
        Ok(records(tests.map(|(t, _)| t), commit, by))
    }

    /// The tests a round's replies accept: every test of an answered file listed at the last
    /// review's commit, which is what the person had in front of them.
    pub fn replies_cover(&self, answers: &SignOffReplies) -> Result<Vec<AcceptedTest>, String> {
        if answers.replies.is_empty() {
            return Ok(Vec::new());
        }
        if answers.commit.is_empty() {
            return Err("the replies don't say which commit was reviewed".to_string());
        }
        check_sha(&answers.commit)?;
        let listed = listed_tests(&*self.report(&answers.commit)?);
        let mut out = Vec::new();
        for reply in &answers.replies {
            let by = AcceptedBy {
                who: &reply.author,
                at: &reply.at,
                via: AcceptedVia::Reply,
                url: (!reply.url.is_empty()).then_some(reply.url.as_str()),
            };
            out.extend(records(
                listed.iter().filter(|t| t.file == reply.file),
                &answers.commit,
                &by,
            ));
        }
        Ok(out)
    }

    /// Which of the tests listed at `head` are accepted by `records`. `Err` when git can't list
    /// the tests at all.
    pub fn state_at(&self, head: &str, records: &[AcceptedTest]) -> Result<AcceptedState, String> {
        let head = git(
            self.repo,
            &["rev-parse", "--verify", &format!("{head}^{{commit}}")],
        )?
        .trim()
        .to_string();
        let report = self.report(&head)?;
        let listed = listed_tests(&report);
        let mut by_key: BTreeMap<TestKey, Vec<usize>> = BTreeMap::new();
        for t in &listed {
            by_key.entry(t.key()).or_default().push(t.line);
        }
        let walks: Cached<Walk> = RefCell::default();
        let mut state = AcceptedState {
            head: head.clone(),
            ..AcceptedState::default()
        };
        for (key, lines) in &by_key {
            // If more are gone now than were accepted, none is covered.
            let mut found: Vec<&AcceptedTest> = records
                .iter()
                .filter(|r| r.key() == *key && r.count >= lines.len())
                .collect();
            found.sort_by_key(|r| Reverse(parse_time(&r.accepted_at)));
            for record in found {
                match self.holds(record, key, &head, lines.len(), &walks) {
                    Ok(true) => {
                        state.accepted_tests.push(HeldAcceptance {
                            test: record.clone(),
                            lines: lines.clone(),
                        });
                        break;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        let warning = format!(
                            "an acceptance at {} can't be checked: {e}",
                            short(&record.commit)
                        );
                        if !state.warnings.contains(&warning) {
                            state.warnings.push(warning);
                        }
                    }
                }
            }
        }
        state.open_tests = listed
            .into_iter()
            .filter(|t| !state.accepted_tests.iter().any(|a| a.test.key() == t.key()))
            .collect();
        state.section = report.section_with(&state.accepted_tests);
        Ok(state)
    }

    /// Whether the test stayed removed or flipped from the accepted commit to `head`.
    fn holds(
        &self,
        record: &AcceptedTest,
        key: &TestKey,
        head: &str,
        at_head: usize,
        walks: &Cached<Walk>,
    ) -> Result<bool, String> {
        let cached = walks.borrow().get(&record.commit).cloned();
        let walk = match cached {
            Some(walk) => walk,
            None => {
                let walk = self.walk(&record.commit, head).map(Rc::new);
                walks
                    .borrow_mut()
                    .insert(record.commit.clone(), walk.clone());
                walk
            }
        }?;
        let mut last = if walk.from_accepted { record.count } else { 0 };
        let mut fell = false;
        let mut stays = |n: usize| {
            let ok = n <= record.count && !(fell && n > last);
            fell |= n < last;
            last = n;
            ok
        };
        for commit in &walk.commits {
            let report = self.report(commit)?;
            let n = listed_tests(&report)
                .iter()
                .filter(|t| t.key() == *key)
                .count();
            if !stays(n) {
                return Ok(false);
            }
        }
        Ok(stays(at_head))
    }

    /// The first-parent commits to check: those after the accepted commit, or, when it isn't an
    /// ancestor of the head (a rebase or force-push), the PR's own from the merge base. Only
    /// commits that touch a file that can hold tests can change the list.
    fn walk(&self, accepted: &str, head: &str) -> Result<Walk, String> {
        check_sha(accepted)?;
        let from_accepted = is_ancestor(self.repo, accepted, head)?;
        let from = if from_accepted {
            accepted.to_string()
        } else {
            git(self.repo, &["merge-base", self.base, head])?
                .trim()
                .to_string()
        };
        let log = git(
            self.repo,
            &[
                "-c",
                "core.quotePath=false",
                "log",
                "--first-parent",
                "-m",
                "--name-only",
                "--no-renames",
                "--no-show-signature",
                "--reverse",
                "--format=%x01%H",
                &format!("{from}..{head}"),
            ],
        )?;
        let commits: Vec<String> = log
            .split('\u{1}')
            .filter_map(|entry| {
                let mut lines = entry.lines();
                let sha = lines.next().filter(|s| !s.is_empty())?;
                // Git quotes a path with unusual characters: check that commit too.
                lines
                    .any(|p| p.starts_with('"') || is_candidate(p, &self.patterns))
                    .then(|| sha.to_string())
            })
            .collect();
        if commits.len() > MAX_COMMITS {
            return Err(format!(
                "{} commits since then touch files that can hold tests (at most {MAX_COMMITS} are checked)",
                commits.len()
            ));
        }
        Ok(Walk {
            from_accepted,
            commits,
        })
    }
}

/// A full commit SHA, so a recorded value is never read as an option or another revision.
fn check_sha(commit: &str) -> Result<(), String> {
    if commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("`{commit}` is not a full commit SHA"))
    }
}

/// `git merge-base --is-ancestor`, whose exit status 1 means no.
fn is_ancestor(repo: &Path, commit: &str, of: &str) -> Result<bool, String> {
    let out = Command::new("git")
        .args(["merge-base", "--is-ancestor", commit, of])
        .current_dir(repo)
        .output()
        .map_err(|e| format!("could not run git merge-base: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git merge-base --is-ancestor {commit} {of} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// The first seven characters of a SHA.
pub fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

#[cfg(test)]
mod tests;

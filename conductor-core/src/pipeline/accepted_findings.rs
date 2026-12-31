//! Which of the review findings a person accepted still hold at a later commit (#4520).
//!
//! `workflow::review_acceptance` reads the records from the gates' own rows in conductor's
//! database ([`FindingAcceptance`]). This compares the files at the accepted commit with those at
//! the head: their content, not their history, so a change that was reverted ends nothing.
//!
//! - **Held:** the finding's file is the same, and so is every file its text names.
//! - **Ended:** one of them changed.
//! - **Neither:** the finding has no file, or one that isn't in the accepted commit. It holds for
//!   that commit only.
//!
//! A commit git can't compare, as after a force-push, holds nothing: the finding is asked about
//! again, with a warning. A removed or flipped test has its own rule, [`super::accepted_tests`].

use std::path::Path;

use super::accepted_tests::{check_sha, short};
use super::review_state::{names_file, strip_carry};
use super::verify_plan::git;
use crate::workflow::review_acceptance::{AcceptedFinding, FindingAcceptance};

/// An acceptance that no longer holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedFinding {
    pub acceptance: FindingAcceptance,
    /// Its own file and those its text names, as far as they changed since; never empty.
    pub changed_files: Vec<String>,
}

/// The acceptances of a PR at a commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindingsState {
    pub held: Vec<FindingAcceptance>,
    pub ended: Vec<EndedFinding>,
    /// Why an acceptance could not be checked; it is in neither list.
    pub warnings: Vec<String>,
}

/// Whether two findings are the same one, whichever round they are from: a finding carried over
/// from an earlier review says so at the start of its message.
pub fn same_finding(a: &AcceptedFinding, b: &AcceptedFinding) -> bool {
    a.reviewer == b.reviewer
        && a.file == b.file
        && a.line == b.line
        && a.severity == b.severity
        && strip_carry(&a.message).trim() == strip_carry(&b.message).trim()
}

/// Which of `records` hold at `head`.
pub fn state_at(repo: &Path, head: &str, records: &[FindingAcceptance]) -> FindingsState {
    let mut state = FindingsState::default();
    let mut commits: Vec<&str> = Vec::new();
    for record in records {
        if !commits.contains(&record.commit.as_str()) {
            commits.push(&record.commit);
        }
    }
    for commit in commits {
        let checked = changed_since(repo, commit, head).and_then(|changed| {
            records
                .iter()
                .filter(|r| r.commit == commit && !r.finding.file.is_empty())
                .map(|r| {
                    let exists = in_commit(repo, commit, &r.finding.file)?;
                    Ok((r, exists, about(&r.finding, &changed)))
                })
                .collect::<Result<Vec<_>, String>>()
        });
        match checked {
            Ok(checked) => {
                for (record, exists, changed_files) in checked {
                    if !exists {
                        continue;
                    }
                    let acceptance = record.clone();
                    if changed_files.is_empty() {
                        state.held.push(acceptance);
                    } else {
                        state.ended.push(EndedFinding {
                            acceptance,
                            changed_files,
                        });
                    }
                }
            }
            Err(e) => state.warnings.push(format!(
                "the findings accepted at {} can't be checked, so they are asked about again: {e}",
                short(commit)
            )),
        }
    }
    state
}

/// Those of the `changed` files that `finding` is about: its own and those its text names.
fn about(finding: &AcceptedFinding, changed: &[String]) -> Vec<String> {
    changed
        .iter()
        .filter(|file| **file == finding.file || names_file("", &finding.message, file))
        .cloned()
        .collect()
}

/// The files that differ between the two commits.
fn changed_since(repo: &Path, commit: &str, head: &str) -> Result<Vec<String>, String> {
    check_sha(commit)?;
    let args = [
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        commit,
        head,
        "--",
    ];
    let out = git(repo, &args)?;
    let files = out.split('\0').filter(|file| !file.is_empty());
    Ok(files.map(str::to_string).collect())
}

/// Whether `file` is a file of the commit.
fn in_commit(repo: &Path, commit: &str, file: &str) -> Result<bool, String> {
    let args = ["ls-tree", "--full-tree", "-z", commit, "--", file];
    let out = git(repo, &args)?;
    // `<mode> <type> <id>\t<path>`
    Ok(out.split('\0').any(|entry| {
        entry
            .split_once('\t')
            .is_some_and(|(kind, path)| path == file && kind.contains(" blob "))
    }))
}

#[cfg(test)]
mod tests;

//! What a review's text says about the PR's git history, behind [`PrHistory`] so that tests need no
//! repo.

use std::collections::BTreeMap;
use std::path::Path;

use crate::pipeline::posted_review::is_sha;
use crate::pipeline::verify_plan::git;

/// The lines a PR adds or changes: per file, the first and last line of each range, as the file is
/// at HEAD.
pub type ChangedLines = BTreeMap<String, Vec<(u64, u64)>>;

/// The PR's own changes against its base branch, as a git range.
pub(super) fn pr_range(base: &str) -> String {
    format!("origin/{base}...HEAD")
}

/// What [`super::build`] asks of the local git history. An error is a git command that failed.
pub trait PrHistory {
    /// The files the PR changes against `origin/<base>`.
    fn changed_files(&self, base: &str) -> Result<Vec<String>, String>;
    /// The lines the PR adds or changes. A pure deletion adds no range.
    fn changed_lines(&self, base: &str) -> Result<ChangedLines, String>;
    /// How many commits HEAD has that `since` hasn't.
    fn commits_since(&self, since: &str) -> Result<usize, String>;
    /// How many files differ between `since` and HEAD, only among `paths` when they are given.
    fn files_since(&self, since: &str, paths: Option<&[String]>) -> Result<usize, String>;
    /// Whether git has `commit`.
    fn knows(&self, commit: &str) -> bool;
    /// The short hash of the commit since `since` that changed or removed `line` of `file`, as the
    /// line was numbered at `since`. `None` when HEAD still has the line unchanged, an error when
    /// it can't be traced.
    fn line_change(&self, since: &str, file: &str, line: &str) -> Result<Option<String>, String>;
    /// The short hash of the last commit since `since` that touched `file`.
    fn file_change(&self, since: &str, file: &str) -> Result<Option<String>, String>;
}

/// The history of the checkout at `repo`.
pub struct GitPrHistory<'a> {
    pub repo: &'a Path,
}

impl GitPrHistory<'_> {
    /// The first line of a git command's output, `None` when it printed nothing.
    fn first_line(&self, args: &[&str]) -> Result<Option<String>, String> {
        let out = git(self.repo, args)?;
        Ok(out
            .lines()
            .next()
            .map(str::to_string)
            .filter(|line| !line.is_empty()))
    }
}

impl PrHistory for GitPrHistory<'_> {
    fn changed_files(&self, base: &str) -> Result<Vec<String>, String> {
        let out = git(self.repo, &["diff", "--name-only", &pr_range(base)])?;
        Ok(lines(&out))
    }

    fn changed_lines(&self, base: &str) -> Result<ChangedLines, String> {
        let range = pr_range(base);
        let diff = git(
            self.repo,
            &["diff", "--no-color", "--no-ext-diff", "-U0", &range],
        )?;
        Ok(added_ranges(&diff))
    }

    fn commits_since(&self, since: &str) -> Result<usize, String> {
        let range = format!("{since}..HEAD");
        let out = git(self.repo, &["rev-list", "--count", &range])?;
        out.trim()
            .parse()
            .map_err(|_| format!("git rev-list --count printed `{}`", out.trim()))
    }

    fn files_since(&self, since: &str, paths: Option<&[String]>) -> Result<usize, String> {
        let literal: Vec<String> = paths
            .unwrap_or_default()
            .iter()
            .map(|path| format!(":(literal){path}"))
            .collect();
        let mut args = vec!["diff", "--name-only", since, "HEAD"];
        if !literal.is_empty() {
            args.push("--");
            args.extend(literal.iter().map(String::as_str));
        }
        Ok(lines(&git(self.repo, &args)?).len())
    }

    fn knows(&self, commit: &str) -> bool {
        is_sha(commit)
            && git(
                self.repo,
                &["cat-file", "-e", &format!("{commit}^{{commit}}")],
            )
            .is_ok()
    }

    /// `git blame --reverse` follows the line forward from `since` and names the last commit that
    /// still had it; the commit after that one changed it. `git log -L` would read the number
    /// against HEAD, which names the wrong line once an earlier part of the file moved.
    fn line_change(&self, since: &str, file: &str, line: &str) -> Result<Option<String>, String> {
        if line.is_empty() || !line.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("`{line}` is not a line number"));
        }
        let (at, range) = (format!("{line},{line}"), format!("{since}..HEAD"));
        let blamed = self.first_line(&[
            "blame",
            "--reverse",
            "--porcelain",
            "-L",
            &at,
            &range,
            "--",
            file,
        ])?;
        let last_seen = blamed
            .as_deref()
            .and_then(|l| l.split(' ').next())
            .ok_or("git blame named no commit")?;
        if self.first_line(&["rev-parse", "HEAD"])?.as_deref() == Some(last_seen) {
            return Ok(None);
        }
        let after = format!("{last_seen}..HEAD");
        let next = self
            .first_line(&["rev-list", "--reverse", "--ancestry-path", &after])?
            .ok_or("no commit follows the last one that had the line")?;
        self.first_line(&["rev-parse", "--short", &next])
    }

    fn file_change(&self, since: &str, file: &str) -> Result<Option<String>, String> {
        let range = format!("{since}..HEAD");
        self.first_line(&["log", "-1", "--format=%h", &range, "--", file])
    }
}

fn lines(out: &str) -> Vec<String> {
    out.split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// The new-side ranges of a `git diff -U0`.
fn added_ranges(diff: &str) -> ChangedLines {
    let mut ranges = ChangedLines::new();
    let mut file: Option<&str> = None;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            // git ends a path that has a space with a tab.
            let path = path.trim_end_matches('\t');
            file = (path != "/dev/null").then(|| path.strip_prefix("b/").unwrap_or(path));
        } else if let (Some(file), Some(hunk)) = (file, line.strip_prefix("@@ ")) {
            // `-a[,b] +c[,d] @@`: d left out means 1, and 0 means no new lines.
            let Some(new) = hunk.split(' ').nth(1).and_then(|n| n.strip_prefix('+')) else {
                continue;
            };
            let (start, count) = new.split_once(',').unwrap_or((new, "1"));
            if let (Ok(start), Ok(count @ 1..)) = (start.parse::<u64>(), count.parse::<u64>()) {
                ranges
                    .entry(file.to_string())
                    .or_default()
                    .push((start, start + count - 1));
            }
        }
    }
    ranges
}

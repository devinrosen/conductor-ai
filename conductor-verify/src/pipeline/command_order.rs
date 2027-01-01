//! The `pipeline command order` check (#4752): a `conductor pipeline` subcommand merges before
//! the scripts that call it.
//!
//! The pipeline's scripts run with the conductor of the base branch (the queue's build of it, or
//! the installed release), never with the PR's own build: that is code under review (#3755). So a
//! PR that adds a subcommand and already calls it from a script can't pass its own review or
//! merge. This check fails such a PR at its first verify, with one line for each subcommand and
//! script.
//!
//! - **The subcommands of each side** are the `## conductor pipeline <sub>` headings of the
//!   generated CLI reference, [`CLI_DOC`], at the merge base and in the working tree. Nothing is
//!   built. A repo without that file on either side (every repo but conductor-ai) gets no check.
//! - **A call** is the word `pipeline` followed by the subcommand, on a line of a changed file
//!   under [`SCRIPTS_DIR`] that isn't a comment: `pipeline_conductor pipeline <sub>`,
//!   `conductor pipeline <sub>`, `"${cmd[@]}" pipeline <sub>`, or `"pipeline", "<sub>"` in
//!   Python. A subcommand named through a variable isn't seen; `docs/milestones.md` has the rule
//!   for that, and for a changed command, which no diff of the headings shows.

use std::collections::BTreeSet;
use std::path::Path;

use super::test_names::git_show;

/// The check's name in verify's result.
pub const CHECK_NAME: &str = "pipeline command order";

/// The generated reference of `conductor pipeline`, one `## conductor pipeline <sub>` heading
/// per subcommand (`cargo run --bin gen-cli-docs`).
pub const CLI_DOC: &str = "docs/cli/pipeline.md";

/// The pipeline scripts whose calls count.
pub const SCRIPTS_DIR: &str = ".conductor/scripts/";

/// The subcommands [`CLI_DOC`]'s text `md` documents.
pub fn pipeline_subcommands(md: &str) -> BTreeSet<String> {
    md.lines()
        .filter_map(|l| l.strip_prefix("## conductor pipeline "))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && s.bytes().all(is_sub_byte))
        .map(str::to_string)
        .collect()
}

fn is_sub_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Every subcommand a script's text calls: the word `pipeline`, then spaces, quotes or commas,
/// then the subcommand, on lines that aren't comments. In order of first call, each once.
pub fn script_calls(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('#') {
            continue;
        }
        let b = line.as_bytes();
        let mut from = 0;
        while let Some(i) = line[from..].find("pipeline").map(|i| i + from) {
            from = i + "pipeline".len();
            if i > 0 && is_word_byte(b[i - 1]) {
                continue;
            }
            let mut j = from;
            while j < b.len() && matches!(b[j], b' ' | b'\t' | b'"' | b'\'' | b',') {
                j += 1;
            }
            if j == from {
                continue;
            }
            let start = j;
            while j < b.len() && is_sub_byte(b[j]) {
                j += 1;
            }
            if j == start || (j < b.len() && is_word_byte(b[j])) {
                continue;
            }
            let sub = &line[start..j];
            if !found.iter().any(|f| f == sub) {
                found.push(sub.to_string());
            }
        }
    }
    found
}

/// The check's failure line for subcommand `sub` and the script file `script`.
pub fn problem_line(sub: &str, script: &str) -> String {
    format!(
        "{CHECK_NAME}: {sub} is new in this PR and {script} already calls it. Merge the command first, and the scripts that call it in a ticket of their own."
    )
}

/// The problems of the change in `repo` against `merge_base`, whose changed files are
/// `changed`: one [`problem_line`] for each subcommand the working tree's [`CLI_DOC`] has and the
/// merge base's lacks, and each changed script that calls it, in the order of `changed`. `None`
/// when the check doesn't apply: no changed script, or no [`CLI_DOC`] on either side.
pub fn command_order_problems(
    repo: &Path,
    merge_base: &str,
    changed: &[String],
) -> Result<Option<Vec<String>>, String> {
    let scripts: Vec<&String> = changed
        .iter()
        .filter(|p| p.starts_with(SCRIPTS_DIR))
        .collect();
    if scripts.is_empty() {
        return Ok(None);
    }
    let Ok(head_doc) = std::fs::read_to_string(repo.join(CLI_DOC)) else {
        return Ok(None);
    };
    let Some(base_doc) = git_show(repo, merge_base, CLI_DOC)? else {
        return Ok(None);
    };
    let base = pipeline_subcommands(&base_doc);
    let new: BTreeSet<String> = pipeline_subcommands(&head_doc)
        .difference(&base)
        .cloned()
        .collect();
    let mut problems = Vec::new();
    for path in scripts {
        let Ok(text) = std::fs::read_to_string(repo.join(path)) else {
            continue; // deleted, or not text
        };
        let name = path.rsplit('/').next().unwrap_or(path);
        for sub in script_calls(&text) {
            if new.contains(&sub) {
                problems.push(problem_line(&sub, name));
            }
        }
    }
    Ok(Some(problems))
}

#[cfg(test)]
mod tests;

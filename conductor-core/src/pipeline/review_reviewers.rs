//! `[[review.reviewers]]` in `.conductor/pipeline.toml` (#3899): which changed paths trigger a
//! reviewer the repo adds in its `hook-reviewers` workflow.
//!
//! Only the trigger is declared. The call stays in `hook-reviewers.wf`, guarded by the marker
//! [`DeclaredReviewer::marker`] names, which the base's `detect-declared-reviewers.sh` sets;
//! `conductor workflow validate` checks that the two agree
//! (`workflow::declared_reviewers`).

use std::collections::HashMap;
use std::path::Path;

use schemars::JsonSchema;
use serde::Deserialize;

use super::changed::check_path_glob;
use super::resolve::layered_pipeline_setting;
use crate::error::Result;
use crate::workflow::reviewer_convention::{BASE_REVIEWERS, NON_REVIEWER_REVIEW_STEPS};

/// One `[[review.reviewers]]` entry. Both fields default, so that [`validate_reviewers`] reports
/// a missing one with the entry's number and agent, which serde's own error can't name.
///
/// `agent` (named `review-<name>`) and a non-empty `paths` are required: rules the reader checks.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclaredReviewer {
    /// The reviewer agent, `review-<name>`. Also its step name.
    #[serde(default)]
    pub agent: String,
    /// Globs on the repo-relative path, matched by `path_glob_matches` as in `[[test_when]]`.
    #[serde(default)]
    pub paths: Vec<String>,
}

impl DeclaredReviewer {
    /// The marker `detect-declared-reviewers.sh` sets when this reviewer runs: `run_` and the
    /// agent with each `-` as `_`, like select-reviewers.sh's.
    pub fn marker(&self) -> String {
        format!("run_{}", self.agent.replace('-', "_"))
    }
}

/// Refuse an entry that could never run, or whose marker would be ambiguous. The error names
/// the entry and its agent; the caller adds the file.
pub(super) fn validate_reviewers(
    reviewers: &[DeclaredReviewer],
) -> std::result::Result<(), String> {
    let mut markers: HashMap<String, &str> = HashMap::new();
    for (i, reviewer) in reviewers.iter().enumerate() {
        let n = i + 1;
        let agent = reviewer.agent.as_str();
        if agent.trim().is_empty() {
            return Err(format!(
                "`[[review.reviewers]]` entry {n} has no `agent`, the reviewer agent to run"
            ));
        }
        let at = format!("`[[review.reviewers]]` entry {n} (agent \"{agent}\")");
        if agent.strip_prefix("review-").is_none_or(str::is_empty) {
            return Err(format!(
                "{at}: `agent` must be named `review-<name>`, because the review aggregator \
                 finds reviewers by that name"
            ));
        }
        if !agent
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!(
                "{at}: `agent` may hold only letters, digits, `-` and `_`"
            ));
        }
        if BASE_REVIEWERS.contains(&agent) {
            return Err(format!(
                "{at}: `{agent}` is a base reviewer, which review-pr already runs"
            ));
        }
        if NON_REVIEWER_REVIEW_STEPS.contains(&agent) {
            return Err(format!(
                "{at}: `{agent}` is a step of review-pr that isn't a reviewer"
            ));
        }
        if reviewer.paths.is_empty() {
            return Err(format!(
                "{at} needs `paths`, a non-empty array of globs on the changed files"
            ));
        }
        for path in &reviewer.paths {
            check_path_glob(path).map_err(|e| format!("{at}: `paths` {e}"))?;
        }
        if let Some(other) = markers.insert(reviewer.marker(), agent) {
            return Err(if other == agent {
                format!("{at} is declared twice; put all its globs in one entry's `paths`")
            } else {
                format!(
                    "{at} has the same marker as \"{other}\" (`{}`); rename one of them",
                    reviewer.marker()
                )
            });
        }
    }
    Ok(())
}

/// The `[[review.reviewers]]` entries that apply in `working_dir`, from the worktree's
/// `pipeline.toml`, else the repo's (see [`layered_pipeline_setting`]). Empty when there is no
/// file or it declares none; an error naming the file when it is malformed.
pub fn read_declared_reviewers(
    working_dir: &Path,
    repo_path: &Path,
) -> Result<Vec<DeclaredReviewer>> {
    Ok(layered_pipeline_setting(working_dir, repo_path, |root| {
        Ok(super::pin::read_pipeline_toml(root)?
            .map(|p| p.review.map(|r| r.reviewers).unwrap_or_default()))
    })?
    .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{parse_pipeline_toml, ReviewDelivery};

    fn entry(agent: &str, paths: &str) -> String {
        format!("[[review.reviewers]]\nagent = \"{agent}\"\npaths = {paths}\n")
    }

    fn err_of(text: &str) -> String {
        parse_pipeline_toml(text, "t/pipeline.toml")
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_file_with_only_reviewers_parses_and_has_no_pin() {
        let text = entry("review-db-migrations", "[\"db/migrations/**\", \"x.sql\"]");
        let parsed = parse_pipeline_toml(&text, "t").unwrap();
        assert_eq!(parsed.base, None);
        let review = parsed.review.unwrap();
        assert_eq!(
            review.reviewers,
            vec![DeclaredReviewer {
                agent: "review-db-migrations".into(),
                paths: vec!["db/migrations/**".into(), "x.sql".into()],
            }]
        );
        assert_eq!(
            review.reviewers[0].marker(),
            "run_review_db_migrations".to_string()
        );
        assert!(review.warnings_block, "the other settings keep defaults");
    }

    #[test]
    fn reviewers_sit_next_to_the_other_review_settings() {
        let text = format!(
            "base = \"0.35.0\"\n[review]\ndelivery = \"comment\"\nwarnings_block = false\n{}",
            entry("review-ui", "[\"ui/\"]")
        );
        let review = parse_pipeline_toml(&text, "t").unwrap().review.unwrap();
        assert_eq!(review.delivery, ReviewDelivery::Comment);
        assert!(!review.warnings_block);
        assert_eq!(review.reviewers.len(), 1);
    }

    #[test]
    fn an_entry_without_an_agent_is_refused_by_number() {
        for text in [
            "[[review.reviewers]]\npaths = [\"a\"]\n".to_string(),
            entry(" ", "[\"a\"]"),
        ] {
            let msg = err_of(&text);
            assert!(msg.contains("t/pipeline.toml"), "{msg}");
            assert!(msg.contains("entry 1 has no `agent`"), "{msg}");
        }
    }

    #[test]
    fn bad_entries_are_refused_naming_the_agent() {
        for (agent, paths, want) in [
            ("ui-check", "[\"a\"]", "must be named `review-<name>`"),
            ("review-", "[\"a\"]", "must be named `review-<name>`"),
            ("review-a b", "[\"a\"]", "may hold only letters"),
            ("review-a.b", "[\"a\"]", "may hold only letters"),
            ("review-ui", "[]", "needs `paths`"),
            ("review-ui", "[\"a\", \" \"]", "not empty or absolute"),
            ("review-ui", "[\"/a\"]", "not empty or absolute"),
            ("review-security", "[\"a\"]", "is a base reviewer"),
            ("review-reply-check", "[\"a\"]", "isn't a reviewer"),
            ("review-aggregator", "[\"a\"]", "isn't a reviewer"),
        ] {
            let msg = err_of(&entry(agent, paths));
            assert!(msg.contains(want), "{agent}: {msg}");
            assert!(msg.contains(&format!("\"{agent}\"")), "{agent}: {msg}");
            assert!(msg.contains("entry 1"), "{agent}: {msg}");
        }
        let msg = err_of("[[review.reviewers]]\nagent = \"review-ui\"\n");
        assert!(msg.contains("needs `paths`"), "{msg}");
        assert!(msg.contains("review-ui"), "{msg}");
    }

    #[test]
    fn two_entries_with_one_marker_are_refused() {
        let twice = entry("review-ui", "[\"a\"]").repeat(2);
        let msg = err_of(&twice);
        assert!(msg.contains("entry 2"), "{msg}");
        assert!(msg.contains("declared twice"), "{msg}");
        let msg = err_of(&format!(
            "{}{}",
            entry("review-a-b", "[\"a\"]"),
            entry("review-a_b", "[\"a\"]")
        ));
        assert!(msg.contains("same marker as \"review-a-b\""), "{msg}");
        assert!(msg.contains("review-a_b"), "{msg}");
    }

    #[test]
    fn an_unknown_key_is_refused() {
        let msg = err_of(&format!("{}name = \"UI\"\n", entry("review-ui", "[\"a\"]")));
        assert!(msg.contains("name"), "{msg}");
    }

    #[test]
    fn the_worktree_file_shadows_the_repos() {
        let root = |text: Option<&str>| {
            let dir = tempfile::tempdir().unwrap();
            if let Some(text) = text {
                std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
                std::fs::write(dir.path().join(".conductor/pipeline.toml"), text).unwrap();
            }
            dir
        };
        let repo = root(Some(&entry("review-ui", "[\"a\"]")));
        let bare = root(None);
        let pinned = root(Some("base = \"0.35.0\"\n"));
        let agents = |wt: &tempfile::TempDir, repo: &tempfile::TempDir| -> Vec<String> {
            read_declared_reviewers(wt.path(), repo.path())
                .unwrap()
                .into_iter()
                .map(|r| r.agent)
                .collect()
        };
        assert_eq!(agents(&bare, &repo), ["review-ui"]);
        assert!(agents(&pinned, &repo).is_empty());
        assert!(agents(&bare, &bare).is_empty());
    }
}

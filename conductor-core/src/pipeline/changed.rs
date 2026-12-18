//! Which changed paths match a set of globs (#3899), behind `conductor pipeline changed`.
//!
//! Pure functions over a list of changed paths: any hook can gate a step on paths with
//! [`changed_globs`], and the base's `detect-declared-reviewers.sh` picks the
//! `[[review.reviewers]]` to run with [`changed_reviewers`]. Both match with
//! [`path_glob_matches`], the `[[test_when]]` rule.

use serde::Serialize;

use super::review_reviewers::DeclaredReviewer;
use super::verify_plan::{normalize_paths, path_glob_matches};

/// `pipeline changed --glob …`: whether any path matched, and which.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedGlobs {
    pub matched: bool,
    /// The matching paths, each once, in input order.
    pub files: Vec<String>,
}

/// One declared reviewer and the changed files that trigger it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedReviewer {
    pub agent: String,
    /// The marker that runs it (see [`DeclaredReviewer::marker`]).
    pub marker: String,
    pub matched: bool,
    /// The matching paths, each once, in input order.
    pub files: Vec<String>,
}

/// `pipeline changed --reviewers`: every declared reviewer, in document order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangedReviewers {
    pub reviewers: Vec<ChangedReviewer>,
}

/// Refuse a glob that can't match a repo-relative path: a blank or absolute one.
pub fn check_path_glob(glob: &str) -> std::result::Result<(), String> {
    if glob.trim().is_empty() || glob.starts_with('/') {
        return Err(format!(
            "must be globs on the repo-relative path, not empty or absolute, got `{glob}`"
        ));
    }
    Ok(())
}

/// The changed `paths` that match any of `globs`.
pub fn changed_globs<G: AsRef<str>, P: AsRef<str>>(globs: &[G], paths: &[P]) -> ChangedGlobs {
    let files: Vec<String> = normalize_paths(paths)
        .into_iter()
        .filter(|path| globs.iter().any(|g| path_glob_matches(g.as_ref(), path)))
        .collect();
    ChangedGlobs {
        matched: !files.is_empty(),
        files,
    }
}

/// Each of `reviewers` with the changed `paths` that match its globs.
pub fn changed_reviewers<P: AsRef<str>>(
    reviewers: &[DeclaredReviewer],
    paths: &[P],
) -> ChangedReviewers {
    ChangedReviewers {
        reviewers: reviewers
            .iter()
            .map(|reviewer| {
                let ChangedGlobs { matched, files } = changed_globs(&reviewer.paths, paths);
                ChangedReviewer {
                    agent: reviewer.agent.clone(),
                    marker: reviewer.marker(),
                    matched,
                    files,
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: &[&str] = &[];

    fn files(globs: &[&str], paths: &[&str]) -> Vec<String> {
        let out = changed_globs(globs, paths);
        assert_eq!(out.matched, !out.files.is_empty());
        out.files
    }

    #[test]
    fn a_star_stays_in_one_folder_and_a_double_star_crosses() {
        let paths = ["db/1.sql", "db/old/0.sql", "src/db/1.sql"];
        assert_eq!(files(&["db/*"], &paths), ["db/1.sql"]);
        assert_eq!(files(&["db/**"], &paths), ["db/1.sql", "db/old/0.sql"]);
        assert_eq!(files(&["db/"], &paths), ["db/1.sql", "db/old/0.sql"]);
        assert_eq!(files(&["**/1.sql"], &paths), ["db/1.sql", "src/db/1.sql"]);
        assert_eq!(files(&["db/?.sql"], &paths), ["db/1.sql"]);
        assert!(files(&["DB/**"], &paths).is_empty());
    }

    #[test]
    fn a_file_is_listed_once_in_input_order() {
        let paths = ["b.rs", "", "a.sql", "b.rs", "c.md"];
        assert_eq!(files(&["*.sql", "*.rs", "b.*"], &paths), ["b.rs", "a.sql"]);
    }

    #[test]
    fn nothing_matches_without_paths_or_a_matching_glob() {
        assert!(files(&["**"], NONE).is_empty());
        assert!(files(&["a/**"], &["b/a/x"]).is_empty());
    }

    #[test]
    fn reviewers_are_all_listed_with_their_files() {
        let declared = [
            DeclaredReviewer {
                agent: "review-db-schema".into(),
                paths: vec!["db/**".into(), "*.sql".into()],
            },
            DeclaredReviewer {
                agent: "review-ui".into(),
                paths: vec!["ui/".into()],
            },
        ];
        let out = changed_reviewers(&declared, &["db/1.sql", "x.sql", "README.md"]);
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::json!({"reviewers": [
                {"agent": "review-db-schema", "marker": "run_review_db_schema",
                 "matched": true, "files": ["db/1.sql", "x.sql"]},
                {"agent": "review-ui", "marker": "run_review_ui", "matched": false, "files": []},
            ]})
        );
        assert!(changed_reviewers(&[], &["a"]).reviewers.is_empty());
    }

    #[test]
    fn blank_and_absolute_globs_are_refused() {
        assert!(check_path_glob("a/**").is_ok());
        for glob in ["", "  ", "/a"] {
            let msg = check_path_glob(glob).unwrap_err();
            assert!(msg.contains("not empty or absolute"), "{msg}");
        }
    }
}

//! The review swarm's reviewer table and naming rules, the Rust side of
//! `.conductor/scripts/lib-reviewers.sh` (which disputed-reviewers.sh and select-reviewers.sh
//! still use). Change both together; `reviewer_table_matches_lib_reviewers` checks the table.

use crate::workflow::reviewer_convention::NON_REVIEWER_REVIEW_STEPS;

/// Known step name -> display name and off-diff labels. A reviewer not listed here is still
/// aggregated, with a derived name and the `enhancement` label (see [`reviewer_info`]). A new
/// label must also go into OFF_DIFF_LABEL_ALLOWLIST in submit-review.sh, or it is dropped
/// when filing.
pub const REVIEWERS: &[(&str, &str, &[&str])] = &[
    ("review-architecture", "Architecture", &["refactor"]),
    ("review-dry-abstraction", "DRY Abstraction", &["refactor"]),
    ("review-security", "Security", &["security"]),
    ("review-performance", "Performance", &["enhancement"]),
    ("review-error-handling", "Error Handling", &["bug"]),
    ("review-test-coverage", "Test Coverage", &["enhancement"]),
    ("review-db-migrations", "DB Migrations", &["bug"]),
    ("review-workflow-semantics", "Workflow Semantics", &["bug"]),
    ("review-doc-accuracy", "Doc Accuracy", &["documentation"]),
    ("validate-workflows", "Workflow Validation", &["bug"]),
];

/// A reviewer's display name and labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerInfo {
    pub name: String,
    pub labels: Vec<String>,
}

/// Whether a step is a reviewer: every `review-*` step except review-reply-check and
/// review-aggregator, plus validate-workflows.
pub fn is_reviewer_step(step: &str) -> bool {
    step == "validate-workflows"
        || (step.starts_with("review-") && !NON_REVIEWER_REVIEW_STEPS.contains(&step))
}

/// "review-db-migrations" -> "DB Migrations": words of 2 or fewer letters are upper-cased.
pub fn derived_name(step: &str) -> String {
    let rest = step.strip_prefix("review-").unwrap_or(step);
    rest.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            if w.chars().count() <= 2 {
                w.to_ascii_uppercase()
            } else {
                let mut chars = w.chars();
                let first = chars.next().map(|c| c.to_ascii_uppercase());
                first.into_iter().chain(chars).collect()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Step name -> display name and labels, from the table or derived.
pub fn reviewer_info(step: &str) -> ReviewerInfo {
    match REVIEWERS.iter().find(|(s, _, _)| *s == step) {
        Some((_, name, labels)) => ReviewerInfo {
            name: name.to_string(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
        },
        None => ReviewerInfo {
            name: derived_name(step),
            labels: vec!["enhancement".to_string()],
        },
    }
}

/// Display name -> step name: the table's reverse lookup first (so "Workflow Validation" is
/// validate-workflows), else "review-" plus the lower-cased name with whitespace runs as "-".
/// A name that already is a reviewer step name is kept. "" when the result is not a
/// reviewer step.
pub fn reviewer_step(name: &str) -> String {
    let n = name.trim();
    if n.is_empty() {
        return String::new();
    }
    if is_reviewer_step(n) {
        return n.to_string();
    }
    if n.starts_with("review-") {
        return String::new();
    }
    let step = match REVIEWERS.iter().find(|(_, display, _)| *display == n) {
        Some((step, _, _)) => step.to_string(),
        None => {
            let lower = n.to_ascii_lowercase();
            let mut out = String::from("review-");
            let mut in_space = false;
            for c in lower.chars() {
                if c.is_whitespace() {
                    if !in_space {
                        out.push('-');
                    }
                    in_space = true;
                } else {
                    out.push(c);
                    in_space = false;
                }
            }
            out
        }
    };
    if is_reviewer_step(&step) {
        step
    } else {
        String::new()
    }
}

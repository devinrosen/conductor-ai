//! Reviewer naming convention for `review-pr`, `hook-reviewers` and `hook-before-review` (#3565).
//!
//! `.conductor/scripts/aggregate-reviews.sh` (through `conductor pipeline review-state`,
//! #3707) finds reviewers by step name: every
//! `review-*` step except `review-reply-check` and `review-aggregator`, plus
//! `validate-workflows`. A reviewer under any other name is never read, so its
//! findings are dropped. A call's step name is always its agent's name (`as`
//! sets the bot identity, not the step name), so the agent itself must be
//! named `review-*`.

use std::path::Path;

use runkon_flow::dsl::{AgentRef, ValidationError, WorkflowDef, WorkflowNode};

use super::batch_validate::BatchValidationWarning;

/// Workflows the aggregator reads reviewers from.
pub(crate) const REVIEWER_WORKFLOWS: &[&str] =
    &["review-pr", "hook-reviewers", "hook-before-review"];

/// `review-*` step names the aggregator does not treat as reviewers. Used by
/// `pipeline::review_state::reviewers::is_reviewer_step` and mirrored in `is_reviewer_step` in
/// `.conductor/scripts/lib-reviewers.sh`; change both together.
pub(crate) const NON_REVIEWER_REVIEW_STEPS: &[&str] = &["review-reply-check", "review-aggregator"];

/// The reviewers the base `review-pr` calls itself. A repo can't declare one of them in
/// `[[review.reviewers]]` (#3899). Not `pipeline::review_state::REVIEWERS`, which also names
/// conductor-ai's own hook reviewers; a test keeps this equal to the calls in `review-pr.wf`.
pub(crate) const BASE_REVIEWERS: &[&str] = &[
    "review-architecture",
    "review-dry-abstraction",
    "review-security",
    "review-performance",
    "review-error-handling",
    "review-test-coverage",
    "review-workflow-semantics",
];

const REVIEW_FINDINGS_SCHEMA: &str = "review-findings";

fn is_reviewer_name(step: &str) -> bool {
    step.starts_with("review-") && !NON_REVIEWER_REVIEW_STEPS.contains(&step)
}

/// Whether the agent itself is named `review-*` (the file stem for a path ref).
fn agent_named_review(agent: &AgentRef) -> bool {
    let label = agent.label();
    let name = Path::new(label)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(label);
    let dir_name = Path::new(label)
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    match agent {
        AgentRef::Name(n) => n.starts_with("review-"),
        AgentRef::Path(_) => name.starts_with("review-") || dir_name.starts_with("review-"),
    }
}

fn collect<'a>(nodes: &'a [WorkflowNode], out: &mut Vec<(&'a AgentRef, Option<&'a str>)>) {
    for node in nodes {
        match node {
            WorkflowNode::Call(c) => out.push((&c.agent, c.output.as_deref())),
            WorkflowNode::Parallel(p) => {
                for (i, a) in p.calls.iter().enumerate() {
                    let schema = p
                        .call_outputs
                        .get(&i.to_string())
                        .map(String::as_str)
                        .or(p.output.as_deref());
                    out.push((a, schema));
                }
            }
            _ => {}
        }
        if let Some(body) = node.body() {
            collect(body, out);
        }
    }
}

/// Check the reviewer naming convention. Empty unless the workflow is one of
/// [`REVIEWER_WORKFLOWS`]. Script steps aren't checked (`validate-workflows`
/// is the only script reviewer, and `review-aggregator` is excluded).
pub(crate) fn reviewer_naming_issues(
    wf: &WorkflowDef,
) -> (Vec<ValidationError>, Vec<BatchValidationWarning>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    if !REVIEWER_WORKFLOWS.contains(&wf.name.as_str()) {
        return (errors, warnings);
    }
    let mut calls = Vec::new();
    collect(&wf.body, &mut calls);
    collect(&wf.always, &mut calls);

    for (agent, schema) in calls {
        let step = agent.step_key();
        let emits_findings = schema == Some(REVIEW_FINDINGS_SCHEMA);
        if NON_REVIEWER_REVIEW_STEPS.contains(&step.as_str()) {
            continue;
        }
        if is_reviewer_name(&step) {
            if !emits_findings {
                warnings.push(BatchValidationWarning {
                    message: format!(
                        "step '{step}' in {} is read as a reviewer by the review aggregator, \
                         but its output isn't the review-findings schema; it blocks the PR \
                         unless its output has a boolean 'approved'",
                        wf.name
                    ),
                });
            }
        } else if emits_findings || agent_named_review(agent) {
            errors.push(ValidationError {
                message: format!(
                    "reviewer step '{step}' in {} isn't found by the review aggregator: it \
                     calls agent '{}' (output '{}') but its step name doesn't start with \
                     'review-' (or is review-reply-check / review-aggregator), so its \
                     findings would be dropped",
                    wf.name,
                    agent.label(),
                    schema.unwrap_or("none"),
                ),
                hint: Some(
                    "name the agent review-<name>; a call's step name is its agent's name \
                     (`as` sets the bot identity, not the step name)"
                        .to_string(),
                ),
            });
        }
    }
    (errors, warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(name: &str, body: &str) -> WorkflowDef {
        let src = format!(
            "workflow {name} {{\n  meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
        );
        runkon_flow::dsl::parse_workflow_str(&src, "test.wf").expect("parse")
    }

    #[test]
    fn base_reviewers_are_the_ones_review_pr_calls() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../.conductor/workflows/review-pr.wf"
        );
        let src = std::fs::read_to_string(path).unwrap();
        let wf = runkon_flow::dsl::parse_workflow_str(&src, path).unwrap();
        let mut calls = Vec::new();
        collect(&wf.body, &mut calls);
        collect(&wf.always, &mut calls);
        let called: std::collections::BTreeSet<String> = calls
            .iter()
            .map(|(agent, _)| agent.step_key())
            .filter(|step| is_reviewer_name(step))
            .collect();
        let listed: std::collections::BTreeSet<String> =
            BASE_REVIEWERS.iter().map(|s| s.to_string()).collect();
        assert_eq!(called, listed);
    }

    #[test]
    fn misnamed_reviewer_is_error() {
        let wf = parse(
            "hook-reviewers",
            "  call foo-check { output = \"review-findings\" }",
        );
        let (e, w) = reviewer_naming_issues(&wf);
        assert_eq!(e.len(), 1, "{e:?}");
        assert!(e[0].message.contains("foo-check"));
        assert!(w.is_empty());
    }

    #[test]
    fn misnamed_in_parallel_and_override() {
        let wf = parse(
            "hook-reviewers",
            "  parallel { output = \"review-findings\"\n    call foo-check\n  }",
        );
        assert_eq!(reviewer_naming_issues(&wf).0.len(), 1);
        let wf = parse(
            "hook-reviewers",
            "  parallel {\n    call foo-check { output = \"other\" }\n  }",
        );
        assert!(reviewer_naming_issues(&wf).0.is_empty());
    }

    #[test]
    fn nested_is_found() {
        let wf = parse(
            "hook-reviewers",
            "  if foo.bar {\n    call foo-check { output = \"review-findings\" }\n  }",
        );
        assert_eq!(reviewer_naming_issues(&wf).0.len(), 1);
    }

    #[test]
    fn path_ref_to_review_agent_is_error() {
        let wf = parse(
            "hook-reviewers",
            "  call \".conductor/agents/review-foo/agent.md\"",
        );
        assert_eq!(reviewer_naming_issues(&wf).0.len(), 1);
    }

    #[test]
    fn review_call_without_schema_warns() {
        let wf = parse("hook-reviewers", "  call review-foo");
        let (e, w) = reviewer_naming_issues(&wf);
        assert!(e.is_empty());
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn review_reply_check_is_ignored() {
        let wf = parse(
            "review-pr",
            "  call review-reply-check { output = \"review-reply-check\" }",
        );
        let (e, w) = reviewer_naming_issues(&wf);
        assert!(e.is_empty() && w.is_empty());
    }

    #[test]
    fn other_workflows_are_ignored() {
        let wf = parse(
            "roundtable-x",
            "  call foo-check { output = \"review-findings\" }",
        );
        let (e, w) = reviewer_naming_issues(&wf);
        assert!(e.is_empty() && w.is_empty());
    }

    #[test]
    fn well_formed_review_pr_passes() {
        let wf = parse(
            "review-pr",
            "  parallel { output = \"review-findings\"\n    call review-a\n    call review-b\n  }\n  call review-reply-check { output = \"review-reply-check\" }",
        );
        let (e, w) = reviewer_naming_issues(&wf);
        assert!(e.is_empty() && w.is_empty(), "{e:?} {w:?}");
    }
}

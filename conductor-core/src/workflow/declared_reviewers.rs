//! Check that a repo's `[[review.reviewers]]` (#3899) and the calls in its `hook-reviewers`
//! workflow agree, for `conductor workflow validate`.
//!
//! The declaration says when a reviewer runs, the static call says how. Nothing at run time
//! ties them together: a declared reviewer without a guarded call never runs, and a call
//! guarded by a marker nobody declares is always skipped, both without any error. So validation
//! checks both directions.

use std::collections::HashSet;
use std::path::Path;

use runkon_flow::dsl::{
    Condition, ScriptExtensions, ValidationError, WorkflowDef, WorkflowLoadError, WorkflowNode,
};

use super::batch_validate::script_nodes;
use crate::pipeline::DeclaredReviewer;

pub(crate) const HOOK_WORKFLOW: &str = "hook-reviewers";
const REVIEW_WORKFLOW: &str = "review-pr";

/// The base script that sets the markers, by its name without the ending, and the name its
/// step is documented under. A `run` names it with no ending or one of the repo's script
/// endings (#4127, #4162).
const DETECT_SCRIPT: &str = "detect-declared-reviewers";
const DETECT_STEP: &str = "detect-declared-reviewers";

/// An agent call with every `(step, marker)` that must be set for it to run.
struct GuardedCall {
    agent: String,
    guards: Vec<(String, String)>,
}

/// Every agent call among `nodes`, with the markers of its own `if` and of the `if` blocks
/// around it. `unless` doesn't guard a run: the call runs when the marker is absent.
fn guarded_calls(
    nodes: &[WorkflowNode],
    guards: &mut Vec<(String, String)>,
    out: &mut Vec<GuardedCall>,
) {
    for node in nodes {
        match node {
            WorkflowNode::Call(c) => out.push(GuardedCall {
                agent: c.agent.step_key(),
                guards: guards.clone(),
            }),
            WorkflowNode::Parallel(p) => {
                for (i, agent) in p.calls.iter().enumerate() {
                    let own = p.call_if.get(&i.to_string()).cloned();
                    out.push(GuardedCall {
                        agent: agent.step_key(),
                        guards: guards.iter().cloned().chain(own).collect(),
                    });
                }
            }
            _ => {}
        }
        if let Some(body) = node.body() {
            let guard = match node {
                WorkflowNode::If(n) => match &n.condition {
                    Condition::StepMarker { step, marker } => Some((step.clone(), marker.clone())),
                    Condition::BoolInput { .. } => None,
                },
                _ => None,
            };
            let pushed = guard.is_some();
            guards.extend(guard);
            guarded_calls(body, guards, out);
            if pushed {
                guards.pop();
            }
        }
    }
}

/// Whether a step's `run` names the detect script: its file stem is [`DETECT_SCRIPT`], with no
/// ending or one in `extensions`.
fn runs_detect_script(run: &str, extensions: &ScriptExtensions) -> bool {
    let path = Path::new(run);
    if path.file_stem().is_none_or(|f| f != DETECT_SCRIPT) {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        None => true,
        Some(ending) => extensions.contains(ending),
    }
}

/// The names of `hook`'s steps that run the detect script, in source order.
fn detect_steps(hook: &WorkflowDef, extensions: &ScriptExtensions) -> Vec<String> {
    script_nodes(hook)
        .into_iter()
        .filter(|s| runs_detect_script(&s.run, extensions))
        .map(|s| s.name.clone())
        .collect()
}

fn call_hint(reviewer: &DeclaredReviewer, step: &str) -> Option<String> {
    Some(format!(
        "add `call {} {{ retries = 1  if = \"{step}.{}\" }}` to {HOOK_WORKFLOW}'s parallel \
         block, or remove the [[review.reviewers]] entry",
        reviewer.agent,
        reviewer.marker()
    ))
}

/// The mismatches between `hook` and the `declared` reviewers, each naming the agent.
fn declared_reviewer_issues(
    hook: &WorkflowDef,
    declared: &[DeclaredReviewer],
    extensions: &ScriptExtensions,
) -> Vec<ValidationError> {
    let found = detect_steps(hook, extensions);
    let hint_step = found.first().map_or(DETECT_STEP, String::as_str);
    let is_detect = |step: &str| step == DETECT_STEP || found.iter().any(|s| s == step);

    let mut calls = Vec::new();
    guarded_calls(&hook.body, &mut Vec::new(), &mut calls);
    guarded_calls(&hook.always, &mut Vec::new(), &mut calls);

    let mut errors = Vec::new();
    // Declared agents whose call was reported for a wrong marker: one error is enough.
    let mut reported: HashSet<&str> = HashSet::new();
    for call in &calls {
        for (step, marker) in call.guards.iter().filter(|(step, _)| is_detect(step)) {
            let agent = &call.agent;
            match declared.iter().find(|r| r.agent == *agent) {
                None => errors.push(
                    ValidationError::new(format!(
                        "reviewer '{agent}' in {} is guarded by '{step}.{marker}' but isn't \
                         declared in [[review.reviewers]], so it would never run",
                        hook.name
                    ))
                    .with_hint(format!(
                        "add a [[review.reviewers]] entry with agent = \"{agent}\" and its \
                         paths to .conductor/pipeline.toml, or remove the call"
                    ))
                    .at_step(agent.clone()),
                ),
                Some(reviewer) if reviewer.marker() != *marker => {
                    reported.insert(reviewer.agent.as_str());
                    errors.push(
                        ValidationError::new(format!(
                            "reviewer '{agent}' in {} is guarded by '{step}.{marker}', which \
                             isn't its own marker",
                            hook.name
                        ))
                        .with_hint(format!("use `if = \"{step}.{}\"`", reviewer.marker()))
                        .at_step(agent.clone()),
                    );
                }
                Some(_) => {}
            }
        }
    }
    for reviewer in declared {
        let marker = reviewer.marker();
        let has_call = calls.iter().any(|c| {
            c.agent == reviewer.agent && c.guards.iter().any(|(s, m)| is_detect(s) && *m == marker)
        });
        if !has_call && !reported.contains(reviewer.agent.as_str()) {
            let mut error = ValidationError::new(format!(
                "reviewer '{}' is declared in [[review.reviewers]] but has no call in {} \
                 guarded by '{hint_step}.{marker}', so its declaration has no effect",
                reviewer.agent, hook.name
            ));
            error.hint = call_hint(reviewer, hint_step);
            errors.push(error);
        }
    }
    errors
}

/// Whether [`declared_reviewer_errors`] reports on `workflow`: the hook's own entry, or
/// review-pr's when the hook isn't validated in the same batch.
pub(super) fn reports_on(workflow: &str, hook_in_batch: bool) -> bool {
    workflow == HOOK_WORKFLOW || (workflow == REVIEW_WORKFLOW && !hook_in_batch)
}

/// The declared-reviewer errors of `workflow`, for which [`reports_on`] holds. `declared` is
/// the repo's reviewers, or the error reading them. `load` finds the hook when `workflow` is
/// review-pr, and `extensions` are the repo's script endings.
pub(super) fn declared_reviewer_errors(
    workflow: &WorkflowDef,
    declared: std::result::Result<Vec<DeclaredReviewer>, String>,
    load: &dyn Fn(&str) -> std::result::Result<WorkflowDef, WorkflowLoadError>,
    extensions: &ScriptExtensions,
) -> Vec<ValidationError> {
    let declared = match declared {
        Ok(declared) => declared,
        Err(message) => return vec![ValidationError::new(message)],
    };
    if workflow.name == HOOK_WORKFLOW {
        return declared_reviewer_issues(workflow, &declared, extensions);
    }
    match load(HOOK_WORKFLOW) {
        Ok(hook) => declared_reviewer_issues(&hook, &declared, extensions),
        Err(WorkflowLoadError::NotFound(_)) => declared
            .iter()
            .map(|reviewer| {
                let mut error = ValidationError::new(format!(
                    "reviewer '{}' is declared in [[review.reviewers]], but the repo has no \
                     {HOOK_WORKFLOW} workflow to call it",
                    reviewer.agent
                ));
                error.hint = call_hint(reviewer, DETECT_STEP);
                error
            })
            .collect(),
        // The semantic checks already report a hook that exists but can't be loaded.
        Err(WorkflowLoadError::Invalid(_)) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DETECT: &str =
        "  script detect-declared-reviewers { run = \".conductor/scripts/detect-declared-reviewers.sh\" }\n";

    fn parse(name: &str, body: &str) -> WorkflowDef {
        let src = format!(
            "workflow {name} {{\n  meta {{ trigger = \"manual\" targets = [\"worktree\"] }}\n{body}\n}}\n"
        );
        runkon_flow::dsl::parse_workflow_str(&src, "test.wf").expect("parse")
    }

    fn hook(body: &str) -> WorkflowDef {
        parse(HOOK_WORKFLOW, &format!("{DETECT}{body}"))
    }

    fn declared(agents: &[&str]) -> Vec<DeclaredReviewer> {
        agents
            .iter()
            .map(|a| DeclaredReviewer {
                agent: a.to_string(),
                paths: vec!["a/**".into()],
            })
            .collect()
    }

    fn messages(hook: &WorkflowDef, agents: &[&str]) -> Vec<String> {
        declared_reviewer_issues(hook, &declared(agents), &ScriptExtensions::default())
            .into_iter()
            .map(|e| e.message)
            .collect()
    }

    #[test]
    fn matching_parallel_calls_pass_next_to_an_old_style_reviewer() {
        let wf = hook(
            "  script detect-old { run = \".conductor/scripts/detect-old.sh\" }
  parallel {
    call review-old { if = \"detect-old.has_old\" }
    call review-always
    call review-ui { retries = 1  if = \"detect-declared-reviewers.run_review_ui\" }
    call review-db-schema { if = \"detect-declared-reviewers.run_review_db_schema\" }
  }",
        );
        assert!(messages(&wf, &["review-ui", "review-db-schema"]).is_empty());
    }

    #[test]
    fn an_enclosing_if_block_guards_a_call() {
        let wf = hook("  if detect-declared-reviewers.run_review_ui {\n    call review-ui\n  }");
        assert!(messages(&wf, &["review-ui"]).is_empty());
        let wf = hook(
            "  if detect-declared-reviewers.run_review_ui {\n    parallel {\n      call review-ui\n    }\n  }",
        );
        assert!(messages(&wf, &["review-ui"]).is_empty());
        // The guard ends with its block.
        let wf = hook(
            "  if detect-declared-reviewers.run_review_ui {\n    call review-ui\n  }\n  call review-b",
        );
        assert!(messages(&wf, &["review-ui"]).is_empty());
    }

    #[test]
    fn a_declared_reviewer_without_a_guarded_call_is_an_error() {
        for body in [
            "",
            "  call review-ui",
            "  unless detect-declared-reviewers.run_review_ui {\n    call review-ui\n  }",
            "  script detect-old { run = \"old.sh\" }\n  parallel {\n    call review-ui { if = \"detect-old.run_review_ui\" }\n  }",
        ] {
            let wf = hook(body);
            let errors = declared_reviewer_issues(
                &wf,
                &declared(&["review-ui"]),
                &ScriptExtensions::default(),
            );
            assert_eq!(errors.len(), 1, "{body}: {errors:?}");
            assert!(errors[0].message.contains("'review-ui' is declared"));
            assert!(errors[0].hint.as_deref().unwrap().contains(
                "call review-ui { retries = 1  if = \"detect-declared-reviewers.run_review_ui\" }"
            ));
        }
    }

    #[test]
    fn a_guarded_call_without_a_declaration_is_an_error() {
        let wf = hook(
            "  parallel {\n    call review-ui { if = \"detect-declared-reviewers.run_review_ui\" }\n  }",
        );
        let none: &[&str] = &[];
        for agents in [none, &["review-b"]] {
            let msgs = messages(&wf, agents);
            assert!(
                msgs.iter()
                    .any(|m| m.contains("'review-ui'") && m.contains("isn't declared")),
                "{msgs:?}"
            );
        }
    }

    #[test]
    fn another_reviewers_marker_is_one_error() {
        let wf = hook(
            "  parallel {
    call review-ui { if = \"detect-declared-reviewers.run_review_db\" }
    call review-db { if = \"detect-declared-reviewers.run_review_db\" }
  }",
        );
        let msgs = messages(&wf, &["review-ui", "review-db"]);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert!(msgs[0].contains("'review-ui'"), "{msgs:?}");
        assert!(msgs[0].contains("isn't its own marker"), "{msgs:?}");
    }

    #[test]
    fn a_renamed_detect_step_is_recognised_by_its_script() {
        let wf = parse(
            HOOK_WORKFLOW,
            "  script which { run = \".conductor/scripts/detect-declared-reviewers.sh\" }
  parallel {
    call review-ui { if = \"which.run_review_ui\" }
  }",
        );
        assert!(messages(&wf, &["review-ui"]).is_empty());
        assert_eq!(messages(&wf, &[]).len(), 1);
        let msgs = messages(&wf, &["review-ui", "review-b"]);
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert!(msgs[0].contains("'which.run_review_b'"), "{msgs:?}");
    }

    #[test]
    fn the_detect_step_is_recognised_by_its_script_without_an_ending() {
        let wf = parse(
            HOOK_WORKFLOW,
            "  script which { run = \".conductor/scripts/detect-declared-reviewers\" }
  parallel {
    call review-ui { if = \"which.run_review_ui\" }
  }",
        );
        assert!(messages(&wf, &["review-ui"]).is_empty());
        assert_eq!(messages(&wf, &[]).len(), 1);
    }

    #[test]
    fn runs_detect_script_matches_any_one_script_ending() {
        let default = ScriptExtensions::default();
        for run in [
            ".conductor/scripts/detect-declared-reviewers",
            ".conductor/scripts/detect-declared-reviewers.sh",
            ".conductor/scripts/detect-declared-reviewers.py",
        ] {
            assert!(runs_detect_script(run, &default), "{run}");
        }
        for run in [
            ".conductor/scripts/detect-declared-reviewers.sh.bak",
            ".conductor/scripts/detect-declared-reviewers.md",
            ".conductor/scripts/detect-other.sh",
        ] {
            assert!(!runs_detect_script(run, &default), "{run}");
        }
        // An ending the repo adds counts only with the key.
        let run = ".conductor/scripts/detect-declared-reviewers.kts";
        let kts = ScriptExtensions::with_extras(["kts"]).unwrap();
        assert!(runs_detect_script(run, &kts));
        assert!(!runs_detect_script(run, &default));
    }

    #[test]
    fn a_hook_without_the_feature_passes() {
        let wf = parse(HOOK_WORKFLOW, "  call review-always");
        assert!(messages(&wf, &[]).is_empty());
    }

    #[test]
    fn review_pr_reports_for_a_hook_outside_the_batch() {
        assert!(reports_on(HOOK_WORKFLOW, true));
        assert!(reports_on(REVIEW_WORKFLOW, false));
        assert!(!reports_on(REVIEW_WORKFLOW, true));
        assert!(!reports_on("ticket-to-pr", false));

        let review_pr = parse(REVIEW_WORKFLOW, "  call review-a");
        let run = |agents: &[&str],
                   found: std::result::Result<WorkflowDef, WorkflowLoadError>|
         -> Vec<String> {
            declared_reviewer_errors(
                &review_pr,
                Ok(declared(agents)),
                &|_| found.clone(),
                &ScriptExtensions::default(),
            )
            .into_iter()
            .map(|e| e.message)
            .collect()
        };
        let missing = || Err(WorkflowLoadError::NotFound("no".into()));
        let msgs = run(&["review-ui", "review-b"], missing());
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        assert!(msgs[0].contains("'review-ui'") && msgs[0].contains("no hook-reviewers"));
        assert!(run(&[], missing()).is_empty());
        assert_eq!(run(&["review-ui"], Ok(hook(""))).len(), 1);
        let broken = Err(WorkflowLoadError::Invalid("parse error".into()));
        assert!(run(&["review-ui"], broken).is_empty());
    }

    #[test]
    fn unreadable_declarations_are_an_error() {
        let errors = declared_reviewer_errors(
            &hook(""),
            Err("bad pipeline.toml".into()),
            &|_| Err(WorkflowLoadError::NotFound("no".into())),
            &ScriptExtensions::default(),
        );
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message, "bad pipeline.toml");
    }
}

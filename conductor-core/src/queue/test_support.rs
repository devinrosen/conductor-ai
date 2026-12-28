//! Test helpers shared by the queue's test modules.

use crate::error::Result;
use crate::queue::{IssueCloser, RetryAction, RetryPlan};

/// An [`IssueCloser`] for retries that never close an issue.
pub(crate) struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// Asserts that `plan` recommends going on where the run `run_id` paused (#4561): the command has
/// no `--from-step`, the API's option is a resume with no step, and the text is `description`.
/// Returns the API's option.
pub(crate) fn assert_recommends_going_on(
    plan: &RetryPlan,
    label: &str,
    run_id: &str,
    description: &str,
) -> runkon_queue::RetryOption {
    assert_eq!(
        plan.command(label),
        format!("conductor queue retry {label}")
    );
    let option = plan.recommended().unwrap();
    assert_eq!(option.action, RetryAction::Resume);
    assert_eq!(option.from_step, None);
    assert_eq!(option.description, description);
    let sent = option.option.clone().unwrap();
    assert_eq!(
        sent,
        runkon_queue::RetryOption::ResumeFrom {
            run_id: run_id.to_string(),
            step: None,
        }
    );
    sent
}

//! What a reaper records on a run whose driver is gone (#3855).

/// `error` of a run that the dead-parent reaper failed: its driver is gone, the run itself
/// didn't fail.
pub(crate) const DEAD_PARENT_MSG: &str =
    "parent agent run reached terminal state without completing the workflow";

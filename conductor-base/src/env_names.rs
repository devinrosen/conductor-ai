//! The names of the environment variables that tell a process which run, step and pool place it
//! belongs to. What sets them is in `conductor_core::workflow::step_env` and
//! `conductor_core::queue::pool_run`, which re-export them.

/// The id of the workflow run that a process's step belongs to.
pub const RUN_ID_ENV: &str = "CONDUCTOR_WORKFLOW_RUN_ID";

/// The name of the step that a process belongs to.
pub const STEP_ENV: &str = "CONDUCTOR_STEP";

/// The ids of the processes whose places a command runs under, separated by commas: set for the
/// command, so that one it wraps for the same pool doesn't wait for it.
pub const HOLDER_ENV: &str = "CONDUCTOR_POOL_HOLDER";

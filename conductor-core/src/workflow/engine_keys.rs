/// Conductor host-domain key constants for values injected into workflow runs.
///
/// Conductor owns and injects these keys; runkon-flow (the engine) treats
/// injected variables as opaque and does not reference these names.
pub const REPO_PATH: &str = "repo_path";
pub const WORKTREE_ID: &str = "worktree_id";
pub const TICKET_ID: &str = "ticket_id";
pub const REPO_ID: &str = "repo_id";

//! What verify needs from the code above this crate (#4710). The three answers come from
//! `.conductor/pipeline.toml`, which `conductor-core` reads, so the caller passes them in.

use std::path::Path;

use runkon_flow::dsl::ScriptExtensions;

use crate::pipeline::verify_config::VerifyConfig;

/// What the caller passes in. `conductor-core` fills it in for the rest of conductor.
#[derive(Debug, Clone, Copy)]
pub struct VerifyHost {
    /// The script endings the repo's `pipeline.toml` gives, or why it can't be read.
    pub script_extensions: fn(&Path) -> Result<ScriptExtensions, String>,
    /// Why the repo can't have the `checks_after_review` of the config; `None` when it can.
    pub after_review_problem: fn(&Path, &VerifyConfig) -> Option<String>,
    /// Whether the device stage may be left to the base branch (#4492), for the repo, its config
    /// file and the base.
    pub device_on_base: fn(&Path, &Path, &str) -> OnBase,
}

/// The answer of [`VerifyHost::device_on_base`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnBase {
    /// The device suites may be left to the base branch.
    pub on_base: bool,
    /// Why, in one sentence.
    pub reason: String,
    /// The commit the device suites last passed on for this PR, when known.
    pub passed_on: Option<String>,
    /// The text for the stage's note; empty unless `on_base`.
    pub note: String,
}

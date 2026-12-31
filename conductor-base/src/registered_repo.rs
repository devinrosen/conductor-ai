//! A registered repo as conductor reads it (#4708). A plain type: `conductor_core::repo::RepoManager`
//! reads and writes it, and `conductor_core::repo` re-exports it.

use serde::{Deserialize, Serialize};

#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub id: String,
    pub slug: String,
    pub local_path: String,
    pub remote_url: String,
    /// Effective default branch, resolved from per-repo `.conductor/config.toml`
    /// then global config. Not stored in DB — computed on load.
    pub default_branch: String,
    pub workspace_dir: String,
    pub created_at: String,
    /// Per-repo model from `.conductor/config.toml`. Not stored in DB — computed on load.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether agents are allowed to create issues in the issue tracker for this repo.
    pub allow_agent_issue_creation: bool,
    /// JSON-serialized per-repo runtime overrides (RFC 007). None means use global config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_overrides: Option<String>,
}

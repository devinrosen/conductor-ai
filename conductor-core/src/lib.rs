//! Conductor's domain logic. The basic modules under it are in `conductor-base`, and the code
//! behind `conductor pipeline verify` is in `conductor-verify`. This crate re-exports both.

pub use conductor_base::{
    disk, error, github, github_deps, new_id, notify_catalog, process_group, process_utils,
    queue_settings, refusals, registered_repo, text_util, ticket_input, watch_modes,
};
pub(crate) use conductor_base::{git, impl_sql_enum};

pub mod conductor;
pub use conductor::Conductor;

pub mod agent;
pub mod agent_config;
pub mod agent_runtime;
pub mod build_info;
#[cfg(test)]
mod build_profile;
pub mod config;
pub mod db;
pub mod db_base;
pub mod github_app;
pub(crate) mod graph;
pub mod hooks;
pub mod idle;
pub mod infer;
pub mod issue_source;
pub mod jira_acli;
pub(crate) mod jira_adf;
pub mod keep_awake;
pub mod milestones;
pub mod models;
pub mod needs_you;
pub mod notify;
pub mod pipeline;
pub(crate) mod private_file;
pub mod private_names;
pub mod process_registry;
pub mod prompt_config;
pub mod push_devices;
pub mod push_dispatch;
pub mod queue;
pub mod repo;
pub mod runtime;
pub mod schema_config;
pub mod server_keys;
pub mod server_remotes;
pub mod server_service;
pub mod server_token;
pub mod session;
pub mod settings_schema;
pub mod statusline;
pub mod ticket_source;
pub mod tickets;
#[cfg(test)]
mod tool_versions;
pub mod usage;
pub mod waits;
pub mod workflow;
pub mod workflow_config;
pub mod workflow_ephemeral;
pub mod workflow_template;
pub mod worktree;

#[cfg(any(test, feature = "test-helpers"))]
pub mod test_helpers;

#[cfg(test)]
crate::isolate_test_home!();

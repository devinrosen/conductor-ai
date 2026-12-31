/// Implements `rusqlite::types::ToSql` and `rusqlite::types::FromSql` for an
/// enum that already implements `std::fmt::Display` and `std::str::FromStr<Err = String>`.
macro_rules! impl_sql_enum {
    ($Type:ty) => {
        impl rusqlite::types::ToSql for $Type {
            fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
                Ok(rusqlite::types::ToSqlOutput::from(self.to_string()))
            }
        }

        impl rusqlite::types::FromSql for $Type {
            fn column_result(
                value: rusqlite::types::ValueRef<'_>,
            ) -> rusqlite::types::FromSqlResult<Self> {
                let s = String::column_result(value)?;
                s.parse().map_err(|e: String| {
                    rusqlite::types::FromSqlError::Other(Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        e,
                    )))
                })
            }
        }
    };
}

pub(crate) use impl_sql_enum;

pub mod conductor;
pub use conductor::Conductor;

pub mod agent;
pub mod agent_config;
pub mod agent_runtime;
pub mod build_info;
#[cfg(test)]
mod build_profile;
pub mod config;
#[path = "db_open.rs"]
pub mod db;
#[path = "db/mod.rs"]
pub mod db_base;
pub mod disk;
pub mod error;
pub(crate) mod git;
pub mod github;
pub mod github_app;
pub mod github_deps;
pub(crate) mod graph;
pub mod hooks;
pub mod idle;
pub mod infer;
pub mod issue_source;
pub mod jira_acli;
pub(crate) mod jira_adf;
pub mod keep_awake;
#[cfg(test)]
mod layers;
pub mod milestones;
pub mod models;
pub mod needs_you;
pub mod notify;
pub mod notify_catalog;
pub mod pipeline;
pub mod private_names;
pub mod process_group;
pub mod process_registry;
pub mod process_utils;
pub mod prompt_config;
pub mod push_devices;
pub mod push_dispatch;
pub mod queue;
pub mod queue_settings;
pub mod refusals;
pub mod registered_repo;
pub mod repo;
pub(crate) mod retry;
pub mod runtime;
pub mod schema_config;
pub mod server_keys;
pub mod server_service;
pub mod server_token;
pub mod session;
pub mod settings_schema;
pub mod statusline;
pub mod text_util;
pub mod ticket_input;
pub mod ticket_source;
pub mod tickets;
#[cfg(test)]
mod tool_versions;
pub mod usage;
pub mod waits;
pub mod watch_modes;
pub mod workflow;
pub mod workflow_config;
pub mod workflow_ephemeral;
pub mod workflow_template;
pub mod worktree;

/// Generate a new ULID-based unique ID string.
///
/// Uses a thread-local monotonic generator so IDs created within the
/// same millisecond are guaranteed to sort in creation order.
pub fn new_id() -> String {
    use std::cell::RefCell;
    thread_local! {
        static GEN: RefCell<ulid::Generator> = const { RefCell::new(ulid::Generator::new()) };
    }
    GEN.with(|g| {
        g.borrow_mut()
            .generate()
            .unwrap_or_else(|_| ulid::Ulid::new())
            .to_string()
    })
}

#[cfg(any(test, feature = "test-helpers"))]
pub mod test_helpers;

#[cfg(test)]
crate::isolate_test_home!();

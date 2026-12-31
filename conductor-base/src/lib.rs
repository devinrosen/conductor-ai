//! The basic modules that all of conductor stands on: errors, settings, the database, git, GitHub
//! and the small types they share. They know nothing of conductor's domain code, which is in
//! `conductor-core`. That crate re-exports them, so the rest of conductor uses them as
//! `conductor_core::…` and doesn't depend on this one.

/// Implements `rusqlite::types::ToSql` and `rusqlite::types::FromSql` for an
/// enum that already implements `std::fmt::Display` and `std::str::FromStr<Err = String>`.
#[doc(hidden)]
#[macro_export]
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

pub mod config;
#[cfg(any(test, feature = "test-helpers"))]
mod db;
pub mod db_base;
pub mod disk;
pub mod env_names;
pub mod error;
pub mod git;
pub mod github;
pub mod github_deps;
pub mod notify_catalog;
pub mod private_names;
pub mod process_group;
pub mod process_utils;
pub mod queue_settings;
pub mod refusals;
pub mod registered_repo;
pub mod retry;
pub mod text_util;
pub mod ticket_input;
pub mod watch_modes;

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

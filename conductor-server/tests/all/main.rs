//! The integration tests of `conductor-server`, one program so that an edit in conductor-core
//! links it once (#4707). A new test file is a module here. A file whose tests need a process of
//! their own under plain `cargo test` goes in `tests/` instead, with the reason in its header
//! comment, as `milestones.rs` and `queue_without_github.rs` do.

#[path = "../common/mod.rs"]
mod common;

mod api_tests;
mod pools;
mod pull_request;
mod queue_contract;
mod queued_releases;
mod recap_statements;
mod recorded_changes;
mod releases_milestone;
mod replaced_by;
mod repos;
mod statement_counts;
mod worktrees;

conductor_core::isolate_test_home!();

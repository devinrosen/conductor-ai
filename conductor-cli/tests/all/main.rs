//! The integration tests of `conductor-cli`, one program so that an edit in conductor-core links
//! it once (#4707). A new test file is a module here. A file whose tests need a process of their
//! own under plain `cargo test` goes in `tests/` instead, with the reason in its header comment.

#[path = "../common/mod.rs"]
mod common;

mod cancel_script_step;
mod cli_tests;
mod create_issue;
mod database_gone;
mod mcp_swap;
mod pause_run;
mod plugin_tests;
mod pool_run;
mod queue_contract;
mod queue_release;
mod script_progress;
mod script_wait;
mod server;
mod server_remote;
mod setup_tests;
mod statusline;
mod verify_events;

conductor_core::isolate_test_home!();

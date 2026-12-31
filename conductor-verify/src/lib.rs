//! The code behind `conductor pipeline verify`: the parser of `.conductor/verify.toml`, the plan of
//! what a change needs checked, and the runner of the checks. It stands on `conductor-base` and
//! knows nothing of `conductor-core`: what it needs from there, the caller passes in as a
//! [`VerifyHost`](pipeline::verify_run::host::VerifyHost). `conductor-core` re-exports the modules
//! under `conductor_core::pipeline`, so the rest of conductor doesn't depend on this crate.

pub mod pipeline;

#[cfg(test)]
conductor_base::isolate_test_home!();

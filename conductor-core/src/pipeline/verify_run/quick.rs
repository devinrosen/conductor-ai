//! `conductor pipeline quick-check`, from `conductor-verify`: the module's docs are there.

pub use conductor_verify::pipeline::verify_run::quick::*;

use super::{base, VerifyOptions, HOST};

/// Run the quick check of the change since `since`. Of `opts` it reads the repo, the config, the
/// base and the compute places.
pub fn run_quick(opts: &VerifyOptions, since: &str) -> QuickOutcome {
    base::quick::run_quick(&HOST, opts, since)
}

#[cfg(test)]
mod tests;

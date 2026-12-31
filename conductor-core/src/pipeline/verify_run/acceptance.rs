//! `conductor pipeline acceptance-checks`, from `conductor-verify`: the module's docs are there.

pub use conductor_verify::pipeline::verify_run::acceptance::*;

use super::{base, HOST};

/// Run the acceptance checks as `opts` asks.
pub fn run_acceptance(opts: &AcceptanceOptions) -> AcceptanceOutcome {
    base::acceptance::run_acceptance(&HOST, opts)
}

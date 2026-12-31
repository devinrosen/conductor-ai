//! `conductor pipeline verify`, from `conductor-verify`: the module's docs are there. That crate
//! doesn't know `pipeline.toml`, so [`run_verify`], [`record_result`], [`quick::run_quick`] and
//! [`acceptance::run_acceptance`] here give it the answers that need the file ([`VerifyHost`]).

use std::path::Path;

pub use conductor_verify::pipeline::verify_run::*;

use conductor_verify::pipeline::verify_run as base;
use conductor_verify::pipeline::verify_run::host::{OnBase, VerifyHost};

use super::verify_config::Stage;
use super::{after_review, device_on_base, script_extensions};

pub mod acceptance;
pub mod quick;

/// What `conductor-verify` needs from this crate.
const HOST: VerifyHost = VerifyHost {
    script_extensions: |repo| {
        script_extensions::script_extensions(repo, repo).map_err(|e| e.to_string())
    },
    after_review_problem: after_review::after_review_problem,
    device_on_base: left_to_base,
};

/// merge-prepared's question (#4594): check-proof has read the step's answer by the time verify
/// asks.
fn left_to_base(repo: &Path, config: &Path, base: &str) -> OnBase {
    let device_on_base::Decision {
        on_base,
        reason,
        passed_on,
        note,
        // Not needed by verify; named so a new field of `Decision` fails to compile here.
        merges_between_runs: _,
        runs_only_at_release: _,
        base_pattern: _,
    } = device_on_base::decide(repo, config, base, device_on_base::Question::MergePrepared);
    OnBase {
        on_base,
        reason,
        passed_on,
        note,
    }
}

/// The script `name` a step runs in `repo`: see
/// `conductor_verify::pipeline::verify_run::schema::find_script`.
pub fn find_script(name: &str, repo: &Path) -> Result<schema::ScriptSource, String> {
    schema::find_script(&HOST, name, repo)
}

/// Run verify as `opts` asks.
pub fn run_verify(opts: &VerifyOptions) -> VerifyOutcome {
    base::run_verify(&HOST, opts)
}

/// Check a verify result against the schema and, with `record`, keep it as `want`'s result for
/// HEAD: see `conductor_verify::pipeline::verify_run::record_result`.
pub fn record_result(
    root: &Path,
    input: &str,
    want: Option<Stage>,
    step: Option<&str>,
    record: bool,
) -> Result<Vec<String>, String> {
    base::record_result(&HOST, root, input, want, step, record)
}

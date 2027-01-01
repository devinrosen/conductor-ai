#![allow(unused_imports)]

mod brief_prior_contexts;
#[cfg(unix)]
mod cap_retry;
#[cfg(unix)]
mod ci_at_approval;
pub(super) mod common;
#[cfg(unix)]
mod device_at_approval;
#[cfg(unix)]
mod fix_ci;
mod gates;
#[cfg(unix)]
mod hooks;
#[cfg(unix)]
mod long_tool_calls;
mod manager;
mod output;
#[cfg(unix)]
mod output_correction_cost;
#[cfg(unix)]
mod outside_runs;
#[cfg(unix)]
mod pending_runs;
#[cfg(unix)]
mod pipeline_base;
#[cfg(unix)]
mod pipeline_markers;
#[cfg(unix)]
mod replaceable_verify;
mod resumption;
#[cfg(unix)]
mod signal_end;
mod smoke;
#[cfg(unix)]
mod staged_verify;
#[cfg(unix)]
mod step_env;
#[cfg(unix)]
mod stop;
#[cfg(unix)]
mod turn_limit;
mod types;
#[cfg(unix)]
mod unset_child_inputs;

pub(super) fn completed_keys_from_steps(
    steps: &[WorkflowRunStep],
) -> std::collections::HashSet<StepKey> {
    steps
        .iter()
        .filter(|s| s.status == WorkflowStepStatus::Completed)
        .map(|s| (s.step_name.clone(), s.iteration as u32))
        .collect()
}
pub(super) use super::output::parse_flow_output;
pub(super) use super::prompt_builder::substitute_variables;
pub(super) use super::types::{StepKey, WorkflowResumeInput};
pub(super) use super::*;
pub(super) use super::{WorkflowRunStatus, WorkflowStepStatus};
pub(super) use crate::config::Config;
pub(super) use crate::test_helpers::TestDb;
pub(super) use crate::workflow::{
    ContextEntry, GateType, StepResult, WorkflowExecConfig, WorkflowRun, WorkflowRunStep,
};
pub(super) use common::*;
pub(super) use runkon_flow_executors::output::interpret_agent_output;
pub(super) use std::collections::HashMap;

/// A run's status as stored, for tests (shared by the smoke tests, #3292).
pub(crate) fn run_status_of(conn: &rusqlite::Connection, run_id: &str) -> Option<String> {
    crate::workflow::get_workflow_run_status(conn, run_id).expect("read run status")
}

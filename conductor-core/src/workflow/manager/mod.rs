//! Conductor-core workflow manager helpers.
//!
//! ## Trait-vs-helper boundary
//!
//! Methods on runkon's store traits (`runkon_flow::traits::persistence`: `RunStore`,
//! `StepStore`, `FanOutStore`, `LeaseStore` and `GateDecisionStore`, whose union is
//! `WorkflowPersistence`) are the canonical engine-facing write path. The helpers
//! in this module (`steps`, `lifecycle`, `recovery`, …) are the
//! conductor-core API-layer write path: they own raw `&Connection` and write
//! directly to SQLite for operations that originate *above* the engine (UI
//! approvals, metric flushes from the action executor, background recovery).
//!
//! Do not call the raw-SQL helpers from inside `runkon-flow` code — use the
//! trait methods there. Do not add new raw-SQL helpers here for operations
//! that should be engine-facing — extend the trait instead.
pub(crate) mod definitions;
pub(crate) mod failure_chain;
pub(crate) mod fan_out;
pub(crate) mod gate_plan;
mod helpers;
pub(crate) mod lease;
pub(crate) mod lifecycle;
pub(crate) mod place;
pub(crate) mod queries;
pub(crate) mod recovery;
pub(crate) mod steps;
pub(crate) mod takeover;
pub(crate) mod usage_resume;
pub(crate) mod wait;

#[cfg(test)]
mod pull_request_tests;
#[cfg(test)]
mod releases_milestone_tests;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub(super) use helpers::{
    parse_script_wait, parse_step_progress, row_to_workflow_run, row_to_workflow_step,
};

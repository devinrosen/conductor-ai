//! What work waits on, classified by who has to act (#3922).
//!
//! A [`Wait`] is either a [`PersonRequest`] (a person has to answer: approve a plan, sign
//! off a merge, reply to a question) or a [`ResourceWait`] (the work waits on something
//! that frees up by itself: the usage window, a runner slot, a merge, a blocking ticket, a
//! PR's checks). A third kind, a request to an agent, is reserved and not built.
//!
//! Sources implement [`WaitSource`], and [`collect_waits`] gathers their waits into one
//! list, person requests oldest first. [`classify_gate`] is the one mapping from a waiting
//! gate to its kind. [`GateSource`] reports the gates on runs outside the queue that wait for
//! a person, [`ScriptWaitSource`] their script steps that wait for one (#4616),
//! [`SessionPermissionSource`] Claude sessions' permission requests, [`FailedRunSource`] the runs outside the
//! queue that failed and that nobody has dealt with (#4637), and
//! `person_request_for_run` (test-only since #4495) what a person is asked about one run.
//!
//! Resource waits (#3929): [`admission_hold`] and [`run_usage_limit`] are the usage rules that
//! queue items and runs share, [`run_wait`] puts a person request before a resource, and
//! `crate::queue::RunPage` works out what holds one run, from the queue lanes.
//!
//! The types use plain strings for ids and times. The pieces that read the queue or a run
//! (`usage_hold`'s two rules, `run_request`, the gate, permission and failed run sources) depend on other
//! conductor types, so only `types`, `gate_kind` and `source` are candidates to move into a
//! runkon crate.
//!
//! Who may act on a request (#3941): [`Eligible`] (person, agent or either) is generic, and
//! each [`PersonRequest`] carries one in `who`. [`who_may_act`], in `who`, is conductor's: the
//! one function that sets it from the request's kind, with every kind `Person` for now.

mod failed_run;
pub(crate) mod gate_kind;
mod run_gate;
#[cfg(test)]
mod run_request;
mod script_wait;
mod session_permission;
mod source;
mod types;
mod usage_hold;
mod who;

pub use failed_run::FailedRunSource;
pub use gate_kind::{
    classify_gate, classify_waiting_gate, person_kind_of_gate, GateFacts, GateWait,
};
#[cfg(test)]
pub(crate) use run_gate::test_support;
pub(crate) use run_gate::tree_gate_request;
pub use run_gate::GateSource;
pub(crate) use run_gate::{gate_waits, root_run_id, root_run_ids};
#[cfg(test)]
pub use run_request::{person_request_for_run, person_request_for_run_with};
pub use script_wait::ScriptWaitSource;
pub(crate) use script_wait::{script_wait_request, script_waits_outside};
pub(crate) use session_permission::first_requests_in_trees;
pub use session_permission::SessionPermissionSource;
pub use source::{collect_waits, try_collect_waits, WaitSource};
pub(crate) use types::named_pool;
pub use types::{
    parse_since, run_wait, waited_for, ActionKind, Claim, Claimant, Eligible, PersonRequest,
    PersonRequestGroup, PersonRequestKind, RequestAction, RequestGate, ResourceWait, Subject, Wait,
    PERMISSION_ASKS,
};
pub use usage_hold::{admission_hold, run_usage_limit};
pub use who::who_may_act;

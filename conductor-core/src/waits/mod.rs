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
//! a person, [`AgentQuestionSource`] the questions agents asked, and
//! [`person_request_for_run`] what a person is asked about one run.
//!
//! Resource waits (#3929): [`UsageHoldSource`] reports the runs outside the queue that the usage
//! limit holds, with the rules in [`admission_hold`] and [`run_usage_limit`] that queue items
//! share, and [`RunWaits`] works out what holds one run, from the queue lanes.
//!
//! The types use plain strings for ids and times and no other conductor types, so the
//! module can move into a runkon crate later.

mod agent_question;
mod gate_kind;
mod run_gate;
mod run_request;
mod run_wait;
mod source;
mod types;
mod usage_hold;

pub use agent_question::AgentQuestionSource;
pub use gate_kind::{
    classify_gate, classify_waiting_gate, person_kind_of_gate, GateFacts, GateWait,
};
#[cfg(test)]
pub(crate) use run_gate::test_support;
pub use run_gate::GateSource;
pub use run_request::person_request_for_run;
pub use run_wait::{run_wait, RunWaits};
pub use source::{collect_waits, WaitSource};
pub use types::{
    parse_since, waited_for, ActionKind, Claim, Claimant, PersonRequest, PersonRequestKind,
    RequestAction, ResourceWait, Subject, Wait,
};
pub use usage_hold::{admission_hold, run_usage_limit, UsageHoldSource};

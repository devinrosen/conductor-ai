//! What work waits on, classified by who has to act (#3922).
//!
//! A [`Wait`] is either a [`PersonRequest`] (a person has to answer: approve a plan, sign
//! off a merge, reply to a question) or a [`ResourceWait`] (the work waits on something
//! that frees up by itself: the usage window, a runner slot, a merge, a blocking ticket, a
//! PR's checks). A third kind, a request to an agent, is reserved and not built.
//!
//! Sources implement [`WaitSource`], and [`collect_waits`] gathers their waits into one
//! list, person requests oldest first. [`classify_gate`] is the one mapping from a waiting
//! gate to its kind.
//!
//! The types use plain strings for ids and times and no other conductor types, so the
//! module can move into a runkon crate later.

mod gate_kind;
mod source;
mod types;

pub use gate_kind::{classify_gate, classify_waiting_gate, GateFacts, GateWait};
pub use source::{collect_waits, WaitSource};
pub use types::{
    ActionKind, Claim, Claimant, PersonRequest, PersonRequestKind, RequestAction, ResourceWait,
    Subject, Wait,
};

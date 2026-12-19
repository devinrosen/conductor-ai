//! Conductor's queue on [runkon-queue](runkon_queue) (#4019 and #4020, parts 3 and 4 of #3915).
//!
//! Nothing here runs yet: the live queue is still `queue_items` and its runner (#4021 moves it).
//! This module says how the same data looks in runkon-queue, copies it there, and answers what
//! runkon's runner asks of its host with the live queue's rules.
//!
//! - [`item`]: the [`ConductorItem`] payload, the phases ([`phases`]) and the pools, with the
//!   pool each item merges in ([`item_merge_pool`]).
//! - [`mapping`]: a queue item to runkon's and back, and a ticket's stored verdict to runkon's
//!   remembered result and back.
//! - [`migrate_queue_to_runkon`]: copies `queue_items` and `ticket_checks` into runkon's tables,
//!   through runkon-queue's public API. The old tables stay as they are.
//! - [`host`]: the [`ConductorQueueHost`], what each of runkon's questions answers for a ticket.
//! - [`passes`]: the [`QueueDriver`], which polls the runner and does what runkon doesn't ask
//!   about around each poll.
//! - [`launcher`]: the [`QueueLauncher`], the side effects of both, which `conductor-cli`
//!   implements and tests fake.

mod copy;
pub mod host;
#[cfg(test)]
mod host_tests;
pub mod item;
pub mod launcher;
pub mod mapping;
mod notices;
pub mod passes;
#[cfg(test)]
mod tests;

pub use copy::{migrate_queue_to_runkon, QueueCopyReport};
pub use host::ConductorQueueHost;
pub use item::{
    item_merge_pool, merge_pool, phases, plan, pool_specs, ticket_blockers, ConductorItem,
};
pub use launcher::{QueueLauncher, RunRequest};
pub use mapping::{from_remembered, from_runkon, to_remembered, RowFacts, TicketNames};
pub use passes::{ConductorRunner, DriverReport, QueueDriver};

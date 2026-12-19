//! Conductor's queue on [runkon-queue](runkon_queue) (#4019, part 3 of #3915).
//!
//! Nothing here runs yet: the live queue is still `queue_items` and its runner. This module
//! says how the same data looks in runkon-queue, and copies it there.
//!
//! - [`item`]: the [`ConductorItem`] payload, the phases ([`phases`]) and the pools, with the
//!   pool each item merges in ([`item_merge_pool`]).
//! - [`mapping`]: a queue item to runkon's and back, and a ticket's stored verdict to runkon's
//!   remembered result and back.
//! - [`migrate_queue_to_runkon`]: copies `queue_items` and `ticket_checks` into runkon's tables,
//!   through runkon-queue's public API. The old tables stay as they are.

mod copy;
pub mod item;
pub mod mapping;
#[cfg(test)]
mod tests;

pub use copy::{migrate_queue_to_runkon, QueueCopyReport};
pub use item::{
    item_merge_pool, merge_pool, phases, plan, pool_specs, ticket_blockers, ConductorItem,
};
pub use mapping::{from_remembered, from_runkon, to_remembered, RowFacts, TicketNames};

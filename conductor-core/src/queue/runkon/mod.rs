//! Conductor's queue on [runkon-queue](runkon_queue) (#3915): what conductor keeps in a queue
//! item, what runkon's runner asks of its host, and what conductor does around each poll.
//!
//! - [`item`]: the [`ConductorItem`] payload, the phases ([`phases`]) and the pools, with the
//!   pool each item merges in ([`item_merge_pool`]).
//! - [`mapping`]: a queue item to runkon's and back, and a ticket's stored verdict to runkon's
//!   remembered result and back.
//! - [`migrate_queue_to_runkon`]: copies the queue of 0.34 into runkon's tables once, at the
//!   first start after the upgrade. The old tables stay as they are.
//! - [`host`]: the [`ConductorQueueHost`], what each of runkon's questions answers for a ticket.
//! - [`passes`]: the [`QueueDriver`], which polls the runner and does what runkon doesn't ask
//!   about around each poll.
//! - [`run_loop`]: the queue runner, which drives the driver until it is told to stop.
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
pub(crate) mod pool_store;
pub(crate) mod run_loop;
#[cfg(test)]
mod tests;

pub(crate) use copy::{already_ran, prepare, refuse_while_old_runner_lives};
pub use copy::{migrate_queue_to_runkon, QueueCopyReport};
pub use host::ConductorQueueHost;
pub use item::{
    item_merge_pool, merge_pool, phases, plan, pool_specs, ticket_blockers, ConductorItem,
};
pub use launcher::{QueueLauncher, RunRequest};
pub use mapping::{from_remembered, from_runkon, to_remembered, RowFacts, TicketNames};
pub use passes::{ConductorRunner, DriverReport, QueueDriver};
pub use run_loop::{run_loop, LoopEnd};

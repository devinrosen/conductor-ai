//! Conductor's queue on [runkon-queue](runkon_queue) (#3915): what conductor keeps in a queue
//! item, what runkon's runner asks of its host, and what conductor does around each poll.
//!
//! - [`item`]: the [`ConductorItem`] payload, the phases ([`phases`]) and the pools, with the
//!   pool each item merges in ([`item_merge_pool`]).
//! - [`mapping`]: a queue item to runkon's and back, and a ticket's stored verdict to runkon's
//!   remembered result and back.
//! - [`host`]: the [`ConductorQueueHost`], what each of runkon's questions answers for a ticket.
//! - [`passes`]: the [`QueueDriver`], which polls the runner and does what runkon doesn't ask
//!   about around each poll.
//! - [`merged_cleanup`]: the cleanup of an item's worktree after its merge, on its own thread.
//! - [`release_watch`]: the GitHub lookups of the release watch, on their own thread.
//! - [`queued_releases`]: the runner starts and follows the queued releases (#4454).
//! - [`run_loop`]: the queue runner, which drives the driver until it is told to stop.
//! - [`branch_builds`]: when the driver builds conductor from a base branch, and what it holds
//!   while it does (#4752).
//! - [`launcher`]: the [`QueueLauncher`], the side effects of both, which `conductor-cli`
//!   implements and tests fake.

mod branch_builds;
mod handoff;
pub mod host;
#[cfg(test)]
mod host_tests;
pub mod item;
pub mod launcher;
pub mod mapping;
mod merged_cleanup;
mod notices;
pub mod passes;
pub(crate) mod pool_store;
mod queued_releases;
mod release_start;
mod release_watch;
pub(crate) mod run_loop;
#[cfg(test)]
mod tests;

pub use host::ConductorQueueHost;
pub use item::{
    item_merge_pool, merge_pool, phases, plan, pool_specs, ticket_blockers, ConductorItem,
};
pub use launcher::{QueueLauncher, ReleaseStart, ReleaseStartRequest, RunRequest};
pub use mapping::{from_remembered, from_runkon, to_remembered, RowFacts, TicketNames};
pub use passes::{ConductorRunner, DriverReport, QueueDriver};
pub use run_loop::{run_loop, LoopEnd};

//! The API server behind the iPhone app: the `/api` routes and live events. `conductor server
//! run` runs it ([`server::run`]).

pub mod api_docs;
pub mod auth;
pub mod checks;
pub mod db_events;
pub(crate) mod db_gone;
pub mod error;
pub(crate) mod error_shape;
pub mod events;
pub mod fallback;
pub mod milestone_sync;
pub mod notify;
pub mod openapi;
pub(crate) mod openapi_shapes;
pub mod origin;
pub mod own_conn;
pub mod pool_assignments;
pub mod pools;
pub mod push;
pub mod queue_routes;
pub mod reaper;
pub(crate) mod recorded;
pub mod repo_adds;
pub mod routes;
pub mod server;
pub mod state;
pub mod step_progress;
pub mod tailscale;
pub mod ticket_sync;
pub mod timings;

#[cfg(test)]
pub mod test_helpers;

#[cfg(test)]
conductor_core::isolate_test_home!();

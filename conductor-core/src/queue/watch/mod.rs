//! Watch modes and the repo's agent policy (#3999): what an agent may do with queue items.
//!
//! The owner picks the mode in force on a machine (`conductor queue watch-mode`, stored in the
//! database); the modes are the built-in `off`, `day` and `night` with the `[queue.watch_modes]`
//! tables of config.toml ([`modes`]). Each repo's `[queue.agent]` in the `.conductor/pipeline.toml`
//! of its registered checkout sets the most any mode may allow there, and a repo without one allows
//! agents nothing. An agent may do what both allow ([`authorize`]): a person is never limited.
//!
//! The queue runner enforces the cap on an item's cost while the mode lasts ([`cost_cap`]).
//!
//! Every `queue wait` is recorded ([`watchers`]), and a request a person is asked to answer is in
//! an agent's hands while an agent may act on it, watches it and hasn't left it (#4473,
//! [`hands`]). A person is told of what isn't, as the mode's `notify` says. Each request shows
//! whether an agent may answer it now, by the same check ([`agent_may`], #4514).

pub mod agent_may;
pub mod authorize;
pub mod cost_cap;
pub mod hands;
pub mod modes;
pub mod watchers;

use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::Connection;

/// What a gate asks, which a gate's [`AgentAction`] carries (#4514).
pub use crate::waits::gate_kind::{GateAsk, PersonGate};
pub use agent_may::{agent_may, agent_may_by_item, agent_may_by_item_or_empty, AgentMay};
pub use authorize::{authorize, decide, AgentAction, AgentRefusal, RefusedBy};
pub use hands::{handling_for, handling_in_mode, AgentHandling, HandlingReason};
pub(crate) use hands::{handling_with_items, KnownGateReasons};
pub use modes::{
    current_mode, parse_for, Fixes, GateKind, Limits, ModeOverride, NotifyMode, WatchModeStatus,
    WatchModeTable, WatchModes, OFF, OLD_FIX_KEYS,
};
pub use watchers::QueueWatch;

pub(crate) use modes::validate_watch_modes;

use super::actor::Caller;
use crate::error::Result;

/// Set the mode `name` (`off` ends any other), for `duration` when given, else until it is
/// changed. Only a person may: an agent's call is refused, and nothing changes.
pub fn set_watch_mode(
    conn: &Connection,
    modes: &WatchModes,
    name: &str,
    duration: Option<Duration>,
    caller: &Caller,
    now: DateTime<Utc>,
) -> Result<WatchModeStatus> {
    authorize(conn, caller, None, &AgentAction::SetMode, now)?;
    modes::store_mode(conn, modes, name, duration, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::error::ConductorError;
    use crate::queue::Actor;
    use crate::test_helpers::create_test_conn;

    #[test]
    fn an_agent_cant_set_the_mode_and_a_person_can() {
        let conn = create_test_conn();
        let config = Config::default();
        let modes = config.watch_modes();
        let now = Utc::now();
        for caller in [
            Caller::agent(&config),
            Caller::from_cli_env(Some(Actor::Person), Some("1"), &config),
            Caller::from_cli_env(None, Some("1"), &config),
        ] {
            let err = set_watch_mode(&conn, &modes, "night", None, &caller, now).unwrap_err();
            let ConductorError::QueueAgentRefused(refusal) = err else {
                panic!("{err}");
            };
            assert_eq!(refusal.by, RefusedBy::Person);
            assert_eq!(current_mode(&conn, &modes, now).unwrap().mode, OFF);
        }
        let person = Caller::from_cli_env(None, None, &config);
        let set = set_watch_mode(&conn, &modes, "night", None, &person, now).unwrap();
        assert_eq!(set.mode, "night");
    }
}

//! When an expired workflow lease can be trusted to mean "the engine is gone".
//!
//! A live engine renews `workflow_runs.lease_until` every
//! [`engine_lease_refresh_interval`]. While the machine sleeps every process
//! freezes, the refresh thread included, so on wake each lease is stale by the
//! whole sleep until the refresh thread runs again. A reader that treats that
//! single observation as a dead engine fails or cancels a live run
//! (#3504 for `workflow wait`, #3551 for the reapers).
//!
//! [`ExpiredLeases`] is the shared gate: an expired, non-NULL lease counts only
//! once the machine has been awake for [`lease_confirm_window`]. By then a live
//! engine has renewed its lease, so a lease that is still expired belongs to an
//! engine that stopped while the machine was running. The awake time comes from
//! the kernel ([`crate::process_utils::awake_for`]), so the gate needs no state
//! and works in one-shot CLI processes.

use std::time::Duration;

/// The engine's lease TTL in seconds. Conductor runs every workflow with
/// `WorkflowExecConfig::default()`, so this is the TTL actually in use.
pub(crate) fn engine_lease_ttl_secs() -> i64 {
    runkon_flow::types::WorkflowExecConfig::default()
        .lease_ttl_secs
        .max(1)
}

/// The engine's lease refresh interval. See [`engine_lease_ttl_secs`].
pub(crate) fn engine_lease_refresh_interval() -> Duration {
    runkon_flow::types::WorkflowExecConfig::default().lease_refresh_interval
}

/// How long an expired lease must be observed (`workflow wait`, #3504), or the
/// machine must have been awake (reapers, #3551), before the lease is
/// taken as proof the engine is gone: two refresh intervals plus slack.
pub(crate) fn lease_confirm_window() -> Duration {
    engine_lease_refresh_interval() * 2 + Duration::from_secs(5)
}

/// SQL condition: the run's lease is unset or expired. `datetime()` normalises
/// both the `YYYY-MM-DD HH:MM:SS` and RFC 3339 forms before comparing. Shared by
/// every reaper so they agree on whether a lease has expired. Use it
/// through [`ExpiredLeases::sql`] so the wake gate applies.
const LEASE_EXPIRED_SQL: &str = "(lease_until IS NULL OR datetime(lease_until) <= datetime('now'))";

/// Whether an expired, non-NULL lease may be treated as a dead engine right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExpiredLeases {
    /// The machine has been awake long enough for a live engine to have renewed
    /// its lease (or the platform reports no wake time): an expired lease means
    /// the engine is gone.
    Trusted,
    /// The machine woke less than [`lease_confirm_window`] ago: an expired lease
    /// may only mean the refresh thread hasn't run yet. Only runs that never
    /// held a lease (NULL) count as unowned.
    Deferred,
}

impl ExpiredLeases {
    /// The gate for a machine that has been awake for `awake` (`None`: unknown).
    pub(crate) fn for_awake(awake: Option<Duration>) -> Self {
        match awake {
            Some(d) if d < lease_confirm_window() => Self::Deferred,
            _ => Self::Trusted,
        }
    }

    /// The gate for this machine now, from the kernel's last-wake time.
    pub(crate) fn from_system() -> Self {
        let awake = crate::process_utils::awake_for();
        let gate = Self::for_awake(awake);
        if gate == Self::Deferred {
            tracing::info!(
                "machine woke {}s ago; not treating expired workflow leases as dead until it \
                 has been awake {}s (#3551)",
                awake.unwrap_or_default().as_secs(),
                lease_confirm_window().as_secs()
            );
        }
        gate
    }

    /// SQL condition: the run's lease is unset, or expired and trusted.
    ///
    /// The fragment uses an unqualified `lease_until`, so use it only where that
    /// column resolves to `workflow_runs`; use [`Self::sql_for`] under an alias.
    pub(crate) fn sql(self) -> &'static str {
        match self {
            Self::Trusted => LEASE_EXPIRED_SQL,
            Self::Deferred => "(lease_until IS NULL)",
        }
    }

    /// [`Self::sql`] with `lease_until` qualified by the table alias `alias`.
    pub(crate) fn sql_for(self, alias: &str) -> String {
        self.sql()
            .replace("lease_until", &format!("{alias}.lease_until"))
    }

    /// SQL condition on the `workflow_runs` row `alias`: a reaper may end it. Its lease is unset,
    /// or expired and trusted, and it isn't the queue runner's. That one resumes a run an engine
    /// owned (`owner_token` stays when the engine dies), one in `needs_resume`, and one suspended
    /// for a pool place, which has no engine.
    pub(crate) fn reapable_sql(self, alias: &str) -> String {
        format!(
            "({lease} AND {alias}.owner_token IS NULL AND {alias}.status <> 'needs_resume' \
              AND NOT ({alias}.status = 'waiting' AND COALESCE( \
                CASE WHEN json_valid({alias}.blocked_on) \
                  THEN json_extract({alias}.blocked_on, '$.type') END = 'resource', 0)))",
            lease = self.sql_for(alias)
        )
    }

    /// [`Self::reapable_sql`] with the lease compared against `now` instead of SQLite's clock.
    pub(crate) fn reapable_sql_at(self, alias: &str, now: chrono::DateTime<chrono::Utc>) -> String {
        self.reapable_sql(alias).replace(
            "datetime('now')",
            &format!("datetime('{}')", now.to_rfc3339()),
        )
    }
}

/// Fixtures shared by the lease-gate tests of the workflow manager and the agent
/// orphan reaper (#3551).
#[cfg(test)]
pub(crate) mod test_support {
    use super::ExpiredLeases;
    use rusqlite::{named_params, Connection};
    use std::time::Duration;

    /// A lease last renewed ~600s ago: expired by the whole sleep.
    pub(crate) const SLEPT_LEASE: &str = "datetime('now', '-570 seconds')";

    /// The runs no reaper may end, as what each is and the assignments that make a run one.
    pub(crate) const NOT_REAPABLE: [(&str, &str); 7] = [
        (
            "a live engine",
            "owner_token = 'engine', lease_until = datetime('now', '+30 seconds')",
        ),
        (
            "a live engine that waits for a person",
            "status = 'waiting', owner_token = 'engine', \
             lease_until = datetime('now', '+30 seconds'), \
             blocked_on = '{\"type\":\"person\",\"gate_name\":\"g\"}'",
        ),
        (
            "a dead engine",
            "owner_token = 'engine', lease_until = datetime('now', '-570 seconds')",
        ),
        (
            "an engine that died waiting for a person",
            "status = 'waiting', owner_token = 'engine', \
             lease_until = datetime('now', '-570 seconds'), \
             blocked_on = '{\"type\":\"person\",\"gate_name\":\"g\"}'",
        ),
        ("flagged for a resume", "status = 'needs_resume'"),
        (
            "suspended for a pool place",
            "status = 'waiting', \
             blocked_on = '{\"type\":\"resource\",\"run_id\":\"r\",\"pool\":\"agent\",\"step\":\"s\"}'",
        ),
        (
            "a resume whose engine hasn't started",
            "lease_until = datetime('now', '+60 seconds')",
        ),
    ];

    /// Check that `reap` leaves every kind of [`NOT_REAPABLE`] run as it is, and ends the run
    /// `seed` makes once it is none of them. `seed` returns the run's id.
    pub(crate) fn assert_reaps_only_what_is_its_own(
        seed: impl Fn(&Connection) -> String,
        reap: impl Fn(&Connection) -> usize,
    ) {
        assert_reaps_only_its_own("now", seed, reap);
    }

    /// [`assert_reaps_only_what_is_its_own`] for a `reap` that takes the time: the leases are set
    /// around `now` instead of around SQLite's clock.
    pub(crate) fn assert_reaps_only_what_is_its_own_at(
        now: chrono::DateTime<chrono::Utc>,
        seed: impl Fn(&Connection) -> String,
        reap: impl Fn(&Connection) -> usize,
    ) {
        assert_reaps_only_its_own(&now.to_rfc3339(), seed, reap);
    }

    fn assert_reaps_only_its_own(
        now: &str,
        seed: impl Fn(&Connection) -> String,
        reap: impl Fn(&Connection) -> usize,
    ) {
        for (kind, assignments) in NOT_REAPABLE {
            let assignments = assignments.replace("'now'", &format!("'{now}'"));
            let conn = crate::test_helpers::setup_db();
            let run = seed(&conn);
            conn.execute(
                &format!("UPDATE workflow_runs SET {assignments} WHERE id = ?1"),
                [&run],
            )
            .unwrap();
            let before = get_run_status(&conn, &run);
            assert_eq!(reap(&conn), 0, "{kind}");
            assert_eq!(get_run_status(&conn, &run), before, "{kind}");
        }
        let conn = crate::test_helpers::setup_db();
        let run = seed(&conn);
        let before = get_run_status(&conn, &run);
        assert_eq!(reap(&conn), 1, "a run nobody owns");
        assert_ne!(get_run_status(&conn, &run), before, "a run nobody owns");
    }

    /// The gate one second after a wake.
    pub(crate) fn just_woke() -> ExpiredLeases {
        ExpiredLeases::for_awake(Some(Duration::from_secs(1)))
    }

    /// The gate once the machine has been awake past the confirmation window.
    pub(crate) fn long_awake() -> ExpiredLeases {
        ExpiredLeases::for_awake(Some(Duration::from_secs(60)))
    }

    /// Set a workflow run's `lease_until` to the SQL expression `lease_expr`.
    pub(crate) fn set_lease(conn: &Connection, run_id: &str, lease_expr: &str) {
        conn.execute(
            &format!("UPDATE workflow_runs SET lease_until = {lease_expr} WHERE id = :id"),
            named_params! { ":id": run_id },
        )
        .unwrap();
    }

    /// Assert that runkon can read the run's `lease_until`, and that the lease was
    /// written at `now` to last `secs` seconds. Leases are stored to the second.
    pub(crate) fn assert_lease_lasts(
        conn: &Connection,
        run_id: &str,
        secs: i64,
        now: chrono::DateTime<chrono::Utc>,
    ) {
        use chrono::SubsecRound;
        let run = crate::workflow::get_workflow_run(conn, run_id)
            .unwrap()
            .unwrap();
        let stored = run.lease_until.as_deref().expect("the run has a lease");
        let until = runkon_flow::types::WorkflowRun::parse_stored_time(stored)
            .unwrap_or_else(|| panic!("runkon can't read lease_until '{stored}'"));
        assert_eq!(
            until,
            now.trunc_subsecs(0) + chrono::Duration::seconds(secs),
            "lease_until '{stored}' isn't {secs}s after {now}"
        );
    }

    pub(crate) fn get_run_status(conn: &Connection, run_id: &str) -> String {
        conn.query_row(
            "SELECT status FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| r.get("status"),
        )
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    #[test]
    fn confirm_window_exceeds_refresh_interval() {
        assert!(lease_confirm_window() > engine_lease_refresh_interval());
    }

    #[test]
    fn just_woke_defers() {
        assert_eq!(
            ExpiredLeases::for_awake(Some(Duration::from_secs(1))),
            ExpiredLeases::Deferred
        );
    }

    #[test]
    fn long_awake_trusts() {
        assert_eq!(
            ExpiredLeases::for_awake(Some(Duration::from_secs(600))),
            ExpiredLeases::Trusted
        );
        assert_eq!(
            ExpiredLeases::for_awake(Some(lease_confirm_window())),
            ExpiredLeases::Trusted
        );
    }

    #[test]
    fn unknown_awake_time_trusts() {
        assert_eq!(ExpiredLeases::for_awake(None), ExpiredLeases::Trusted);
    }

    #[test]
    fn deferred_sql_matches_only_null_leases() {
        assert_eq!(ExpiredLeases::Deferred.sql(), "(lease_until IS NULL)");
        assert!(ExpiredLeases::Trusted
            .sql()
            .contains("datetime(lease_until)"));
    }

    /// A wait that can't be read isn't a wait for a pool place, and is no SQL error.
    #[test]
    fn a_wait_that_cant_be_read_is_reapable() {
        let conn = Connection::open_in_memory().unwrap();
        let reapable = |blocked_on: &str| -> bool {
            conn.query_row(
                &format!(
                    "SELECT {} FROM (SELECT NULL AS lease_until, NULL AS owner_token, \
                     'waiting' AS status, ?1 AS blocked_on) r",
                    ExpiredLeases::Trusted.reapable_sql("r")
                ),
                [blocked_on],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(reapable("not-json{"));
        assert!(reapable(r#"{"type":"person"}"#));
        assert!(!reapable(r#"{"type":"resource"}"#));
    }

    #[test]
    fn sql_for_qualifies_every_column_reference() {
        let s = ExpiredLeases::Trusted.sql_for("wr");
        assert_eq!(
            s,
            "(wr.lease_until IS NULL OR datetime(wr.lease_until) <= datetime('now'))"
        );
        assert_eq!(
            ExpiredLeases::Deferred.sql_for("wr"),
            "(wr.lease_until IS NULL)"
        );
    }
}

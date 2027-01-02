//! Database-driven detection of feedback requests, waiting gates and queue changes.
//!
//! Feedback requests and gate steps are written to SQLite by other processes (headless agents,
//! MCP tools, the workflow engine, the session hook) and never reach the in-process
//! [`EventBus`](crate::events::EventBus). The server polls the database and emits the
//! matching bus events, which drive SSE. The same tick fires the
//! `feedback.requested` and `gate.waiting` hooks, through the notifier the TUI also uses.
//!
//! Dedup is two-layered: an in-memory set avoids a DB write per pending item per tick, and
//! `notification_log` (under `web_event.*` keys) makes it survive restarts. Hooks claim
//! their own keys, shared with the TUI, so neither delivery suppresses the other.
//!
//! The milestone queue is changed by its runner, the CLI and the MCP server. [`QueueWatcher`]
//! compares it with the previous tick, in memory only: a client that connects fetches the queue
//! anyway. [`PoolKeeper`] does the same for the pools the workflows use, and for the running
//! steps in no pool (#4189). [`IdleWatcher`] says when an idle spell began or ended (#4044),
//! whichever process advanced it, and [`WorktreeWatcher`] when a worktree was created, deleted or
//! cleaned up (#4827).

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use conductor_core::agent::{AgentManager, FeedbackRequest};
use conductor_core::config::{Config, NotificationConfig};
use conductor_core::error::Result;
use conductor_core::notify::{
    is_recent, try_claim_notification, NotifyHooks, PendingNotifier, WaitingGate,
    NOTIFY_MAX_AGE_SECS,
};
use conductor_core::queue::assignments::{list_assignments, Assignment};
use conductor_core::queue::step_pools::unpooled_keys_now;
use conductor_core::queue::{self, outside, ItemFilter, QueueStatus};
use conductor_core::waits::{feedback_request_kind, person_kind_of_gate, PersonRequestKind};
use conductor_core::workflow::StepLimits;
use rusqlite::Connection;

use crate::events::ConductorEvent;

pub const WEB_FEEDBACK_EVENT_TYPE: &str = "web_event.feedback_requested";
pub const WEB_GATE_EVENT_TYPE: &str = "web_event.gate_waiting";

#[derive(Default)]
pub struct DbEventDetector {
    seen_feedback: HashSet<String>,
    seen_gates: HashSet<String>,
}

/// Claim each unseen item once and push an event for those that are newly claimed and recent.
///
/// `created_at` returns `None` when the item has no timestamp; such items fail open (treated as
/// recent). Afterwards `seen` is trimmed to the ids still present in `items`.
#[allow(clippy::too_many_arguments)]
fn collect_new<T>(
    conn: &Connection,
    seen: &mut HashSet<String>,
    items: &[T],
    event_type: &str,
    now: DateTime<Utc>,
    max_age: Duration,
    id_of: impl Fn(&T) -> &str,
    created_at: impl Fn(&T) -> Option<&str>,
    mut build: impl FnMut(&T) -> ConductorEvent,
    events: &mut Vec<ConductorEvent>,
) {
    for item in items {
        let id = id_of(item);
        if seen.contains(id) {
            continue;
        }
        match try_claim_notification(conn, id, event_type) {
            Ok(claimed) => {
                seen.insert(id.to_string());
                let recent = created_at(item).is_none_or(|t| is_recent(t, now, max_age));
                if claimed && recent {
                    events.push(build(item));
                }
            }
            Err(e) => {
                tracing::warn!(id = %id, event_type, "notification claim failed: {e}");
            }
        }
    }
    let current: HashSet<&str> = items.iter().map(&id_of).collect();
    seen.retain(|id| current.contains(id.as_str()));
}

/// What one tick reads: every pending feedback request, every waiting gate (for the bus's
/// `WorkflowGateWaiting` events) and the gates that wait for a person (for `gate.waiting`).
struct Pending {
    feedback: Vec<FeedbackRequest>,
    gates: Vec<WaitingGate>,
    person_gates: Vec<WaitingGate>,
}

fn list_pending(conn: &Connection) -> Result<Pending> {
    Ok(Pending {
        feedback: AgentManager::new(conn).list_all_pending_feedback_requests()?,
        gates: conductor_core::workflow::list_all_waiting_gate_steps(conn)?,
        person_gates: conductor_core::workflow::list_person_waiting_gates(conn)?,
    })
}

/// Run one tick for pending feedback requests and waiting gates: fire their hooks, and
/// return the events the caller should emit on the bus.
///
/// Both work from one listing but claim separate keys, so an item the TUI already announced
/// through hooks still gets its bus event. Hooks announce only the gates that wait for a
/// person; the bus gets every waiting gate, with no kind for one that waits on a resource.
pub fn poll_pending(
    detector: &mut DbEventDetector,
    notifier: &mut PendingNotifier,
    conn: &Connection,
    config: &NotificationConfig,
    hooks: NotifyHooks<'_>,
    now: DateTime<Utc>,
) -> Result<Vec<ConductorEvent>> {
    let p = list_pending(conn)?;
    notifier.poll(conn, config, hooks, now, &p.feedback, &p.person_gates);
    Ok(detector.poll_items(conn, now, &p.feedback, &p.gates))
}

impl DbEventDetector {
    /// List the pending items and return their new events. A test convenience over
    /// [`Self::poll_items`]; the server loop calls [`poll_pending`], which also fires hooks.
    #[cfg(test)]
    pub fn poll(&mut self, conn: &Connection, now: DateTime<Utc>) -> Result<Vec<ConductorEvent>> {
        let p = list_pending(conn)?;
        Ok(self.poll_items(conn, now, &p.feedback, &p.gates))
    }

    /// Return the events to emit on the bus for the items not yet announced there.
    fn poll_items(
        &mut self,
        conn: &Connection,
        now: DateTime<Utc>,
        feedback: &[FeedbackRequest],
        gates: &[WaitingGate],
    ) -> Vec<ConductorEvent> {
        let max_age = Duration::seconds(NOTIFY_MAX_AGE_SECS);
        let mut events = Vec::new();

        let mgr = AgentManager::new(conn);
        collect_new(
            conn,
            &mut self.seen_feedback,
            feedback,
            WEB_FEEDBACK_EVENT_TYPE,
            now,
            max_age,
            |r| r.id.as_str(),
            |r| Some(r.created_at.as_str()),
            |req| {
                // A run that can't be read gives a question's kind: the event still goes out.
                let (worktree_id, kind) = match mgr.get_run(&req.run_id) {
                    Ok(run) => (
                        run.as_ref()
                            .and_then(|r| r.worktree_id.clone())
                            .unwrap_or_default(),
                        run.as_ref()
                            .map(|r| feedback_request_kind(&r.runtime))
                            .unwrap_or(PersonRequestKind::Question),
                    ),
                    Err(e) => {
                        tracing::warn!(
                            run_id = %req.run_id,
                            feedback_id = %req.id,
                            "failed to resolve worktree for feedback request: {e}"
                        );
                        (String::new(), PersonRequestKind::Question)
                    }
                };
                ConductorEvent::FeedbackRequested {
                    run_id: req.run_id.clone(),
                    worktree_id,
                    feedback_id: req.id.clone(),
                    kind: kind.as_str().to_string(),
                }
            },
            &mut events,
        );

        collect_new(
            conn,
            &mut self.seen_gates,
            gates,
            WEB_GATE_EVENT_TYPE,
            now,
            max_age,
            |(s, _, _)| s.id.as_str(),
            |(s, _, _)| s.started_at.as_deref(),
            |(step, workflow_name, _)| ConductorEvent::WorkflowGateWaiting {
                run_id: step.workflow_run_id.clone(),
                step_id: step.id.clone(),
                kind: gate_kind(conn, step, workflow_name),
            },
            &mut events,
        );

        events
    }
}

/// The person request kind of a waiting gate, as `PersonRequestKind`'s tag; `None` for a gate
/// that waits on a resource. A classification that fails gives `gate`, as the wait model does
/// ([`person_kind_of_gate`]).
fn gate_kind(
    conn: &Connection,
    step: &conductor_core::workflow::WorkflowRunStep,
    workflow_name: &str,
) -> Option<String> {
    person_kind_of_gate(conn, step, workflow_name).map(|k| k.as_str().to_string())
}

/// Notices when what `GET /api/queue` returns has changed since the last poll.
#[derive(Default)]
pub struct QueueWatcher {
    last: Option<QueueStatus>,
    /// Kept between polls, so that step history isn't read on each one.
    limits: StepLimits,
}

impl QueueWatcher {
    /// The event to emit when the queue changed, whatever changed and however often. The first
    /// poll only records the queue, and a failed one keeps the last record. Nothing is stored.
    pub fn poll(&mut self, conn: &Connection, config: &Config) -> Result<Option<ConductorEvent>> {
        self.poll_at(conn, config, Utc::now())
    }

    /// [`Self::poll`], with the queue read at `now`.
    pub fn poll_at(
        &mut self,
        conn: &Connection,
        config: &Config,
        now: DateTime<Utc>,
    ) -> Result<Option<ConductorEvent>> {
        let mut read = queue::read_queue_at(conn, config, ItemFilter::Open, &mut self.limits, now)?;
        // What a script reports has an event of its own (#4123). Cleared before the status is made,
        // whose `display.detail` repeats it. Another running step is a change.
        for step in read
            .entries
            .iter_mut()
            .filter_map(|e| e.running_step.as_mut())
        {
            step.progress = None;
            step.last_output_at = None;
        }
        // How long a delayed step has taken moves on every poll (#4003). Zeroed before the status
        // is made, whose `display.detail` repeats the delay's description with its minutes (#4443).
        // Its level, its step and its limit stay, and a change in them is one.
        for delay in read
            .entries
            .iter_mut()
            .filter_map(|e| e.delayed_step.as_mut())
        {
            delay.elapsed_ms = 0;
            if let Some(change) = &mut delay.last_change {
                change.age_ms = 0;
            }
        }
        let mut status = QueueStatus::new(&read.entries, &read.runner?);
        // It moves on every poll of a live runner; `running` says when it gets too old.
        status.runner.heartbeat_at = None;
        // So does the time of a pending stop, which is the runner's last heartbeat.
        status.runner.stop_requested_at = status.runner.stop_requested_at.map(|_| String::new());
        // And the delay's times and its description, which `display.detail` repeats (#4003). The
        // times are zero already; the last change's time is the event's own and moves with it.
        for delay in status
            .items
            .iter_mut()
            .filter_map(|i| i.delayed_step.as_mut())
        {
            delay.elapsed_secs = 0;
            delay.last_change_at = None;
            delay.last_change_secs = None;
            delay.description.clear();
        }
        // The other process that serves pools has a heartbeat of its own.
        if let Some(server) = &mut status.runner.outside_runner {
            server.heartbeat_at = String::new();
        }
        // The runner's renewal of its claim on a running item moves the item's `updated_at`
        // every 10 s, and nothing else in it (#4569). A real change moves another field too.
        for item in &mut status.items {
            item.updated_at = String::new();
        }
        let changed = self.last.as_ref().is_some_and(|last| *last != status);
        self.last = Some(status);
        Ok(changed.then_some(ConductorEvent::QueueChanged {}))
    }
}

/// Says when an idle spell began or ended (#4044): `idle_changed`, once for each, and not when
/// only the reason changes. It compares the stored spell's `since` with the one it saw last, so
/// a spell the TUI opened or closed counts too.
#[derive(Default)]
pub struct IdleWatcher {
    last: Option<Option<String>>,
}

impl IdleWatcher {
    /// The event to emit after this tick's `change` of the spell, made by this process. The
    /// first poll only records the spell, unless this process opened or closed it.
    pub fn poll(
        &mut self,
        conn: &Connection,
        change: &conductor_core::idle::SpellChange,
    ) -> Result<Option<ConductorEvent>> {
        let since = conductor_core::idle::read_spell(conn)?.since;
        let changed = self.last.as_ref().is_some_and(|last| *last != since);
        self.last = Some(since);
        let here = !matches!(change, conductor_core::idle::SpellChange::None);
        Ok((changed || here).then_some(ConductorEvent::IdleChanged {}))
    }
}

/// Says when a worktree was created, deleted, cleaned up or purged, by any process (#4827):
/// `worktrees_changed`, once for each tick that saw a change. It compares a fingerprint of the
/// `worktrees` table with the one it saw last: the number of rows and of active ones, and the
/// newest creation and completion. It is the only sender of the event, so a delete over the API
/// gives it once too.
#[derive(Default)]
pub struct WorktreeWatcher {
    last: Option<WorktreesFingerprint>,
}

/// What [`WorktreeWatcher`] compares.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreesFingerprint {
    rows: i64,
    active: i64,
    newest_created: Option<String>,
    newest_completed: Option<String>,
}

impl WorktreeWatcher {
    /// The event to emit when the worktrees changed since the last poll. The first poll only
    /// records them.
    pub fn poll(&mut self, conn: &Connection) -> Result<Option<ConductorEvent>> {
        let now = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(status = 'active'), 0), MAX(created_at), \
             MAX(completed_at) FROM worktrees",
            [],
            |r| {
                Ok(WorktreesFingerprint {
                    rows: r.get(0)?,
                    active: r.get(1)?,
                    newest_created: r.get(2)?,
                    newest_completed: r.get(3)?,
                })
            },
        )?;
        let changed = self.last.as_ref().is_some_and(|last| *last != now);
        self.last = Some(now);
        Ok(changed.then_some(ConductorEvent::WorktreesChanged {}))
    }
}

/// How long [`PoolKeeper`] leaves a process it started alone before it starts another.
const ENSURE_AGAIN_SECS: i64 = 30;

/// Notices when a workflow got another pool (#4086), and keeps the process alive that gives
/// waiting runs their places while no queue runner does. After a restart of the machine no other
/// process may be there to start it.
#[derive(Default)]
pub struct PoolKeeper {
    last: Option<Vec<Assignment>>,
    /// The running steps in no pool, by run, step and start, as `GET /api/pools` lists them.
    unpooled: Option<HashSet<(String, String, String)>>,
    started: Option<DateTime<Utc>>,
}

impl PoolKeeper {
    /// The event to emit when an assignment changed, also because its time ended, or when a step
    /// in no pool started or ended. The first poll only records them.
    pub fn poll(
        &mut self,
        conn: &Connection,
        config: &Config,
        now: DateTime<Utc>,
    ) -> Result<Option<ConductorEvent>> {
        if self
            .started
            .is_none_or(|at| now - at >= Duration::seconds(ENSURE_AGAIN_SECS))
        {
            match outside::ensure_server_beside(conn) {
                Ok(started) => self.started = started.then_some(now),
                Err(e) => {
                    self.started = Some(now);
                    tracing::warn!("a run may wait for a pool place, and nothing serves it: {e}");
                }
            }
        }
        let assignments = list_assignments(conn, &config.queue, now)?;
        let changed = self.last.as_ref().is_some_and(|last| *last != assignments);
        self.last = Some(assignments);
        // A failed read is logged and changes nothing, so it can't hide an assignment's change.
        let steps_changed = match unpooled_keys_now(conn) {
            Ok(steps) => {
                let steps: HashSet<_> = steps.into_iter().collect();
                let changed = self.unpooled.as_ref().is_some_and(|last| *last != steps);
                self.unpooled = Some(steps);
                changed
            }
            Err(e) => {
                tracing::warn!("pools_changed: reading the unpooled steps failed: {e}");
                false
            }
        };
        Ok((changed || steps_changed).then_some(ConductorEvent::PoolsChanged {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::seeded_state_with_agent_run;
    use conductor_core::notify::{FEEDBACK_REQUESTED_EVENT_TYPE, GATE_WAITING_EVENT_TYPE};
    use conductor_core::queue::runner;
    use conductor_core::test_helpers::{t0, TestDb, T0};
    use conductor_core::workflow::{GateType, WorkflowStepStatus};

    fn open() -> (TestDb, Connection) {
        let (tmp, state) = seeded_state_with_agent_run();
        drop(state);
        let conn = conductor_core::db::open_database(tmp.path()).unwrap();
        (tmp, conn)
    }

    fn add_feedback(conn: &Connection) -> String {
        AgentManager::new(conn)
            .request_feedback_at("ar1", "need input", None, t0())
            .unwrap()
            .id
    }

    fn add_gate(conn: &Connection) -> (String, String) {
        let run = conductor_core::workflow::create_workflow_run(
            conn,
            "wf",
            Some("w1"),
            "ar1",
            false,
            "manual",
            None,
        )
        .unwrap();
        let step_id = add_gate_step(conn, &run.id, "gate");
        (run.id.clone(), step_id)
    }

    fn add_gate_step(conn: &Connection, run_id: &str, name: &str) -> String {
        add_gate_step_of(conn, run_id, name, GateType::HumanApproval)
    }

    /// A gate step of `run_id` that has waited since `t0()`.
    fn add_gate_step_of(conn: &Connection, run_id: &str, name: &str, gate: GateType) -> String {
        let step_id =
            conductor_core::workflow::insert_step(conn, run_id, name, "gate", false, 0, 0).unwrap();
        conductor_core::workflow::set_step_gate_info(conn, &step_id, &gate, Some("approve?"), "1h")
            .unwrap();
        conductor_core::workflow::update_step_status(
            conn,
            &step_id,
            WorkflowStepStatus::Waiting,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_run_steps SET started_at = ?1 WHERE id = ?2",
            [T0, step_id.as_str()],
        )
        .unwrap();
        step_id
    }

    #[test]
    fn feedback_emits_once() {
        let (_tmp, conn) = open();
        let id = add_feedback(&conn);
        let mut d = DbEventDetector::default();
        let evs = d.poll(&conn, t0()).unwrap();
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            ConductorEvent::FeedbackRequested {
                run_id,
                worktree_id,
                feedback_id,
                kind,
            } => {
                assert_eq!(run_id, "ar1");
                assert_eq!(worktree_id, "w1");
                assert_eq!(feedback_id, &id);
                assert_eq!(kind, "question");
            }
            other => panic!("unexpected event {other:?}"),
        }
        assert!(d.poll(&conn, t0()).unwrap().is_empty());
    }

    #[test]
    fn a_session_permission_request_emits_the_kind_permission() {
        let (_tmp, conn) = open();
        let (run_id, feedback_id) = conductor_core::test_helpers::make_session_permission_request(
            &conn,
            "s1",
            "/tmp/ws/feat-test",
            T0,
        );
        let mut d = DbEventDetector::default();
        let evs = d.poll(&conn, t0()).unwrap();
        assert_eq!(evs.len(), 1, "{evs:?}");
        match &evs[0] {
            ConductorEvent::FeedbackRequested {
                run_id: r,
                worktree_id,
                feedback_id: f,
                kind,
            } => {
                assert_eq!(r, &run_id);
                assert_eq!(worktree_id, "w1");
                assert_eq!(f, &feedback_id);
                assert_eq!(kind, "permission");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn gate_emits_once() {
        let (_tmp, conn) = open();
        let (run_id, step_id) = add_gate(&conn);
        let mut d = DbEventDetector::default();
        let evs = d.poll(&conn, t0()).unwrap();
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            ConductorEvent::WorkflowGateWaiting {
                run_id: r,
                step_id: s,
                kind,
            } => {
                assert_eq!(r, &run_id);
                assert_eq!(s, &step_id);
                // A `human_approval` gate in a workflow the mapping doesn't know.
                assert_eq!(kind.as_deref(), Some("gate"));
            }
            other => panic!("unexpected event {other:?}"),
        }
        assert!(d.poll(&conn, t0()).unwrap().is_empty());
    }

    #[test]
    fn a_gate_that_waits_on_a_resource_has_no_kind() {
        let (_tmp, conn) = open();
        let (run_id, _) = add_gate(&conn);
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed' WHERE workflow_run_id = ?1",
            [&run_id],
        )
        .unwrap();
        let checks = add_gate_step_of(&conn, &run_id, "ci", GateType::PrChecks);
        let mut d = DbEventDetector::default();
        let evs = d.poll(&conn, t0()).unwrap();
        assert_eq!(evs.len(), 1, "{evs:?}");
        match &evs[0] {
            ConductorEvent::WorkflowGateWaiting { step_id, kind, .. } => {
                assert_eq!(step_id, &checks);
                assert_eq!(kind, &None);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn restart_does_not_reemit() {
        let (_tmp, conn) = open();
        add_feedback(&conn);
        add_gate(&conn);
        let mut first = DbEventDetector::default();
        assert_eq!(first.poll(&conn, t0()).unwrap().len(), 2);
        let mut fresh = DbEventDetector::default();
        assert!(fresh.poll(&conn, t0()).unwrap().is_empty());
    }

    #[test]
    fn stale_item_is_claimed_but_not_emitted() {
        let (_tmp, conn) = open();
        let id = add_feedback(&conn);
        let mut d = DbEventDetector::default();
        let later = t0() + Duration::days(2);
        assert!(d.poll(&conn, later).unwrap().is_empty());
        assert!(!try_claim_notification(&conn, &id, WEB_FEEDBACK_EVENT_TYPE).unwrap());
    }

    #[test]
    fn route_claimed_request_is_not_reemitted() {
        let (_tmp, conn) = open();
        let id = add_feedback(&conn);
        assert!(try_claim_notification(&conn, &id, WEB_FEEDBACK_EVENT_TYPE).unwrap());
        let mut d = DbEventDetector::default();
        assert!(d.poll(&conn, t0()).unwrap().is_empty());
    }

    #[test]
    fn tui_hook_key_does_not_suppress_web_event() {
        let (_tmp, conn) = open();
        let id = add_feedback(&conn);
        assert!(try_claim_notification(&conn, &id, "feedback_requested").unwrap());
        let mut d = DbEventDetector::default();
        assert_eq!(d.poll(&conn, t0()).unwrap().len(), 1);
    }

    /// A config whose only hook appends `<kind>|<step name>` to `out` for each event.
    fn cfg_with_hook(out: &std::path::Path) -> conductor_core::config::Config {
        let mut cfg = conductor_core::config::Config::default();
        cfg.notify.hooks.push(conductor_core::config::HookConfig {
            on: "gate.waiting,feedback.requested".into(),
            run: Some(format!(
                "echo \"$RUNKON_NOTIFY_KIND|$RUNKON_NOTIFY_FIELD_STEP_NAME\" >> '{}'",
                out.display()
            )),
            ..Default::default()
        });
        cfg
    }

    /// One tick of the server loop with fresh state, as after a start.
    fn tick(conn: &Connection, cfg: &conductor_core::config::Config) -> Vec<ConductorEvent> {
        poll_pending(
            &mut DbEventDetector::default(),
            &mut PendingNotifier::new(),
            conn,
            &cfg.notifications,
            cfg.notify_hooks(),
            t0(),
        )
        .unwrap()
    }

    /// The step ids and feedback ids the events announce, sorted.
    fn event_ids(events: &[ConductorEvent]) -> Vec<String> {
        let mut ids: Vec<String> = events
            .iter()
            .map(|e| match e {
                ConductorEvent::FeedbackRequested { feedback_id, .. } => feedback_id.clone(),
                ConductorEvent::WorkflowGateWaiting { step_id, .. } => step_id.clone(),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        ids.sort();
        ids
    }

    /// The lines the hook wrote, sorted. Hooks run on detached threads, so this waits for
    /// `expected` lines, then a little longer to catch any extra one.
    fn hook_lines(out: &std::path::Path, expected: usize) -> Vec<String> {
        let read = || -> Vec<String> {
            std::fs::read_to_string(out)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while read().len() < expected && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut lines = read();
        lines.sort();
        lines
    }

    #[test]
    fn tick_fires_hooks_and_returns_an_event_per_item() {
        let (_tmp, conn) = open();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("fired");
        let cfg = cfg_with_hook(&out);
        let feedback = add_feedback(&conn);
        let (_, single) = add_gate(&conn);
        let (run_id, first) = add_gate(&conn);
        let second = add_gate_step(&conn, &run_id, "gate-2");

        let mut expected = vec![feedback, single, first, second];
        expected.sort();
        assert_eq!(event_ids(&tick(&conn, &cfg)), expected);
        let lines = [
            "feedback.requested|",
            "gate.waiting|2 gates pending",
            "gate.waiting|gate",
        ];
        assert_eq!(hook_lines(&out, 3), lines);

        // A restarted server announces nothing again.
        assert!(tick(&conn, &cfg).is_empty());
        assert_eq!(hook_lines(&out, 3), lines);
    }

    #[test]
    fn items_the_tui_announced_still_get_events_but_no_hook() {
        let (_tmp, conn) = open();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("fired");
        let cfg = cfg_with_hook(&out);
        let feedback = add_feedback(&conn);
        let (_, gate) = add_gate(&conn);
        assert!(try_claim_notification(&conn, &feedback, FEEDBACK_REQUESTED_EVENT_TYPE).unwrap());
        assert!(try_claim_notification(&conn, &gate, GATE_WAITING_EVENT_TYPE).unwrap());

        let mut expected = vec![feedback, gate];
        expected.sort();
        assert_eq!(event_ids(&tick(&conn, &cfg)), expected);
        assert!(hook_lines(&out, 0).is_empty());
    }

    #[test]
    fn hooks_fire_for_items_the_web_already_announced() {
        let (_tmp, conn) = open();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("fired");
        let feedback = add_feedback(&conn);
        assert!(try_claim_notification(&conn, &feedback, WEB_FEEDBACK_EVENT_TYPE).unwrap());
        assert!(tick(&conn, &cfg_with_hook(&out)).is_empty());
        assert_eq!(hook_lines(&out, 1), ["feedback.requested|"]);
    }

    #[test]
    fn events_do_not_need_a_hook() {
        let (_tmp, conn) = open();
        let feedback = add_feedback(&conn);
        let (_, gate) = add_gate(&conn);
        let mut expected = vec![feedback, gate];
        expected.sort();
        let cfg = conductor_core::config::Config::default();
        assert_eq!(event_ids(&tick(&conn, &cfg)), expected);
    }

    /// A `pr_checks` gate waits on a resource: the bus still gets its event, but no
    /// `gate.waiting` hook fires (#3928).
    #[test]
    fn a_pr_checks_gate_gets_an_event_but_no_hook() {
        let (_tmp, conn) = open();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("fired");
        let (run_id, _) = add_gate(&conn);
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed' WHERE workflow_run_id = ?1",
            [&run_id],
        )
        .unwrap();
        let checks = add_gate_step_of(&conn, &run_id, "ci", GateType::PrChecks);
        assert_eq!(event_ids(&tick(&conn, &cfg_with_hook(&out))), [checks]);
        assert!(hook_lines(&out, 0).is_empty());
    }

    fn queue_ticket(conn: &Connection) -> String {
        let repo = queue::find_repo(conn, &Config::default(), "test-repo").unwrap();
        let syncer = conductor_core::tickets::TicketSyncer::new(conn);
        let input = conductor_core::test_helpers::make_ticket("41", "queued");
        syncer.upsert_tickets(&repo.id, &[input]).unwrap();
        let ticket = syncer.get_by_source_id(&repo.id, "41").unwrap();
        let report = queue::add_items(conn, &repo, &[ticket], "main", "ticket-to-pr").unwrap();
        report.added[0].id.clone()
    }

    #[test]
    fn queue_watcher_reports_a_pause_and_a_resume() {
        let (_tmp, conn) = open();
        queue_ticket(&conn);
        let cfg = Config::default();
        let now = t0();
        let mut watcher = QueueWatcher::default();
        let mut changed = || match watcher.poll_at(&conn, &cfg, now).unwrap() {
            Some(ConductorEvent::QueueChanged {}) => true,
            None => false,
            Some(other) => panic!("unexpected event {other:?}"),
        };
        assert!(!changed(), "the first poll is the baseline");
        queue::pause_queue(&conn, &queue::PauseRequest::default(), now).unwrap();
        assert!(changed(), "a pause");
        assert!(!changed());
        queue::resume_queue(&conn, now).unwrap();
        assert!(changed(), "a resume");
        assert!(!changed());
    }

    #[test]
    fn queue_watcher_reports_each_change_once() {
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        let cfg = Config::default();
        let now = t0();
        let mut watcher = QueueWatcher::default();
        let mut changed = || match watcher.poll_at(&conn, &cfg, now).unwrap() {
            Some(ConductorEvent::QueueChanged {}) => true,
            None => false,
            Some(other) => panic!("unexpected event {other:?}"),
        };
        assert!(!changed(), "the first poll is the baseline");
        assert!(!changed(), "nothing changed");

        let run = |sql: &str| conn.execute(sql, []).unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Parked, Some("why")).unwrap();
        assert!(changed(), "an item's state");
        assert!(!changed());

        queue::seed_usage_hold(&conn, now, "the window is full");
        assert!(changed(), "a hold set");
        assert!(runner::clear_holds_at(&conn, now).unwrap());
        assert!(changed(), "a hold cleared");

        queue::seed_runner_at(
            &conn,
            std::process::id(),
            "test",
            chrono::Duration::hours(1),
            now,
        );
        assert!(changed(), "a runner started");
        run(&format!(
            "UPDATE runkon_queue_runner SET heartbeat_at = '{T0}'"
        ));
        assert!(!changed(), "a heartbeat alone");
        assert!(runner::request_stop_at(&conn, now).unwrap().is_some());
        assert!(changed(), "a stop asked for");
        run("UPDATE runkon_queue_runner SET heartbeat_at = '2026-01-01T00:00:10Z'");
        assert!(!changed(), "a heartbeat while the stop is pending");

        queue::remove_item(&conn, &item).unwrap();
        assert!(changed(), "an item removed");
        assert!(!changed());
    }

    #[test]
    fn queue_watcher_reports_a_delayed_step_but_not_its_time_passing() {
        use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        let now = t0();
        let started = |minutes: i64| (now - Duration::minutes(minutes)).to_rfc3339();
        insert_test_wf_step(
            &conn,
            "step1",
            "run1",
            "implement",
            "actor",
            "running",
            0,
            &started(60),
            None,
            None,
        );
        let event = |minutes: i64| {
            conn.execute(
                "INSERT OR REPLACE INTO agent_run_events (id, run_id, kind, summary, started_at) \
                 VALUES ('e1', 'ar1', 'tool', 'x', ?1)",
                [started(minutes)],
            )
            .unwrap();
        };
        conn.execute(
            "UPDATE workflow_run_steps SET child_run_id = 'ar1' WHERE id = 'step1'",
            [],
        )
        .unwrap();
        event(2);
        queue::set_run(&conn, &item, "run1").unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Running, None).unwrap();

        let cfg = Config::default();
        let mut watcher = QueueWatcher::default();
        let mut level = |at: DateTime<Utc>| {
            let changed = watcher.poll_at(&conn, &cfg, at).unwrap().is_some();
            let entries = queue::snapshot_at(&conn, &cfg, at).unwrap();
            let delay = entries[0].delayed_step.clone().expect("a delayed step");
            (changed, delay.level.as_str(), delay.describe())
        };
        let (changed, first, before) = level(now);
        assert!(!changed, "the first poll is the baseline");
        assert_eq!(first, "slow");
        // A minute later the step's time went from 60 min to 61, and its last change, two minutes
        // old, is now five (still under the stall floor). The text a client sees moved on, and
        // the watcher reports no change (#4443).
        event(4);
        let later = now + Duration::minutes(1);
        let (changed, second, after) = level(later);
        assert_ne!(before, after, "the step's time moved on in the text");
        assert!(!changed, "time alone: {before} -> {after}");
        assert_eq!(second, "slow");

        conn.execute("UPDATE workflow_run_steps SET status = 'completed'", [])
            .unwrap();
        let ended = watcher.poll_at(&conn, &cfg, later).unwrap();
        assert!(ended.is_some(), "it ended");
    }

    #[test]
    fn queue_watcher_reports_another_running_step_but_not_its_progress() {
        use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        let now = t0();
        let started = now.to_rfc3339();
        let step = |id: &str, name: &str| {
            insert_test_wf_step(
                &conn, id, "run1", name, "script", "running", 0, &started, None, None,
            );
        };
        step("step1", "verify");
        queue::set_run(&conn, &item, "run1").unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Running, None).unwrap();

        let cfg = Config::default();
        let mut watcher = QueueWatcher::default();
        let mut changed = || watcher.poll_at(&conn, &cfg, now).unwrap().is_some();
        assert!(!changed(), "the first poll is the baseline");
        for done in [1, 2] {
            conn.execute(
                "UPDATE workflow_run_steps SET last_output_at = ?1, progress = ?2",
                [
                    format!("2026-01-01T00:00:0{done}Z"),
                    format!(r#"{{"doing":"UI tests","done":{done},"total":74}}"#),
                ],
            )
            .unwrap();
            let entries = queue::snapshot_at(&conn, &cfg, now).unwrap();
            let running = entries[0].running_step.as_ref().unwrap();
            assert_eq!(running.progress.as_ref().unwrap().done, Some(done));
            assert!(!changed(), "progress alone");
        }
        conn.execute("UPDATE workflow_run_steps SET status = 'completed'", [])
            .unwrap();
        step("step2", "lint");
        assert!(changed(), "another step runs");
        assert!(!changed());
    }

    #[test]
    fn queue_watcher_ignores_the_order_of_cost_rows_and_reports_a_new_cost() {
        use conductor_core::test_helpers::insert_test_wf_run;
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        // A running ticket run with a child run, each with its own synthetic agent parent.
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        insert_test_wf_run(&conn, "child1", "iterate-pr", "running", None);
        conn.execute_batch(
            "INSERT INTO agent_runs (id, prompt, status, started_at) VALUES \
               ('run1-agent', 'p', 'running', '2026-01-01T00:00:00Z'), \
               ('child1-agent', 'p', 'running', '2026-01-01T00:00:00Z'); \
             UPDATE workflow_runs SET parent_run_id = 'run1-agent' WHERE id = 'run1'; \
             UPDATE workflow_runs SET parent_run_id = 'child1-agent', \
               parent_workflow_run_id = 'run1' WHERE id = 'child1';",
        )
        .unwrap();
        queue::set_run(&conn, &item, "run1").unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Running, None).unwrap();
        // Costs whose f64 sum depends on their order, all starting at the same time.
        let record = |costs: &[(&str, f64)]| {
            for (parent, cost) in costs {
                conductor_core::test_helpers::insert_test_costed_agent_run(
                    &conn,
                    &conductor_core::new_id(),
                    parent,
                    *cost,
                );
            }
        };
        let costs = [
            ("run1-agent", 0.1),
            ("child1-agent", 0.2),
            ("run1-agent", 0.3),
        ];
        record(&costs);

        let cfg = Config::default();
        let now = t0();
        let mut watcher = QueueWatcher::default();
        let mut changed = || match watcher.poll_at(&conn, &cfg, now).unwrap() {
            Some(ConductorEvent::QueueChanged {}) => true,
            None => false,
            Some(other) => panic!("unexpected event {other:?}"),
        };
        assert!(!changed(), "the first poll is the baseline");

        // The same costs again, stored in the other order, so they come back in another one.
        conn.execute(
            "DELETE FROM agent_runs WHERE cost_usd IS NOT NULL AND parent_run_id IN \
             ('run1-agent', 'child1-agent')",
            [],
        )
        .unwrap();
        let mut reversed = costs;
        reversed.reverse();
        record(&reversed);
        for i in 0..20 {
            assert!(!changed(), "poll {i}: only the order of the rows differs");
        }

        record(&[("child1-agent", 0.05)]);
        assert!(changed(), "an agent run added a cost");
        assert!(!changed());
    }

    #[test]
    fn queue_watcher_ignores_a_renewed_claim() {
        use conductor_core::test_helpers::insert_test_wf_run;
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        queue::set_run(&conn, &item, "run1").unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Running, None).unwrap();
        let lease = Duration::seconds(30);
        let mut claim = queue::claim_item_at(&conn, &item, lease, t0());

        let cfg = Config::default();
        let now = t0();
        let updated_at = || {
            let entries = queue::snapshot_at(&conn, &cfg, now).unwrap();
            entries[0].item.updated_at.clone()
        };
        let before = updated_at();
        let mut watcher = QueueWatcher::default();
        let mut poll = || match watcher.poll_at(&conn, &cfg, now).unwrap() {
            Some(ConductorEvent::QueueChanged {}) => true,
            None => false,
            Some(other) => panic!("unexpected event {other:?}"),
        };
        assert!(!poll(), "the first poll is the baseline");
        for secs in [10, 20, 30] {
            claim = queue::renew_claim_at(&conn, &claim, lease, t0() + Duration::seconds(secs));
            assert!(!poll(), "a renewal alone, at +{secs} s");
        }
        assert_ne!(
            before,
            updated_at(),
            "the renewals moved the item's updated_at"
        );
    }

    #[test]
    fn queue_watcher_reports_a_renewed_claim_with_a_real_change() {
        use conductor_core::test_helpers::{insert_test_wf_run, insert_test_wf_step};
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        insert_test_wf_run(&conn, "run1", "ticket-to-pr", "running", None);
        conn.execute_batch(
            "INSERT INTO agent_runs (id, prompt, status, started_at) VALUES \
               ('run1-agent', 'p', 'running', '2026-01-01T00:00:00Z'); \
             UPDATE workflow_runs SET parent_run_id = 'run1-agent' WHERE id = 'run1';",
        )
        .unwrap();
        queue::set_run(&conn, &item, "run1").unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Running, None).unwrap();
        let lease = Duration::seconds(30);
        let mut claim = queue::claim_item_at(&conn, &item, lease, t0());

        let cfg = Config::default();
        let now = t0();
        let mut watcher = QueueWatcher::default();
        let mut changed = || match watcher.poll_at(&conn, &cfg, now).unwrap() {
            Some(ConductorEvent::QueueChanged {}) => true,
            None => false,
            Some(other) => panic!("unexpected event {other:?}"),
        };
        assert!(!changed(), "the first poll is the baseline");
        let mut renew = |secs: i64| {
            claim = queue::renew_claim_at(&conn, &claim, lease, t0() + Duration::seconds(secs));
        };

        renew(10);
        conductor_core::test_helpers::insert_test_costed_agent_run(
            &conn,
            &conductor_core::new_id(),
            "run1-agent",
            0.25,
        );
        assert!(changed(), "a renewal and a new cost");
        assert!(!changed());

        renew(20);
        insert_test_wf_step(
            &conn,
            "step1",
            "run1",
            "implement",
            "actor",
            "running",
            0,
            &now.to_rfc3339(),
            None,
            None,
        );
        assert!(changed(), "a renewal and a new running step");
        assert!(!changed());

        renew(30);
        queue::set_state(&conn, &item, queue::QueueState::Parked, Some("why")).unwrap();
        assert!(changed(), "a renewal and a new state");
        assert!(!changed());
    }

    #[test]
    fn a_failed_queue_poll_keeps_the_baseline() {
        let (_tmp, conn) = open();
        let item = queue_ticket(&conn);
        let cfg = Config::default();
        let now = t0();
        let mut watcher = QueueWatcher::default();
        assert!(watcher.poll_at(&conn, &cfg, now).unwrap().is_none());

        conn.execute_batch("ALTER TABLE runkon_queue_runner RENAME TO hidden")
            .unwrap();
        queue::set_state(&conn, &item, queue::QueueState::Parked, None).unwrap();
        assert!(watcher.poll_at(&conn, &cfg, now).is_err());
        conn.execute_batch("ALTER TABLE hidden RENAME TO runkon_queue_runner")
            .unwrap();
        assert!(watcher.poll_at(&conn, &cfg, now).unwrap().is_some());
    }

    /// A change by any process gives one event, and so does the end of a time limit.
    #[test]
    fn a_changed_pool_assignment_gives_one_event() {
        use conductor_core::queue::assignments::{assign, AssignRequest, RunsChoice};
        let (_tmp, conn) = open();
        let config = Config::default();
        let now = t0();
        let mut keeper = PoolKeeper::default();
        let mut poll = |minutes: i64| {
            let at = now + Duration::minutes(minutes);
            let event = keeper.poll(&conn, &config, at).unwrap();
            matches!(event, Some(ConductorEvent::PoolsChanged {}))
        };
        assert!(!poll(0), "the first poll only looks");
        let request = AssignRequest {
            workflow: "review-pr".into(),
            pool: "agent".into(),
            repo: None,
            runs: Some(RunsChoice::Outside),
            capacity: None,
            for_: Some("1h".into()),
        };
        assign(&conn, &config.queue, &request, now).unwrap();
        assert!(poll(1));
        assert!(!poll(2));
        assert!(poll(61));
        assert!(!poll(62));
    }

    /// A step in no pool that starts or ends changes `unpooled` in `GET /api/pools`, so it gives
    /// one event (#4189).
    #[test]
    fn a_step_in_no_pool_that_starts_or_ends_gives_one_event() {
        let (_tmp, conn) = open();
        let config = Config::default();
        let now = t0();
        let mut keeper = PoolKeeper::default();
        let mut poll = |seconds: i64| {
            let at = now + Duration::seconds(seconds);
            let event = keeper.poll(&conn, &config, at).unwrap();
            matches!(event, Some(ConductorEvent::PoolsChanged {}))
        };
        assert!(!poll(0), "the first poll only looks");

        let run = conductor_core::workflow::create_workflow_run(
            &conn,
            "wf",
            Some("w1"),
            "ar1",
            false,
            "manual",
            None,
        )
        .unwrap();
        conductor_core::workflow::update_workflow_status(
            &conn,
            &run.id,
            conductor_core::workflow::WorkflowRunStatus::Running,
            None,
            None,
        )
        .unwrap();
        let step =
            conductor_core::workflow::insert_step(&conn, &run.id, "lint", "script", false, 0, 0)
                .unwrap();
        let set = |status: WorkflowStepStatus| {
            conductor_core::workflow::update_step_status(
                &conn, &step, status, None, None, None, None, None,
            )
            .unwrap();
        };
        set(WorkflowStepStatus::Running);
        assert!(poll(2));
        assert!(!poll(4));
        set(WorkflowStepStatus::Completed);
        assert!(poll(6));
        assert!(!poll(8));
    }

    /// The server's notifier and watcher, polled as one tick, and whether it emitted.
    fn idle_tick(
        notifier: &mut conductor_core::notify::ConductorIdleNotifier,
        watcher: &mut IdleWatcher,
        conn: &Connection,
        config: &Config,
        now: DateTime<Utc>,
    ) -> bool {
        let change = notifier.poll_with(
            conn,
            config,
            NotifyHooks::none(),
            std::sync::Arc::new(conductor_core::notify::SqliteDedupStore::new(
                conductor_core::db::connection_db_path(conn).unwrap(),
            )),
            now,
            &|_| false,
        );
        matches!(
            watcher.poll(conn, &change).unwrap(),
            Some(ConductorEvent::IdleChanged {})
        )
    }

    #[test]
    fn idle_changed_is_sent_once_when_a_spell_begins_and_once_when_it_ends() {
        let (_tmp, conn) = open();
        let mut config = Config::default();
        config.notifications.idle_after_secs = 60;
        let mut notifier = conductor_core::notify::ConductorIdleNotifier::new();
        let mut watcher = IdleWatcher::default();
        let at = |n: i64| t0() + Duration::seconds(n);
        let mut tick = |n: i64| idle_tick(&mut notifier, &mut watcher, &conn, &config, at(n));

        assert!(!tick(0), "the window");
        assert!(!tick(30));
        assert!(tick(60), "the spell begins");
        assert!(!tick(62));
        // Only the reason changes: a queue item now waits on a stopped runner.
        conductor_core::queue::insert_item(&conn, "r1", "1");
        assert!(!tick(64), "a new reason is no new spell");
        assert!(!tick(120));
        conductor_core::test_helpers::insert_test_wf_run(&conn, "r", "my-flow", "running", None);
        assert!(tick(122), "the spell ends");
        assert!(!tick(124));
    }

    #[test]
    fn idle_changed_is_sent_for_a_spell_another_process_opened() {
        let (tmp, conn) = open();
        let mut config = Config::default();
        config.notifications.idle_after_secs = 0;
        let mut watcher = IdleWatcher::default();
        let none = conductor_core::idle::SpellChange::None;
        assert!(
            watcher.poll(&conn, &none).unwrap().is_none(),
            "records only"
        );
        // The TUI opens the spell.
        let tui = conductor_core::db::open_database(tmp.path()).unwrap();
        let change = conductor_core::idle::observe_with(&tui, &config, t0(), &|_| false).unwrap();
        assert!(matches!(
            change,
            conductor_core::idle::SpellChange::Opened { .. }
        ));
        assert!(matches!(
            watcher.poll(&conn, &none).unwrap(),
            Some(ConductorEvent::IdleChanged {})
        ));
        assert!(watcher.poll(&conn, &none).unwrap().is_none());
    }

    /// A create, delete, cleanup or purge written by another connection gives one
    /// `worktrees_changed` each, and a tick without one gives none (#4827).
    #[test]
    fn worktrees_changed_is_sent_once_for_each_change_by_another_process() {
        let (tmp, conn) = open();
        let other = conductor_core::db::open_database(tmp.path()).unwrap();
        let mut watcher = WorktreeWatcher::default();
        let mut poll = || {
            matches!(
                watcher.poll(&conn).unwrap(),
                Some(ConductorEvent::WorktreesChanged {})
            )
        };
        assert!(!poll(), "the first poll only looks");
        assert!(!poll());

        let write = |sql: &str| {
            other.execute(sql, []).unwrap();
        };
        // Created.
        write(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
             VALUES ('w9', 'r1', 'feat-9', 'feat/9', '/tmp/ws/feat-9', 'active', \
             '2030-01-01T00:00:00Z')",
        );
        assert!(poll(), "a create");
        assert!(!poll());
        // Something else than its life changes nothing.
        write("UPDATE worktrees SET model = 'opus' WHERE id = 'w9'");
        assert!(!poll(), "a model");
        // Deleted.
        write(
            "UPDATE worktrees SET status = 'abandoned', completed_at = '2030-01-02T00:00:00Z' \
             WHERE id = 'w9'",
        );
        assert!(poll(), "a delete");
        assert!(!poll());
        // Cleaned up by the merged-worktree cleanup.
        write(
            "UPDATE worktrees SET status = 'merged', completed_at = '2030-01-03T00:00:00Z' \
             WHERE id = 'w1'",
        );
        assert!(poll(), "a cleanup");
        assert!(!poll());
        // Purged.
        write("DELETE FROM worktrees WHERE id = 'w9'");
        assert!(poll(), "a purge");
        assert!(!poll());
    }
}

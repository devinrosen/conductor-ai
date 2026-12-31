//! `conductor.idle` and `conductor.busy` (#4044): conductor has done no work for
//! `[notifications] idle_after_secs`, and the reason; then work started again.
//!
//! The TUI and the API server's pollers call [`ConductorIdleNotifier::poll`], which advances the
//! idle spell ([`crate::idle::observe`]) and fires once when it opens and once when it closes.
//! The spell is kept in the database, so of two pollers only one sees it open or close, and the
//! hooks are deduped on the spell's `since` in `notification_log` as well.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use runkon_notify::{DedupStore, Event, Severity};
use rusqlite::Connection;

use crate::config::{Config, NotificationConfig};
use crate::idle::{self, IdleState, SpellChange};
use crate::waits::parse_since;

use super::{
    catalog, is_recent, notification_sink_configured, try_claim_notification, NotifyHooks,
    NotifyHooksExt as _, NOTIFY_MAX_AGE_SECS,
};

/// `notification_log.event_type` for hook delivery of `conductor.idle`.
pub const CONDUCTOR_IDLE_EVENT_TYPE: &str = "conductor_idle";
/// `notification_log.event_type` for hook delivery of `conductor.busy`.
pub const CONDUCTOR_BUSY_EVENT_TYPE: &str = "conductor_busy";

/// The `conductor.idle` event of the spell that began at `since`, for `state`.
pub fn conductor_idle_event(since: &str, state: &IdleState) -> Event {
    let mut fields: Vec<(String, String)> = vec![
        ("reason".into(), state.reason.as_str().into()),
        ("title".into(), state.title.clone()),
        ("body".into(), state.body.clone()),
        ("url".into(), state.url.clone()),
        ("since".into(), since.to_string()),
        ("timestamp".into(), Utc::now().to_rfc3339()),
    ];
    fields.extend(state.details.iter().map(|(k, v)| (k.clone(), v.clone())));
    Event {
        kind: catalog::CONDUCTOR_IDLE.into(),
        title: state.title.clone(),
        body: state.body.clone(),
        severity: Severity::Info,
        fields: fields.into_iter().collect(),
    }
}

/// The `conductor.busy` event of the spell that began at `since` and ended at `ended`.
pub fn conductor_busy_event(since: &str, ended: &str) -> Event {
    let duration_ms = parse_since(since)
        .zip(parse_since(ended))
        .map(|(from, to)| (to - from).num_milliseconds().max(0))
        .unwrap_or(0);
    let minutes = duration_ms / 60_000;
    let body = match minutes {
        0 => "Work started again.".to_string(),
        1 => "Work started again after 1 minute idle.".to_string(),
        n => format!("Work started again after {n} minutes idle."),
    };
    Event {
        kind: catalog::CONDUCTOR_BUSY.into(),
        title: "Busy again".into(),
        body,
        severity: Severity::Info,
        fields: [
            ("since".into(), since.to_string()),
            ("duration_ms".into(), duration_ms.to_string()),
            ("timestamp".into(), Utc::now().to_rfc3339()),
        ]
        .into_iter()
        .collect(),
    }
}

/// Advances the idle spell and fires `conductor.idle` when it opens and `conductor.busy` when it
/// closes, once per spell.
#[derive(Debug, Default)]
pub struct ConductorIdleNotifier;

impl ConductorIdleNotifier {
    pub fn new() -> Self {
        Self
    }

    /// Advance the spell at `now` and fire for what changed. Returns the change, for the server's
    /// `idle_changed`.
    ///
    /// It advances the spell even with no notification sink configured: `GET /api/idle` reads it.
    /// A failed poll is logged and changes nothing.
    pub fn poll(
        &mut self,
        conn: &Connection,
        config: &Config,
        hooks: NotifyHooks<'_>,
        dedup_store: Arc<dyn DedupStore>,
        now: DateTime<Utc>,
    ) -> SpellChange {
        self.poll_with(
            conn,
            config,
            hooks,
            dedup_store,
            now,
            &crate::process_utils::pid_is_alive,
        )
    }

    /// [`Self::poll`], with `alive` deciding whether the runner's PID is a live process.
    pub fn poll_with(
        &mut self,
        conn: &Connection,
        config: &Config,
        hooks: NotifyHooks<'_>,
        dedup_store: Arc<dyn DedupStore>,
        now: DateTime<Utc>,
        alive: &dyn Fn(u32) -> bool,
    ) -> SpellChange {
        let change = match idle::observe_with(conn, config, now, alive) {
            Ok(change) => change,
            Err(e) => {
                tracing::warn!("idle spell poll failed: {e}");
                return SpellChange::None;
            }
        };
        fire_change(
            conn,
            &config.notifications,
            hooks,
            dedup_store,
            now,
            &change,
        );
        change
    }
}

/// Fire the hooks for `change`, deduped on the spell. Returns whether it dispatched. A spell
/// older than [`NOTIFY_MAX_AGE_SECS`] when it opens is claimed without firing.
fn fire_change(
    conn: &Connection,
    config: &NotificationConfig,
    hooks: NotifyHooks<'_>,
    dedup_store: Arc<dyn DedupStore>,
    now: DateTime<Utc>,
    change: &SpellChange,
) -> bool {
    if !notification_sink_configured(config, hooks) {
        return false;
    }
    let (event, key, event_type, at) = match change {
        SpellChange::None => return false,
        SpellChange::Opened { since, state } => (
            conductor_idle_event(since, state),
            format!("idle|{since}"),
            CONDUCTOR_IDLE_EVENT_TYPE,
            since.as_str(),
        ),
        SpellChange::Closed { since, ended } => (
            conductor_busy_event(since, ended),
            format!("busy|{since}"),
            CONDUCTOR_BUSY_EVENT_TYPE,
            ended.as_str(),
        ),
    };
    if !is_recent(at, now, chrono::Duration::seconds(NOTIFY_MAX_AGE_SECS)) {
        if let Err(e) = try_claim_notification(conn, &key, event_type) {
            tracing::warn!("idle spell stale claim failed: {e}");
        }
        return false;
    }
    hooks
        .runner_for(conn, &event)
        .with_dedup_store(dedup_store)
        .fire_with_dedup(&event, &key, event_type);
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::config::HookConfig;
    use crate::idle::IdleReason;
    use crate::test_helpers::{setup_db, t0, TestDb};
    use crate::waits::test_support::run;

    #[derive(Default)]
    struct RecordingStore(Mutex<Vec<(String, String)>>);
    impl DedupStore for RecordingStore {
        fn try_claim(&self, entity_id: &str, event_type: &str) -> runkon_notify::Result<bool> {
            let mut g = self.0.lock().unwrap();
            let k = (entity_id.to_string(), event_type.to_string());
            if g.contains(&k) {
                Ok(false)
            } else {
                g.push(k);
                Ok(true)
            }
        }
    }

    impl RecordingStore {
        fn types(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(_, t)| t.clone())
                .collect()
        }
    }

    fn enabled(idle_after_secs: u64) -> Config {
        let mut config = Config::default();
        config.notifications.enabled = true;
        config.notifications.idle_after_secs = idle_after_secs;
        config
    }

    fn secs(n: i64) -> DateTime<Utc> {
        t0() + chrono::Duration::seconds(n)
    }

    fn poll(
        n: &mut ConductorIdleNotifier,
        conn: &Connection,
        config: &Config,
        store: &Arc<RecordingStore>,
        now: DateTime<Utc>,
    ) -> SpellChange {
        n.poll_with(
            conn,
            config,
            NotifyHooks::none(),
            store.clone(),
            now,
            &|_| false,
        )
    }

    #[test]
    fn one_spell_fires_idle_once_and_busy_once() {
        let conn = setup_db();
        let config = enabled(60);
        let store = Arc::new(RecordingStore::default());
        let mut n = ConductorIdleNotifier::new();
        // The window, then the spell.
        for at in [0, 30] {
            assert_eq!(
                poll(&mut n, &conn, &config, &store, secs(at)),
                SpellChange::None
            );
        }
        assert!(matches!(
            poll(&mut n, &conn, &config, &store, secs(60)),
            SpellChange::Opened { .. }
        ));
        // The reason changes inside the spell: nothing more.
        crate::queue::insert_item(&conn, "r1", "1");
        for at in [62, 120, 600] {
            assert_eq!(
                poll(&mut n, &conn, &config, &store, secs(at)),
                SpellChange::None
            );
        }
        assert_eq!(store.types(), [CONDUCTOR_IDLE_EVENT_TYPE]);
        // Work starts: the spell ends, once.
        run(&conn, "r", "my-flow", "running", None);
        assert!(matches!(
            poll(&mut n, &conn, &config, &store, secs(610)),
            SpellChange::Closed { .. }
        ));
        assert_eq!(
            poll(&mut n, &conn, &config, &store, secs(612)),
            SpellChange::None
        );
        assert_eq!(
            store.types(),
            [CONDUCTOR_IDLE_EVENT_TYPE, CONDUCTOR_BUSY_EVENT_TYPE]
        );
    }

    #[test]
    fn two_pollers_on_one_database_fire_once() {
        // The TUI and the server, each with its own connection.
        let (db, tui) = TestDb::open();
        let web = crate::db::open_database(db.path()).unwrap();
        let config = enabled(0);
        let store = Arc::new(RecordingStore::default());
        let (mut a, mut b) = (ConductorIdleNotifier::new(), ConductorIdleNotifier::new());
        let mut opened = 0;
        for at in [0, 2, 4, 6] {
            for (n, conn) in [(&mut a, &tui), (&mut b, &web)] {
                if matches!(
                    poll(n, conn, &config, &store, secs(at)),
                    SpellChange::Opened { .. }
                ) {
                    opened += 1;
                }
            }
        }
        assert_eq!(opened, 1);
        crate::test_helpers::insert_test_wf_run(&tui, "r", "my-flow", "running", None);
        let mut closed = 0;
        for at in [8, 10] {
            for (n, conn) in [(&mut a, &tui), (&mut b, &web)] {
                if matches!(
                    poll(n, conn, &config, &store, secs(at)),
                    SpellChange::Closed { .. }
                ) {
                    closed += 1;
                }
            }
        }
        assert_eq!(closed, 1);
        assert_eq!(
            store.types(),
            [CONDUCTOR_IDLE_EVENT_TYPE, CONDUCTOR_BUSY_EVENT_TYPE]
        );
    }

    #[test]
    fn with_no_sink_the_spell_still_advances_and_nothing_fires() {
        let conn = setup_db();
        let mut config = enabled(0);
        config.notifications.enabled = false;
        let store = Arc::new(RecordingStore::default());
        let mut n = ConductorIdleNotifier::new();
        assert!(matches!(
            poll(&mut n, &conn, &config, &store, secs(0)),
            SpellChange::Opened { .. }
        ));
        assert!(store.types().is_empty());
        assert!(idle::read_spell(&conn).unwrap().since.is_some());
    }

    #[test]
    fn a_stale_spell_is_claimed_without_firing() {
        let conn = setup_db();
        let opened = SpellChange::Opened {
            since: secs(0).to_rfc3339(),
            state: idle::idle_state(&conn, &Config::default(), t0(), None, &|_| false).unwrap(),
        };
        let store: Arc<dyn DedupStore> = Arc::new(RecordingStore::default());
        let later = secs(NOTIFY_MAX_AGE_SECS + 60);
        let config = enabled(0);
        assert!(!fire_change(
            &conn,
            &config.notifications,
            NotifyHooks::none(),
            store,
            later,
            &opened
        ));
        let key = format!("idle|{}", secs(0).to_rfc3339());
        assert!(!try_claim_notification(&conn, &key, CONDUCTOR_IDLE_EVENT_TYPE).unwrap());
    }

    #[test]
    fn the_events_carry_the_reason_and_its_text() {
        let conn = setup_db();
        let state = idle::idle_state(&conn, &Config::default(), t0(), None, &|_| false).unwrap();
        let since = secs(0).to_rfc3339();
        let ev = conductor_idle_event(&since, &state);
        assert_eq!(ev.kind, "conductor.idle");
        assert_eq!(ev.title, "Idle \u{b7} nothing to do");
        assert_eq!(ev.body, "The queue is empty and nothing is running.");
        assert_eq!(ev.fields["reason"], "nothing_to_do");
        assert_eq!(ev.fields["title"], ev.title);
        assert_eq!(ev.fields["body"], ev.body);
        assert_eq!(ev.fields["since"], since);

        let ev = conductor_busy_event(&since, &secs(300).to_rfc3339());
        assert_eq!(ev.kind, "conductor.busy");
        assert_eq!(ev.fields["since"], since);
        assert_eq!(ev.fields["duration_ms"], "300000");
        assert_eq!(ev.body, "Work started again after 5 minutes idle.");
    }

    #[test]
    fn a_hook_receives_conductor_idle_and_conductor_busy() {
        let conn = setup_db();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("events.txt");
        let hooks = [HookConfig {
            on: "conductor.*".into(),
            run: Some(format!(
                "echo \"$RUNKON_NOTIFY_KIND $RUNKON_NOTIFY_FIELD_REASON\" >> '{}'",
                out.display()
            )),
            ..Default::default()
        }];
        let notify_hooks = NotifyHooks {
            user: &hooks,
            repos: None,
            global_default_branch: "main",
        };
        let config = enabled(0);
        let mut n = ConductorIdleNotifier::new();
        let store = Arc::new(RecordingStore::default());
        n.poll_with(
            &conn,
            &config,
            notify_hooks,
            store.clone(),
            secs(0),
            &|_| false,
        );
        run(&conn, "r", "my-flow", "running", None);
        n.poll_with(&conn, &config, notify_hooks, store, secs(10), &|_| false);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let lines = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            let lines: Vec<String> = text.lines().map(|l| l.trim().to_string()).collect();
            if lines.len() >= 2 || std::time::Instant::now() > deadline {
                break lines;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let mut lines = lines;
        lines.sort();
        assert_eq!(lines, ["conductor.busy", "conductor.idle nothing_to_do"]);
    }

    #[test]
    fn the_reasons_are_named_as_the_catalog_says() {
        let spec = catalog::event_spec(catalog::CONDUCTOR_IDLE).unwrap();
        let reason = spec.fields.iter().find(|f| f.name == "reason").unwrap();
        for r in [
            IdleReason::NeedsYou,
            IdleReason::QueueDone,
            IdleReason::UsageLimit,
            IdleReason::RunnerStopped,
            IdleReason::NothingToDo,
        ] {
            assert!(
                reason.description.contains(&format!("`{}`", r.as_str())),
                "{}",
                r.as_str()
            );
        }
    }
}

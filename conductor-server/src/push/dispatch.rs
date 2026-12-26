//! What to push, read from the database the TUI and the API server share (#4045).
//!
//! Either process may be the one that fires a hook, so the pushes follow the state both write,
//! not the hooks this server fired:
//!
//! - **Idle:** the idle spell (`idle::read_spell`). The spell last alerted for is kept under the
//!   `_conductor_meta` key [`IDLE_SENT_KEY`]: an open spell not alerted for sends the idle alert,
//!   and no open spell while the key holds one sends `busy`. The key is changed with a
//!   compare-and-set in a `BEGIN IMMEDIATE` transaction, so two servers send it once.
//! - **Needs you:** the rows of `needs_you_notices`. An open row is claimed in
//!   `notification_log` as [`WAITING_CLAIM_TYPE`] and sends the request's alert; a done row whose
//!   alert was claimed is claimed as [`DONE_CLAIM_TYPE`] and sends `needs_you_done`. A row told of
//!   more than a day ago is claimed without sending, so turning push on sends no burst.
//!
//! Each push is claimed, then sent: at most once, best effort.
//!
//! **No double:** an idle alert with the reason `needs_you` isn't sent to a device that takes
//! `needs_you` when that request has a notice, as the device got the request's own alert. The
//! needs-you notifier polls at most every 10 seconds, so the spell can open before the notice is
//! written: the idle alert is held for up to [`NEEDS_YOU_HOLD_SECS`] while the request has none.

use std::path::Path;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use conductor_core::config::Config;
use conductor_core::error::Result;
use conductor_core::idle::{self, IdleReason};
use conductor_core::notify::needs_you::{
    done_notices_since, has_notice, open_notices_for_push, PushNotice,
};
use conductor_core::notify::{
    is_recent, notification_claimed, try_claim_notification, NOTIFY_MAX_AGE_SECS,
};
use conductor_core::push_devices::{self, PushDevice, KIND_NEEDS_YOU};
use conductor_core::waits::parse_since;
use rusqlite::{named_params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use super::apns::{ApnsSender, ReqwestTransport, Transport};
use super::deliver::{deliver, gone_tokens};
use super::kinds;
use super::notice::Notice;
use crate::state::AppState;

/// The `_conductor_meta` key of the idle spell last alerted for: its `since`.
pub const IDLE_SENT_KEY: &str = "apns_idle_sent";
/// `notification_log.event_type` of a request's alert.
pub const WAITING_CLAIM_TYPE: &str = "apns_needs_you_waiting";
/// `notification_log.event_type` of a request's `needs_you_done` push.
pub const DONE_CLAIM_TYPE: &str = "apns_needs_you_done";
/// How long an idle alert with the reason `needs_you` waits for the request's notice: three of
/// the needs-you notifier's 10-second polls.
pub const NEEDS_YOU_HOLD_SECS: i64 = 30;
/// How often the dispatcher looks.
const TICK_SECS: u64 = 2;

/// One push to send, and the devices to send it to ([`deliver`] keeps those that take its kind).
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub notice: Notice,
    pub devices: Vec<PushDevice>,
}

/// The ID of a request's claims: its key and when it was told of, so a request that comes back
/// is pushed again.
fn claim_id(notice: &PushNotice) -> String {
    format!("{}|{}", notice.key, notice.waiting_at)
}

/// Claim and build what to push at `now`. Nothing without `[notifications.apns]`.
pub fn collect(conn: &Connection, config: &Config, now: DateTime<Utc>) -> Result<Vec<Outgoing>> {
    if config.notifications.apns.is_none() {
        return Ok(Vec::new());
    }
    let devices = push_devices::list(conn)?;
    let max_age = Duration::seconds(NOTIFY_MAX_AGE_SECS);
    let mut out = Vec::new();

    for notice in open_notices_for_push(conn)? {
        if !try_claim_notification(conn, &claim_id(&notice), WAITING_CLAIM_TYPE)? {
            continue;
        }
        // Claimed without sending: it was told of long ago.
        if !is_recent(&notice.waiting_at, now, max_age) {
            continue;
        }
        out.push(Outgoing {
            notice: kinds::needs_you(&notice),
            devices: devices.clone(),
        });
    }

    for notice in done_notices_since(conn, now - max_age)? {
        let claim = claim_id(&notice);
        // Only a request whose alert went out gets its `needs_you_done`.
        if !notification_claimed(conn, &claim, WAITING_CLAIM_TYPE)? {
            continue;
        }
        if !try_claim_notification(conn, &claim, DONE_CLAIM_TYPE)? {
            continue;
        }
        out.push(Outgoing {
            notice: kinds::needs_you_done(&notice.key),
            devices: devices.clone(),
        });
    }

    if let Some(idle) = idle_push(conn, config, now, &devices)? {
        out.push(idle);
    }
    Ok(out)
}

/// The idle alert or the `busy` push due at `now`, if any.
fn idle_push(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    devices: &[PushDevice],
) -> Result<Option<Outgoing>> {
    let spell = idle::read_spell(conn)?;
    let sent = read_sent(conn)?;
    match spell.since {
        Some(since) if sent.as_deref() != Some(since.as_str()) => {
            let status = idle::read_idle(conn, config, now, false)?;
            // Busy again, and the spell not closed yet: the next tick sees it closed.
            if !status.idle || status.since.as_deref() != Some(since.as_str()) {
                return Ok(None);
            }
            let request = status
                .details
                .as_ref()
                .and_then(|d| d.get("request"))
                .filter(|_| status.reason == Some(IdleReason::NeedsYou));
            let told = match request {
                Some(key) => has_notice(conn, key)?,
                None => false,
            };
            if request.is_some() && !told && held(&since, now) {
                return Ok(None);
            }
            if !swap_sent(conn, sent.as_deref(), Some(&since))? {
                return Ok(None);
            }
            let devices = devices
                .iter()
                .filter(|d| !(told && d.takes(KIND_NEEDS_YOU)))
                .cloned()
                .collect();
            Ok(Some(Outgoing {
                notice: kinds::idle(&status),
                devices,
            }))
        }
        None if sent.is_some() => {
            if !swap_sent(conn, sent.as_deref(), None)? {
                return Ok(None);
            }
            Ok(Some(Outgoing {
                notice: kinds::busy(),
                devices: devices.to_vec(),
            }))
        }
        _ => Ok(None),
    }
}

/// Whether the spell that began at `since` is young enough to hold its alert at `now`.
fn held(since: &str, now: DateTime<Utc>) -> bool {
    parse_since(since).is_some_and(|t| now - t < Duration::seconds(NEEDS_YOU_HOLD_SECS))
}

fn read_sent(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT value FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": IDLE_SENT_KEY },
            |r| r.get(0),
        )
        .optional()?)
}

/// Set [`IDLE_SENT_KEY`] to `to` (remove it for `None`) if it still holds `expected`. `false`
/// when another process changed it first.
fn swap_sent(conn: &Connection, expected: Option<&str>, to: Option<&str>) -> Result<bool> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if read_sent(&tx)?.as_deref() != expected {
        return Ok(false);
    }
    match to {
        Some(since) => tx.execute(
            "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (:key, :value)",
            named_params! { ":key": IDLE_SENT_KEY, ":value": since },
        )?,
        None => tx.execute(
            "DELETE FROM _conductor_meta WHERE key = :key",
            named_params! { ":key": IDLE_SENT_KEY },
        )?,
    };
    tx.commit()?;
    Ok(true)
}

/// One look at `now`: claim what to push (on a blocking thread, with its own connection to
/// `db_path`), send it, and remove the devices APNs says are gone. Every error is logged.
pub async fn tick<T: Transport>(
    sender: &ApnsSender<T>,
    db_path: &Path,
    config: &Config,
    now: DateTime<Utc>,
) {
    let path = db_path.to_path_buf();
    let cfg = config.clone();
    let collected = tokio::task::spawn_blocking(move || -> Result<Vec<Outgoing>> {
        let conn = conductor_core::db::open_database(&path)?;
        collect(&conn, &cfg, now)
    })
    .await;
    let outgoing = match collected {
        Ok(Ok(outgoing)) => outgoing,
        Ok(Err(e)) => {
            tracing::warn!("Apple push: reading what to send failed: {e}");
            return;
        }
        Err(e) => {
            tracing::warn!("Apple push: reading what to send failed: {e}");
            return;
        }
    };
    let mut gone = Vec::new();
    for out in &outgoing {
        gone.extend(gone_tokens(
            &deliver(sender, &out.devices, &out.notice).await,
        ));
    }
    if gone.is_empty() {
        return;
    }
    let path = db_path.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || -> Result<()> {
        let conn = conductor_core::db::open_database(&path)?;
        for token in &gone {
            push_devices::remove(&conn, token)?;
        }
        Ok(())
    })
    .await;
    match removed {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!("Apple push: removing the devices that are gone failed: {e}"),
        Err(e) => tracing::warn!("Apple push: removing the devices that are gone failed: {e}"),
    }
}

/// Start the dispatcher: a tick every 2 seconds while `[notifications.apns]` is set, in a task
/// of its own so a slow APNs call never holds up the live events or the hooks.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(StdDuration::from_secs(TICK_SECS));
        let mut sender: Option<ApnsSender<ReqwestTransport>> = None;
        loop {
            interval.tick().await;
            let config = state.config.read().await.clone();
            let Some(apns) = config.notifications.apns.clone() else {
                sender = None;
                continue;
            };
            if sender.as_ref().map(ApnsSender::config) != Some(&apns) {
                match ReqwestTransport::new() {
                    Ok(transport) => sender = Some(ApnsSender::new(apns, transport)),
                    Err(e) => {
                        tracing::warn!("Apple push: {e}");
                        continue;
                    }
                }
            }
            if let Some(sender) = &sender {
                tick(sender, &state.db_path, &config, Utc::now()).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::test_support::{test_config, StubTransport};
    use chrono::SecondsFormat;
    use conductor_core::idle::SpellRecord;
    use conductor_core::push_devices::PushEnvironment;
    use conductor_core::test_helpers::TestDb;
    use serde_json::Value;

    const BOTH: &str = "aaaa1111";
    const IDLE_ONLY: &str = "bbbb2222";
    const NEEDS_YOU_ONLY: &str = "cccc3333";

    struct Fx {
        // Field order: `conn` drops before `db`, and `_dir` holds the key file.
        conn: Connection,
        db: TestDb,
        config: Config,
        sender: ApnsSender<StubTransport>,
        _dir: tempfile::TempDir,
    }

    impl Fx {
        fn new() -> Self {
            Self::with(StubTransport::ok())
        }

        fn with(transport: StubTransport) -> Self {
            let (db, conn) = TestDb::open();
            let (dir, apns) = test_config();
            let mut config = Config::default();
            config.notifications.apns = Some(apns.clone());
            Self {
                conn,
                db,
                config,
                sender: ApnsSender::new(apns, transport),
                _dir: dir,
            }
        }

        fn device(&self, token: &str, kinds: &[&str]) {
            let kinds: Vec<String> = kinds.iter().map(|k| k.to_string()).collect();
            push_devices::store(
                &self.conn,
                token,
                PushEnvironment::Production,
                &kinds,
                Some("home"),
                Utc::now(),
            )
            .unwrap();
        }

        fn open_spell(&self, since: DateTime<Utc>) {
            let since = rfc3339(since);
            self.write_spell(&SpellRecord {
                idle_from: Some(since.clone()),
                since: Some(since),
                ..SpellRecord::default()
            });
        }

        fn close_spell(&self) {
            self.write_spell(&SpellRecord::default());
        }

        fn write_spell(&self, record: &SpellRecord) {
            self.conn
                .execute(
                    "INSERT OR REPLACE INTO _conductor_meta (key, value) VALUES (?1, ?2)",
                    rusqlite::params![idle::SPELL_KEY, serde_json::to_string(record).unwrap()],
                )
                .unwrap();
        }

        fn notice(&self, key: &str, waiting_at: DateTime<Utc>) {
            let fields = serde_json::json!({
                "title": "Needs you \u{b7} Failed: test-repo#8",
                "body": "test-repo#8: Look at the failure.",
                "repo": "test-repo",
                "ticket": "8",
            });
            self.conn
                .execute(
                    "INSERT INTO needs_you_notices (key, kind, fields, left_by_agent, waiting_at) \
                     VALUES (?1, 'failed', ?2, 0, ?3)",
                    rusqlite::params![key, fields.to_string(), rfc3339(waiting_at)],
                )
                .unwrap();
        }

        fn done(&self, key: &str, at: DateTime<Utc>) {
            self.conn
                .execute(
                    "UPDATE needs_you_notices SET done_at = ?2 WHERE key = ?1",
                    rusqlite::params![key, rfc3339(at)],
                )
                .unwrap();
        }

        /// A failed queue item, the request conductor is idle for; its key.
        fn failed_item(&self) -> String {
            let id = conductor_core::queue::insert_item(&self.conn, "r1", "8");
            conductor_core::queue::park_item(
                &self.conn,
                &id,
                "failed at verify",
                conductor_core::queue::ParkedFrom::Run,
                None,
                None,
                None,
            )
            .unwrap();
            let status = idle::read_idle(&self.conn, &self.config, Utc::now(), true).unwrap();
            assert_eq!(status.reason, Some(IdleReason::NeedsYou), "{status:?}");
            status.details.unwrap()["request"].clone()
        }

        /// One tick at `now`; the pushes it sent, by token, with their bodies.
        async fn tick(&self, now: DateTime<Utc>) -> Vec<(String, Value)> {
            let before = self.sender.transport().requests().len();
            tick(&self.sender, self.db.path(), &self.config, now).await;
            self.sender.transport().requests()[before..]
                .iter()
                .map(|r| {
                    let token = r.url.rsplit('/').next().unwrap().to_string();
                    (token, serde_json::from_str(&r.body).unwrap())
                })
                .collect()
        }
    }

    fn rfc3339(at: DateTime<Utc>) -> String {
        at.to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    fn kinds_sent(sent: &[(String, Value)]) -> Vec<(String, String)> {
        sent.iter()
            .map(|(t, b)| (t.clone(), b["kind"].as_str().unwrap().to_string()))
            .collect()
    }

    fn pair(token: &str, kind: &str) -> (String, String) {
        (token.to_string(), kind.to_string())
    }

    #[tokio::test]
    async fn one_idle_alert_per_spell_and_a_busy_push_when_it_ends() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        let now = Utc::now();
        fx.open_spell(now - Duration::minutes(5));

        let sent = fx.tick(now).await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "idle")]);
        let body = &sent[0].1;
        let status = idle::read_idle(&fx.conn, &fx.config, now, false).unwrap();
        assert_eq!(
            body["aps"]["alert"]["title"],
            status.title.unwrap().as_str()
        );
        assert_eq!(body["aps"]["alert"]["body"], status.body.unwrap().as_str());
        assert_eq!(body["aps"]["thread-id"], "conductor-idle");
        assert_eq!(body["reason"], "nothing_to_do");
        assert_eq!(body["url"], "conductor://queue");
        assert_eq!(body["server_ref"], "home");
        let req = fx.sender.transport().requests()[0].clone();
        assert_eq!(req.header("apns-collapse-id"), Some("conductor-idle"));

        assert!(fx.tick(now + Duration::seconds(2)).await.is_empty());

        fx.close_spell();
        let sent = fx.tick(now + Duration::seconds(4)).await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "busy")]);
        assert_eq!(sent[0].1["aps"]["content-available"], 1);
        assert!(sent[0].1["aps"].get("alert").is_none());
        assert!(fx.tick(now + Duration::seconds(6)).await.is_empty());

        // A new spell is alerted again.
        fx.open_spell(now + Duration::minutes(1));
        let sent = fx.tick(now + Duration::minutes(5)).await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "idle")]);
    }

    #[tokio::test]
    async fn each_request_gets_one_alert_and_a_background_push_when_it_is_done() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        let now = Utc::now();
        fx.notice("item|Q1|failed", now - Duration::minutes(1));

        let sent = fx.tick(now).await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "needs_you")]);
        let body = &sent[0].1;
        assert_eq!(
            body["aps"]["alert"]["title"],
            "Needs you \u{b7} Failed: test-repo#8"
        );
        assert_eq!(body["aps"]["thread-id"], "test-repo#8");
        assert_eq!(body["request"], "item|Q1|failed");
        assert_eq!(body["request_kind"], "failed");
        assert_eq!(body["url"], "conductor://queue/items/Q1");
        assert!(fx.tick(now + Duration::seconds(2)).await.is_empty());

        fx.done("item|Q1|failed", now + Duration::seconds(3));
        let sent = fx.tick(now + Duration::seconds(4)).await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "needs_you_done")]);
        assert_eq!(sent[0].1["request"], "item|Q1|failed");
        assert_eq!(sent[0].1["aps"]["content-available"], 1);
        assert!(fx.tick(now + Duration::seconds(6)).await.is_empty());
    }

    #[tokio::test]
    async fn a_request_done_before_its_alert_went_out_sends_nothing() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        let now = Utc::now();
        fx.notice("item|Q1|failed", now - Duration::minutes(1));
        fx.done("item|Q1|failed", now);
        assert!(fx.tick(now).await.is_empty());
    }

    #[tokio::test]
    async fn a_request_told_of_long_ago_is_claimed_without_sending() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        let now = Utc::now();
        fx.notice("item|Q1|failed", now - Duration::days(2));
        assert!(fx.tick(now).await.is_empty());
        assert!(fx.tick(now + Duration::seconds(2)).await.is_empty());
    }

    #[tokio::test]
    async fn no_second_alert_from_idle_for_a_request_already_alerted() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        fx.device(IDLE_ONLY, &["idle"]);
        let key = fx.failed_item();
        let now = Utc::now();
        fx.notice(&key, now - Duration::minutes(5));
        fx.open_spell(now - Duration::minutes(5));

        let mut sent = kinds_sent(&fx.tick(now).await);
        sent.sort();
        // The device that takes both gets the request's alert only; the other the idle one.
        assert_eq!(sent, [pair(BOTH, "needs_you"), pair(IDLE_ONLY, "idle")]);
        assert!(fx.tick(now + Duration::seconds(2)).await.is_empty());
    }

    #[tokio::test]
    async fn the_idle_alert_for_a_request_waits_for_its_notice_then_goes_without_it() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        let key = fx.failed_item();
        let since = Utc::now();
        fx.open_spell(since);

        assert!(fx.tick(since + Duration::seconds(5)).await.is_empty());
        // The notice is written within the hold: the request's alert, and no idle one.
        fx.notice(&key, since + Duration::seconds(8));
        let sent = fx.tick(since + Duration::seconds(10)).await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "needs_you")]);
        assert!(fx.tick(since + Duration::seconds(40)).await.is_empty());
    }

    #[tokio::test]
    async fn the_idle_alert_goes_after_the_hold_when_no_notice_comes() {
        let fx = Fx::new();
        fx.device(BOTH, &["needs_you", "idle"]);
        let key = fx.failed_item();
        let since = Utc::now();
        fx.open_spell(since);

        assert!(fx.tick(since + Duration::seconds(5)).await.is_empty());
        let sent = fx
            .tick(since + Duration::seconds(NEEDS_YOU_HOLD_SECS + 1))
            .await;
        assert_eq!(kinds_sent(&sent), [pair(BOTH, "idle")]);
        assert_eq!(sent[0].1["reason"], "needs_you");
        let item = key.split('|').nth(1).unwrap();
        assert_eq!(sent[0].1["url"], format!("conductor://queue/items/{item}"));
    }

    #[tokio::test]
    async fn a_device_that_left_a_kind_out_gets_none_of_it() {
        let fx = Fx::new();
        fx.device(IDLE_ONLY, &["idle"]);
        fx.device(NEEDS_YOU_ONLY, &["needs_you"]);
        let now = Utc::now();
        fx.notice("item|Q1|failed", now - Duration::minutes(1));
        fx.open_spell(now - Duration::minutes(5));

        let mut sent = kinds_sent(&fx.tick(now).await);
        sent.sort();
        assert_eq!(
            sent,
            [pair(IDLE_ONLY, "idle"), pair(NEEDS_YOU_ONLY, "needs_you")]
        );
        fx.close_spell();
        fx.done("item|Q1|failed", now);
        let mut sent = kinds_sent(&fx.tick(now + Duration::seconds(2)).await);
        sent.sort();
        assert_eq!(
            sent,
            [
                pair(IDLE_ONLY, "busy"),
                pair(NEEDS_YOU_ONLY, "needs_you_done")
            ]
        );
    }

    #[tokio::test]
    async fn a_token_apns_says_is_gone_is_removed() {
        let fx = Fx::with(StubTransport::answering(|req| {
            if req.url.ends_with(BOTH) {
                (410, r#"{"reason":"Unregistered"}"#.into())
            } else {
                (400, r#"{"reason":"BadDeviceToken"}"#.into())
            }
        }));
        fx.device(BOTH, &["idle"]);
        fx.device(IDLE_ONLY, &["idle"]);
        fx.device(NEEDS_YOU_ONLY, &["needs_you"]);
        let now = Utc::now();
        fx.open_spell(now - Duration::minutes(5));
        fx.tick(now).await;
        let left: Vec<String> = push_devices::list(&fx.conn)
            .unwrap()
            .into_iter()
            .map(|d| d.token)
            .collect();
        assert_eq!(left, [NEEDS_YOU_ONLY]);
    }

    #[tokio::test]
    async fn without_apple_push_configured_nothing_is_claimed_or_sent() {
        let mut fx = Fx::new();
        fx.config.notifications.apns = None;
        fx.device(BOTH, &["needs_you", "idle"]);
        let now = Utc::now();
        fx.notice("item|Q1|failed", now - Duration::minutes(1));
        fx.open_spell(now - Duration::minutes(5));
        assert!(collect(&fx.conn, &fx.config, now).unwrap().is_empty());
        assert!(fx.tick(now).await.is_empty());
        assert_eq!(read_sent(&fx.conn).unwrap(), None);
        let claimed = notification_claimed(
            &fx.conn,
            &format!("item|Q1|failed|{}", rfc3339(now - Duration::minutes(1))),
            WAITING_CLAIM_TYPE,
        )
        .unwrap();
        assert!(!claimed);
    }
}

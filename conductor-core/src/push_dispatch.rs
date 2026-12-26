//! What to push to the iPhone app, decided from the database the TUI and the API server share
//! (#4045). The API server sends it; this module holds the rules and the claims, so another
//! dispatcher can reuse them.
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

use chrono::{DateTime, Duration, Utc};
use rusqlite::{named_params, Connection, OptionalExtension, Transaction, TransactionBehavior};

use crate::config::Config;
use crate::error::Result;
use crate::idle::{self, IdleReason, IdleStatus};
use crate::notify::needs_you::{done_notices_since, has_notice, open_notices_for_push, PushNotice};
use crate::notify::{is_recent, notification_claimed, try_claim_notification, NOTIFY_MAX_AGE_SECS};
use crate::push_devices::{self, PushDevice, KIND_NEEDS_YOU};
use crate::waits::parse_since;

/// The `_conductor_meta` key of the idle spell last alerted for: its `since`.
pub const IDLE_SENT_KEY: &str = "apns_idle_sent";
/// `notification_log.event_type` of a request's alert.
pub const WAITING_CLAIM_TYPE: &str = "apns_needs_you_waiting";
/// `notification_log.event_type` of a request's `needs_you_done` push.
pub const DONE_CLAIM_TYPE: &str = "apns_needs_you_done";
/// How long an idle alert with the reason `needs_you` waits for the request's notice: three of
/// the needs-you notifier's 10-second polls.
pub const NEEDS_YOU_HOLD_SECS: i64 = 30;

/// What one push says, before it is built into a notification.
#[derive(Debug, Clone)]
pub enum PushWhat {
    /// A request needs a person: its alert.
    NeedsYou(PushNotice),
    /// A request is gone: the background push that removes it, with the request's key.
    NeedsYouDone(String),
    /// Conductor is idle: the alert.
    Idle(IdleStatus),
    /// The idle spell ended.
    Busy,
}

/// One push to send, and the devices that may take it (the sender keeps those that take its kind).
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub what: PushWhat,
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
            what: PushWhat::NeedsYou(notice),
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
            what: PushWhat::NeedsYouDone(notice.key.clone()),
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
                what: PushWhat::Idle(status),
                devices,
            }))
        }
        None if sent.is_some() => {
            if !swap_sent(conn, sent.as_deref(), None)? {
                return Ok(None);
            }
            Ok(Some(Outgoing {
                what: PushWhat::Busy,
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

pub fn read_sent(conn: &Connection) -> Result<Option<String>> {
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

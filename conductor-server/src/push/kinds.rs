//! The kinds of push, each built as a [`Notice`]: what the sender sends, without it knowing.
//!
//! - `idle`: an alert when an idle spell opens, and a background `busy` push when it ends;
//! - `needs_you`: an alert for each `needs_you.waiting`, and a background `needs_you_done` push
//!   for its `needs_you.done`.

use conductor_core::idle::{IdleReason, IdleStatus};
use conductor_core::notify::needs_you::{app_target, PushNotice, APP_QUEUE_TARGET};
use conductor_core::push_devices::{KIND_IDLE, KIND_NEEDS_YOU};
use sha2::{Digest, Sha256};

use super::notice::Notice;

/// The thread and collapse ID of the idle alert: a new spell replaces the old notification.
pub const IDLE_THREAD: &str = "conductor-idle";
/// The thread of a request with neither a repo nor a ticket.
const NEEDS_YOU_THREAD: &str = "needs-you";
/// APNs takes a collapse ID of at most this many bytes.
const COLLAPSE_ID_MAX_BYTES: usize = 64;

/// The app's target of the idle spell `status`: the blocking request for `needs_you`, else the
/// queue.
pub fn idle_url(status: &IdleStatus) -> String {
    let details = status.details.as_ref();
    let detail = |name: &str| details.and_then(|d| d.get(name)).map(String::as_str);
    match (status.reason, detail("request")) {
        (Some(IdleReason::NeedsYou), Some(key)) => app_target(key, detail("run_id")),
        _ => APP_QUEUE_TARGET.to_string(),
    }
}

/// The alert of the idle spell `status`, with the text of `conductor.idle`.
pub fn idle(status: &IdleStatus) -> Notice {
    let reason = status.reason.map(IdleReason::as_str).unwrap_or_default();
    Notice::alert(
        KIND_IDLE,
        status.title.clone().unwrap_or_default(),
        status.body.clone().unwrap_or_default(),
    )
    .thread(IDLE_THREAD)
    .collapse(IDLE_THREAD)
    .with("kind", "idle")
    .with("reason", reason)
    .with("url", idle_url(status))
}

/// The background push when the spell ends, so the app can remove the idle notification.
pub fn busy() -> Notice {
    Notice::background(KIND_IDLE).with("kind", "busy")
}

/// The collapse ID of the request `key`: the key itself when it fits APNs' 64 bytes, else `ny-`
/// and 32 hex digits of its SHA-256.
pub fn collapse_id(key: &str) -> String {
    if key.len() <= COLLAPSE_ID_MAX_BYTES {
        return key.to_string();
    }
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("ny-{hex}")
}

/// The thread of a request: `<repo>#<ticket>`, else the repo, else [`NEEDS_YOU_THREAD`].
fn thread(notice: &PushNotice) -> String {
    let field = |name: &str| notice.fields.get(name).filter(|v| !v.is_empty());
    match (field("repo"), field("ticket")) {
        (Some(repo), Some(ticket)) => format!("{repo}#{ticket}"),
        (Some(repo), None) => repo.clone(),
        _ => NEEDS_YOU_THREAD.to_string(),
    }
}

/// The alert of the request told of in `notice`, with the title and body of its
/// `needs_you.waiting`.
pub fn needs_you(notice: &PushNotice) -> Notice {
    let field = |name: &str| notice.fields.get(name).cloned().unwrap_or_default();
    let run_id = notice.fields.get("run_id").map(String::as_str);
    Notice::alert(KIND_NEEDS_YOU, field("title"), field("body"))
        .thread(thread(notice))
        .collapse(collapse_id(&notice.key))
        .with("kind", "needs_you")
        .with("request", notice.key.clone())
        .with("request_kind", notice.kind.clone())
        .with("url", app_target(&notice.key, run_id))
}

/// The background push when the request `key` is done, so the app can remove its alert.
pub fn needs_you_done(key: &str) -> Notice {
    Notice::background(KIND_NEEDS_YOU)
        .with("kind", "needs_you_done")
        .with("request", key)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use serde_json::json;

    fn needs_you_status() -> IdleStatus {
        let details: BTreeMap<String, String> = [
            ("request", "gate|S1"),
            ("run_id", "R1"),
            ("request_kind", "gate"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        IdleStatus {
            idle: true,
            since: Some("2026-01-01T00:00:00Z".into()),
            reason: Some(IdleReason::NeedsYou),
            title: Some("Idle \u{b7} needs you".into()),
            body: Some("g1 gate: Answer the gate the run waits at.".into()),
            url: Some("https://github.com/o/r/issues/1".into()),
            details: Some(details),
        }
    }

    fn push_notice(key: &str, fields: &[(&str, &str)]) -> PushNotice {
        PushNotice {
            key: key.into(),
            kind: "failed".into(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            waiting_at: "2026-01-01T00:00:00Z".into(),
            done_at: None,
        }
    }

    #[test]
    fn the_idle_alert_has_the_spell_s_text_and_custom_data() {
        let notice = idle(&needs_you_status());
        assert_eq!(notice.kind, "idle");
        assert_eq!(notice.collapse_id.as_deref(), Some("conductor-idle"));
        assert_eq!(
            notice.payload(Some("mac")),
            json!({
                "aps": {
                    "alert": {
                        "title": "Idle \u{b7} needs you",
                        "body": "g1 gate: Answer the gate the run waits at.",
                    },
                    "sound": "default",
                    "interruption-level": "active",
                    "thread-id": "conductor-idle",
                },
                "kind": "idle",
                "reason": "needs_you",
                "url": "conductor://runs/R1/gates/S1",
                "server_ref": "mac",
            })
        );
    }

    #[test]
    fn the_idle_url_is_the_queue_for_a_reason_other_than_needs_you() {
        let mut status = needs_you_status();
        status.reason = Some(IdleReason::QueueDone);
        assert_eq!(idle(&status).data["url"], "conductor://queue");
    }

    #[test]
    fn busy_is_a_background_push_of_the_idle_kind() {
        let notice = busy();
        assert_eq!(notice.kind, "idle");
        assert_eq!(
            notice.payload(None),
            json!({"aps": {"content-available": 1}, "kind": "busy"})
        );
    }

    #[test]
    fn the_needs_you_alert_has_its_thread_collapse_id_and_custom_data() {
        let n = push_notice(
            "item|Q1|failed",
            &[
                ("title", "Needs you \u{b7} Failed: test-repo#8"),
                ("body", "test-repo#8: Look at the failure."),
                ("repo", "test-repo"),
                ("ticket", "8"),
            ],
        );
        let notice = needs_you(&n);
        assert_eq!(notice.kind, "needs_you");
        assert_eq!(notice.collapse_id.as_deref(), Some("item|Q1|failed"));
        assert_eq!(
            notice.payload(None),
            json!({
                "aps": {
                    "alert": {
                        "title": "Needs you \u{b7} Failed: test-repo#8",
                        "body": "test-repo#8: Look at the failure.",
                    },
                    "sound": "default",
                    "interruption-level": "active",
                    "thread-id": "test-repo#8",
                },
                "kind": "needs_you",
                "request": "item|Q1|failed",
                "request_kind": "failed",
                "url": "conductor://queue/items/Q1",
            })
        );
    }

    #[test]
    fn the_thread_falls_back_to_the_repo_then_needs_you() {
        let repo_only = push_notice("run|R1|failed", &[("repo", "test-repo")]);
        assert_eq!(
            needs_you(&repo_only).thread_id.as_deref(),
            Some("test-repo")
        );
        let none = push_notice("run|R1|failed", &[]);
        assert_eq!(needs_you(&none).thread_id.as_deref(), Some("needs-you"));
    }

    #[test]
    fn a_long_request_key_is_hashed_to_a_collapse_id_apns_takes() {
        let long = format!("item|{}|failed", "X".repeat(80));
        let id = collapse_id(&long);
        assert!(id.len() <= 64, "{id}");
        assert!(id.starts_with("ny-"));
        assert_eq!(id, collapse_id(&long), "the same key gives the same ID");
        assert_ne!(id, collapse_id(&format!("{long}2")));
    }

    #[test]
    fn needs_you_done_is_a_background_push_naming_the_request() {
        let notice = needs_you_done("gate|S1");
        assert_eq!(notice.kind, "needs_you");
        assert_eq!(
            notice.payload(Some("mac")),
            json!({
                "aps": {"content-available": 1},
                "kind": "needs_you_done",
                "request": "gate|S1",
                "server_ref": "mac",
            })
        );
    }
}

//! What one push says, whatever its kind: the part [`super::apns::ApnsSender`] sends.

use serde_json::{json, Map, Value};

/// An alert's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub title: String,
    pub body: String,
}

/// One push, of any kind. The sender knows nothing of what it says: the kinds build it
/// ([`super::kinds`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    /// The kind of push a device takes it as (`idle`, `needs_you`): a device whose kinds leave
    /// it out gets none of it.
    pub kind: String,
    /// The alert to show; `None` for a background push, which shows nothing.
    pub alert: Option<Alert>,
    /// `thread-id`: the alerts the phone groups together.
    pub thread_id: Option<String>,
    /// `apns-collapse-id`: a newer push with the same ID replaces the older one. At most 64 bytes.
    pub collapse_id: Option<String>,
    /// The custom data, at the top level of the payload beside `aps`.
    pub data: Map<String, Value>,
}

impl Notice {
    /// An alert of `kind` with `title` and `body`.
    pub fn alert(kind: &str, title: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            alert: Some(Alert {
                title: title.into(),
                body: body.into(),
            }),
            thread_id: None,
            collapse_id: None,
            data: Map::new(),
        }
    }

    /// A background push of `kind` (`content-available`, no alert).
    pub fn background(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
            alert: None,
            thread_id: None,
            collapse_id: None,
            data: Map::new(),
        }
    }

    pub fn thread(mut self, thread_id: impl Into<String>) -> Self {
        self.thread_id = Some(thread_id.into());
        self
    }

    pub fn collapse(mut self, collapse_id: impl Into<String>) -> Self {
        self.collapse_id = Some(collapse_id.into());
        self
    }

    /// The custom data `key`, set to `value`.
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.data.insert(key.to_string(), value.into());
        self
    }

    pub fn is_background(&self) -> bool {
        self.alert.is_none()
    }

    /// The APNs payload: `aps`, then the custom data, with `server_ref` added when the device
    /// registered one. An alert is of the normal interruption level, with no actions or category:
    /// a push says what is, and deciding means reading the plan or the PR first.
    pub fn payload(&self, server_ref: Option<&str>) -> Value {
        let aps = match &self.alert {
            Some(alert) => {
                let mut aps = json!({
                    "alert": { "title": alert.title, "body": alert.body },
                    "sound": "default",
                    "interruption-level": "active",
                });
                if let Some(thread) = &self.thread_id {
                    aps["thread-id"] = json!(thread);
                }
                aps
            }
            None => json!({ "content-available": 1 }),
        };
        let mut payload = Map::new();
        payload.insert("aps".into(), aps);
        for (k, v) in &self.data {
            payload.insert(k.clone(), v.clone());
        }
        if let Some(server_ref) = server_ref {
            payload.insert("server_ref".into(), json!(server_ref));
        }
        Value::Object(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alert_has_its_text_thread_and_the_normal_level_and_no_actions() {
        let notice = Notice::alert("idle", "Idle", "Nothing to do.")
            .thread("conductor-idle")
            .with("kind", "idle");
        let payload = notice.payload(Some("home"));
        assert_eq!(
            payload,
            json!({
                "aps": {
                    "alert": {"title": "Idle", "body": "Nothing to do."},
                    "sound": "default",
                    "interruption-level": "active",
                    "thread-id": "conductor-idle",
                },
                "kind": "idle",
                "server_ref": "home",
            })
        );
        assert!(payload["aps"].get("category").is_none());
    }

    #[test]
    fn a_background_push_has_content_available_only() {
        let payload = Notice::background("idle")
            .with("kind", "busy")
            .payload(None);
        assert_eq!(
            payload,
            json!({"aps": {"content-available": 1}, "kind": "busy"})
        );
    }
}

//! Sending one [`Notice`] to the devices that take its kind.

use conductor_core::push_devices::PushDevice;

use super::apns::{ApnsSender, Outcome, Transport};
use super::notice::Notice;

/// The first characters of a device token, enough to tell devices apart in a log.
pub fn short_token(token: &str) -> &str {
    token.get(..8).unwrap_or(token)
}

/// Send `notice` to each of `devices` that takes its kind, one after the other. Each device's
/// outcome is returned, so the caller removes the tokens that are [`Outcome::Gone`]. A failure is
/// logged and nothing more: a push is best effort.
pub async fn deliver<T: Transport>(
    sender: &ApnsSender<T>,
    devices: &[PushDevice],
    notice: &Notice,
) -> Vec<(String, Outcome)> {
    let mut outcomes = Vec::new();
    for device in devices.iter().filter(|d| d.takes(&notice.kind)) {
        let outcome = sender.send(device, notice).await;
        match &outcome {
            Outcome::Sent => {}
            Outcome::Gone => tracing::info!(
                "Apple push: the device {}… is gone, and is removed",
                short_token(&device.token)
            ),
            Outcome::Failed(why) => tracing::warn!(
                "Apple push of {} to the device {}… failed: {why}",
                notice.kind,
                short_token(&device.token)
            ),
        }
        outcomes.push((device.token.clone(), outcome));
    }
    outcomes
}

/// The tokens of `outcomes` that are gone.
pub fn gone_tokens(outcomes: &[(String, Outcome)]) -> Vec<String> {
    outcomes
        .iter()
        .filter(|(_, o)| *o == Outcome::Gone)
        .map(|(t, _)| t.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::push::test_support::{device, test_config, StubTransport};
    use conductor_core::push_devices::{self, PushEnvironment};
    use serde_json::{json, Value};

    #[tokio::test]
    async fn a_device_that_left_the_kind_out_gets_nothing() {
        let (_dir, config) = test_config();
        let sender = ApnsSender::new(config, StubTransport::ok());
        let devices = [
            device("aa11", PushEnvironment::Production, &["idle"], None),
            device("bb22", PushEnvironment::Production, &["needs_you"], None),
            device("cc33", PushEnvironment::Production, &[], None),
        ];
        let got = deliver(&sender, &devices, &Notice::background("idle")).await;
        assert_eq!(got, vec![("aa11".to_string(), Outcome::Sent)]);
        assert_eq!(sender.transport().requests().len(), 1);
    }

    #[tokio::test]
    async fn a_gone_token_is_returned_and_a_failure_is_not() {
        let (_dir, config) = test_config();
        let transport = StubTransport::answering(|req| {
            if req.url.ends_with("/aa11") {
                (410, r#"{"reason":"Unregistered"}"#.into())
            } else {
                (500, String::new())
            }
        });
        let sender = ApnsSender::new(config, transport);
        let devices = [
            device("aa11", PushEnvironment::Production, &["idle"], None),
            device("bb22", PushEnvironment::Production, &["idle"], None),
        ];
        let got = deliver(&sender, &devices, &Notice::background("idle")).await;
        assert_eq!(gone_tokens(&got), vec!["aa11".to_string()]);
        assert!(matches!(got[1].1, Outcome::Failed(_)));
    }

    /// A third kind of push goes through the sender as it is: only the notice and a device that
    /// takes the kind are new (#4045).
    #[tokio::test]
    async fn a_third_kind_goes_through_the_unchanged_sender() {
        let (_dir, config) = test_config();
        let sender = ApnsSender::new(config, StubTransport::ok());
        let notice = Notice::alert("queue_done", "Queue done", "1.4.0: 6 merged.")
            .thread("queue")
            .collapse("queue-done")
            .with("kind", "queue_done")
            .with("milestone", "1.4.0");
        // The store takes the new kind as it is.
        let conn = conductor_core::test_helpers::create_test_conn();
        let now = chrono::Utc::now();
        let kinds = |k: &[&str]| k.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        push_devices::store(
            &conn,
            "aa11",
            PushEnvironment::Production,
            &kinds(&["queue_done"]),
            Some("home"),
            now,
        )
        .unwrap();
        push_devices::store(
            &conn,
            "bb22",
            PushEnvironment::Production,
            &kinds(&["idle", "needs_you"]),
            None,
            now,
        )
        .unwrap();
        let devices = push_devices::list(&conn).unwrap();
        let got = deliver(&sender, &devices, &notice).await;
        assert_eq!(got, vec![("aa11".to_string(), Outcome::Sent)]);
        let req = &sender.transport().requests()[0];
        assert_eq!(req.header("apns-push-type"), Some("alert"));
        assert_eq!(req.header("apns-collapse-id"), Some("queue-done"));
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["kind"], "queue_done");
        assert_eq!(body["milestone"], "1.4.0");
        assert_eq!(body["server_ref"], "home");
        assert_eq!(
            body["aps"]["alert"],
            json!({"title": "Queue done", "body": "1.4.0: 6 merged."})
        );
    }
}

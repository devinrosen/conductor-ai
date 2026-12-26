//! Apple push from the API server to the iPhone app (#4045).
//!
//! - [`notice`]: one push, whatever its kind;
//! - [`apns`]: signing it and sending it to one device, through a [`apns::Transport`];
//! - [`kinds`]: the kinds, `idle` and `needs_you`, each built as a notice;
//! - [`deliver`]: one notice to the devices that take its kind;
//! - [`dispatch`]: what to push, read from the database the TUI and the server share, and the
//!   task that sends it.
//!
//! With no `[notifications.apns]` nothing is sent.

pub mod apns;
pub mod deliver;
pub mod dispatch;
pub mod kinds;
pub mod notice;

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::Mutex;

    use conductor_core::config::ApnsConfig;
    use conductor_core::push_devices::{PushDevice, PushEnvironment};

    use super::apns::{Request, Transport};

    /// A P-256 key made for these tests only, in Apple's `.p8` form. It signs nothing real.
    pub(crate) const TEST_KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgb4LupDQnFmH5oLRH
7k9hO6sTZbVRtWrW53GQkBrzuAShRANCAATCuqdGv4iNs/2kmm1FH+XK8AajQzZa
fVbMlPGgSRb89bi9Pwb9T7y2hqfmjOhQWJMKaO2feiTM5i5UqJbtD0DN
-----END PRIVATE KEY-----
";

    /// The public half of [`TEST_KEY_PEM`], to verify a token with.
    pub(crate) const TEST_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEwrqnRr+IjbP9pJptRR/lyvAGo0M2
Wn1WzJTxoEkW/PW4vT8G/U+8toan5ozoUFiTCmjtn3okzOYuVKiW7Q9AzQ==
-----END PUBLIC KEY-----
";

    /// `[notifications.apns]` with [`TEST_KEY_PEM`] in a file of the returned folder.
    pub(crate) fn test_config() -> (tempfile::TempDir, ApnsConfig) {
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("AuthKey_KEYID12345.p8");
        std::fs::write(&key_path, TEST_KEY_PEM).unwrap();
        let config = ApnsConfig {
            key_path,
            key_id: "KEYID12345".into(),
            team_id: "TEAMID1234".into(),
            bundle_id: "com.example.conductor".into(),
        };
        (dir, config)
    }

    pub(crate) fn device(
        token: &str,
        environment: PushEnvironment,
        kinds: &[&str],
        server_ref: Option<&str>,
    ) -> PushDevice {
        PushDevice {
            token: token.into(),
            environment,
            kinds: kinds.iter().map(|k| k.to_string()).collect(),
            server_ref: server_ref.map(String::from),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    type Answer = Box<dyn Fn(&Request) -> (u16, String) + Send + Sync>;

    /// The HTTP call, stubbed: it records each request and answers with `answer`.
    pub(crate) struct StubTransport {
        sent: Mutex<VecDeque<Request>>,
        answer: Answer,
    }

    impl StubTransport {
        /// Answers `200` to every request.
        pub(crate) fn ok() -> Self {
            Self::answering(|_| (200, String::new()))
        }

        pub(crate) fn answering(
            answer: impl Fn(&Request) -> (u16, String) + Send + Sync + 'static,
        ) -> Self {
            Self {
                sent: Mutex::new(VecDeque::new()),
                answer: Box::new(answer),
            }
        }

        /// The requests posted so far, in order.
        pub(crate) fn requests(&self) -> Vec<Request> {
            self.sent.lock().unwrap().iter().cloned().collect()
        }
    }

    impl Transport for StubTransport {
        fn post(
            &self,
            request: Request,
        ) -> impl Future<Output = Result<(u16, String), String>> + Send {
            let answer = (self.answer)(&request);
            self.sent.lock().unwrap().push_back(request);
            async move { Ok(answer) }
        }
    }
}

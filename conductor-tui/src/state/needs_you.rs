//! The Needs you list (#3930): every open person request, from
//! [`conductor_core::needs_you::needs_you_and_resources`], and one summary line for the
//! resource waits. [`load_needs_you`] reads the database, so it runs only on a background
//! thread; the main thread keeps the [`NeedsYouView`] it sends back.

use chrono::{DateTime, Local, Utc};
use rusqlite::Connection;

use conductor_core::config::Config;
use conductor_core::needs_you::{
    answer_target, needs_you_and_resources, AnswerTarget, NeedsYou, NeedsYouEntry,
};
use conductor_core::waits::{parse_since, ResourceWait};

impl NeedsYouView {
    /// A view of a failed load: no rows, the reason in `error`.
    pub fn failed(error: String) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

/// What the Needs you pane shows: one row per open person request, oldest first, and the
/// resource waits as one line.
#[derive(Debug, Clone, Default)]
pub struct NeedsYouView {
    pub rows: Vec<NeedsYouRow>,
    /// `3 waiting: 1 merge, 1 slot, usage until 4:00 pm`; `None` when nothing waits on a
    /// resource.
    pub resource_summary: Option<String>,
    /// Why the last load failed. The main thread then keeps the previous rows.
    pub error: Option<String>,
}

/// One person request.
#[derive(Debug, Clone)]
pub struct NeedsYouRow {
    /// The kind, as plain text (`PersonRequestKind::label`).
    pub label: &'static str,
    /// `<repo>#<ticket>`, else the run id, else the subject's id.
    pub subject: String,
    /// What the person is asked to do.
    pub asks: String,
    /// The note of a claim on the request, when it has one.
    pub claim_note: Option<String>,
    /// When the wait began.
    pub since: String,
    /// What Enter and `f` do on the row.
    pub target: NeedsYouTarget,
}

/// What a row's request is answered with, loaded with the row so a key press doesn't read
/// the database on the main thread: core's answer, or why looking it up failed.
#[derive(Debug, Clone)]
pub enum NeedsYouTarget {
    /// The lookup's result.
    Answer(AnswerTarget),
    /// The lookup failed; Enter shows why.
    Failed(String),
}

impl NeedsYouTarget {
    /// The pane title's hint for a selected row of this target.
    pub fn hint(&self) -> &'static str {
        match self {
            Self::Answer(AnswerTarget::Gate { .. }) => "Enter:approve/reject",
            Self::Answer(AnswerTarget::Question(_)) => "Enter/f:answer",
            Self::Answer(AnswerTarget::Queue { .. }) => "Enter:show command",
            Self::Answer(AnswerTarget::Gone) => "Enter:refresh",
            Self::Answer(AnswerTarget::Nothing { .. }) => "Enter:show what it asks",
            Self::Answer(AnswerTarget::InSession { .. }) => "Enter:show where to answer",
            Self::Failed(_) => "Enter:show error",
        }
    }
}

/// The Needs you list. Reads the database: call it only on a background thread. A failure
/// is returned in `error`, not as an empty list.
pub fn load_needs_you(conn: &Connection, config: &Config) -> NeedsYouView {
    match needs_you_and_resources(conn, config) {
        Ok((needs, resources)) => NeedsYouView {
            rows: build_rows(&needs, |entry| target(conn, entry)),
            resource_summary: resource_summary(&resources, Utc::now()),
            error: None,
        },
        Err(e) => {
            tracing::warn!("needs-you: loading the list failed: {e}");
            NeedsYouView::failed(format!("Needs you: loading failed: {e}"))
        }
    }
}

/// One row per request of `needs`, in its order, with the target `target` gives.
pub fn build_rows(
    needs: &NeedsYou,
    mut target: impl FnMut(&NeedsYouEntry) -> NeedsYouTarget,
) -> Vec<NeedsYouRow> {
    needs
        .requests
        .iter()
        .map(|entry| NeedsYouRow {
            label: entry.request.kind.label(),
            subject: entry.subject_label(),
            asks: entry.request.asks.clone(),
            claim_note: entry
                .request
                .claim
                .as_ref()
                .and_then(|c| c.note.clone())
                .filter(|n| !n.trim().is_empty()),
            since: entry.request.since.clone(),
            target: target(entry),
        })
        .collect()
}

/// What answers `entry`'s request, from core. A failed lookup becomes
/// [`NeedsYouTarget::Failed`], not `Gone`, so it isn't read as an answered request.
fn target(conn: &Connection, entry: &NeedsYouEntry) -> NeedsYouTarget {
    match answer_target(conn, &entry.request) {
        Ok(answer) => NeedsYouTarget::Answer(answer),
        Err(e) => NeedsYouTarget::Failed(format!("Looking up the answer failed: {e}")),
    }
}

/// The resource waits as one line, `3 waiting: 1 merge, 1 slot, usage until 4:00 pm`: a count
/// per kind in a fixed order, the stopped runner without a count, and the usage hold with the
/// latest reset time. `None` when nothing waits on a resource.
pub fn resource_summary(waits: &[ResourceWait], now: DateTime<Utc>) -> Option<String> {
    if waits.is_empty() {
        return None;
    }
    let count = |f: fn(&ResourceWait) -> bool| waits.iter().filter(|w| f(w)).count();
    let counted = [
        (
            "blocker",
            count(|w| matches!(w, ResourceWait::Blocker { .. })),
        ),
        ("merge", count(|w| matches!(w, ResourceWait::Merge { .. }))),
        ("slot", count(|w| matches!(w, ResourceWait::Slot { .. }))),
        ("PR checks", count(|w| matches!(w, ResourceWait::PrChecks))),
        (
            "in line",
            count(|w| matches!(w, ResourceWait::InLine { .. })),
        ),
        (
            "start held",
            count(|w| matches!(w, ResourceWait::StartHeld { .. })),
        ),
        (
            "retrying",
            count(|w| matches!(w, ResourceWait::TransientRetry { .. })),
        ),
        (
            "base conflict",
            count(|w| matches!(w, ResourceWait::BaseConflict { .. })),
        ),
        (
            "paused",
            count(|w| matches!(w, ResourceWait::Paused { .. })),
        ),
    ];
    let mut parts: Vec<String> = counted
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(what, n)| format!("{n} {what}"))
        .collect();
    if waits
        .iter()
        .any(|w| matches!(w, ResourceWait::RunnerStopped))
    {
        parts.push("runner stopped".to_string());
    }
    let latest_reset = waits
        .iter()
        .filter_map(|w| match w {
            ResourceWait::Usage { resets_at } => Some(resets_at.as_str()),
            _ => None,
        })
        .max_by_key(|s| parse_since(s));
    if let Some(resets_at) = latest_reset {
        parts.push(format!("usage until {}", local_time(resets_at, now)));
    }
    Some(format!("{} waiting: {}", waits.len(), parts.join(", ")))
}

/// `at` in local time, `4:00 pm`, prefixed with `Dec 17 ` when it isn't today's date; the raw
/// string when it can't be read.
fn local_time(at: &str, now: DateTime<Utc>) -> String {
    let Some(parsed) = parse_since(at) else {
        return at.to_string();
    };
    let local = parsed.with_timezone(&Local);
    if local.date_naive() == now.with_timezone(&Local).date_naive() {
        local.format("%-I:%M %P").to_string()
    } else {
        local.format("%b %-d %-I:%M %P").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::agent::AgentManager;
    use conductor_core::needs_you::RequestAbout;
    use conductor_core::waits::{Claim, Claimant, PersonRequest, PersonRequestKind, Subject};

    fn now() -> DateTime<Utc> {
        conductor_core::test_helpers::t0()
    }

    #[test]
    fn no_resource_waits_give_no_summary() {
        assert_eq!(resource_summary(&[], now()), None);
    }

    #[test]
    fn the_summary_counts_each_kind_in_order() {
        let waits = vec![
            ResourceWait::Slot {
                after_step: "plan".into(),
                pool: "agent".into(),
                step: "implement".into(),
                answered_gate: Some("plan".into()),
            },
            ResourceWait::Merge {
                ticket: "r#1".into(),
                pr: Some(3),
            },
            ResourceWait::InLine { position: 1 },
            ResourceWait::InLine { position: 2 },
            ResourceWait::StartHeld {
                reason: "r#4 is checked first".into(),
            },
            ResourceWait::RunnerStopped,
            ResourceWait::Blocker {
                tickets: vec!["r#2".into()],
            },
        ];
        assert_eq!(
            resource_summary(&waits, now()).as_deref(),
            Some("7 waiting: 1 blocker, 1 merge, 1 slot, 2 in line, 1 start held, runner stopped")
        );
    }

    #[test]
    fn the_usage_hold_shows_its_latest_reset() {
        let n = now();
        let early = (n + chrono::Duration::minutes(1)).to_rfc3339();
        let late = (n + chrono::Duration::minutes(2)).to_rfc3339();
        let waits = vec![
            ResourceWait::Usage { resets_at: early },
            ResourceWait::Usage {
                resets_at: late.clone(),
            },
        ];
        assert_eq!(
            resource_summary(&waits, n),
            Some(format!("2 waiting: usage until {}", local_time(&late, n)))
        );
        let bad = vec![ResourceWait::Usage {
            resets_at: "soon".into(),
        }];
        assert_eq!(
            resource_summary(&bad, n).as_deref(),
            Some("1 waiting: usage until soon")
        );
    }

    fn entry(
        kind: PersonRequestKind,
        subject: Subject,
        about: RequestAbout,
        claim: Option<Claim>,
    ) -> NeedsYouEntry {
        NeedsYouEntry {
            request: PersonRequest::new(
                kind,
                subject,
                None,
                "2026-12-16T10:00:00Z".into(),
                vec![],
                claim,
            ),
            about,
            handling: Default::default(),
        }
    }

    #[test]
    fn rows_show_the_label_subject_and_claim_note() {
        let needs = NeedsYou {
            requests: vec![
                entry(
                    PersonRequestKind::Failed,
                    Subject::QueueItem { id: "q1".into() },
                    RequestAbout {
                        repo: Some("conductor-ai".into()),
                        ticket: Some("3924".into()),
                        ..RequestAbout::default()
                    },
                    Some(Claim {
                        by: Claimant::Agent {
                            session: "s1".into(),
                        },
                        note: Some("fixing the flaky test".into()),
                        since: "2026-12-16T10:00:00Z".into(),
                        until: None,
                    }),
                ),
                entry(
                    PersonRequestKind::Gate,
                    Subject::Run { id: "r1".into() },
                    RequestAbout {
                        run_id: Some("run-9".into()),
                        ..RequestAbout::default()
                    },
                    None,
                ),
                entry(
                    PersonRequestKind::Question,
                    Subject::AgentRun { id: "a1".into() },
                    RequestAbout::default(),
                    None,
                ),
            ],
        };
        let rows = build_rows(&needs, |_| NeedsYouTarget::Answer(AnswerTarget::Gone));
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.label, r.subject.as_str(), r.claim_note.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("Failed", "conductor-ai#3924", Some("fixing the flaky test")),
                ("Gate", "run-9", None),
                ("Question", "a1", None),
            ]
        );
        assert_eq!(rows[0].asks, PersonRequestKind::Failed.asks());
        assert_eq!(rows[0].since, "2026-12-16T10:00:00Z");
    }

    #[test]
    fn load_finds_the_gate_and_the_question_to_answer() {
        use conductor_core::test_helpers::{
            insert_test_agent_run, insert_test_approval_gate, insert_test_wf_run, setup_db,
        };
        let conn = setup_db();
        insert_test_wf_run(&conn, "g1", "my-flow", "waiting", None);
        insert_test_approval_gate(
            &conn,
            "g1-gate",
            "g1",
            0,
            "2026-12-16T10:00:00Z",
            "waiting",
            None,
            None,
            None,
        );
        insert_test_agent_run(&conn, "a1", "w1");
        let fb = AgentManager::new(&conn)
            .request_feedback("a1", "Which base?", None)
            .unwrap();

        let view = load_needs_you(&conn, &Config::default());
        let gate = view
            .rows
            .iter()
            .find(|r| matches!(r.target, NeedsYouTarget::Answer(AnswerTarget::Gate { .. })))
            .expect("a gate row");
        match &gate.target {
            NeedsYouTarget::Answer(AnswerTarget::Gate {
                run_id, step_id, ..
            }) => {
                assert_eq!(run_id, "g1");
                assert_eq!(step_id, "g1-gate");
            }
            other => panic!("{other:?}"),
        }
        let question = view
            .rows
            .iter()
            .find(|r| matches!(r.target, NeedsYouTarget::Answer(AnswerTarget::Question(_))))
            .expect("a question row");
        assert_eq!(question.label, "Question");
        match &question.target {
            NeedsYouTarget::Answer(AnswerTarget::Question(q)) => assert_eq!(q.id, fb.id),
            other => panic!("{other:?}"),
        }
    }

    /// A failed run outside the queue (#4637) shows the command that answers it.
    #[test]
    fn load_finds_the_command_for_a_failed_run() {
        use conductor_core::test_helpers::{
            insert_test_wf_run, make_test_wf_run_resumable, set_test_wf_run_repo,
            set_test_wf_run_times, setup_db,
        };
        let conn = setup_db();
        insert_test_wf_run(&conn, "f1", "release", "failed", Some("boom"));
        set_test_wf_run_repo(&conn, "f1", "r1");
        let ended = Utc::now().to_rfc3339();
        set_test_wf_run_times(&conn, "f1", &ended, Some(&ended));
        let command = |conn: &Connection| {
            let view = load_needs_you(conn, &Config::default());
            assert_eq!(view.rows.len(), 1);
            match &view.rows[0].target {
                NeedsYouTarget::Answer(AnswerTarget::Queue { command }) => command.clone(),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            command(&conn).as_deref(),
            Some("conductor workflow dismiss f1")
        );
        make_test_wf_run_resumable(&conn, "f1");
        assert_eq!(
            command(&conn).as_deref(),
            Some("conductor workflow resume f1")
        );
    }
}

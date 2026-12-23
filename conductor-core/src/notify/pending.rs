//! `feedback.requested` and `gate.waiting`: an agent or a workflow gate waits for a person.
//!
//! Only gates that wait for a person are announced: the pollers list them with
//! [`list_person_waiting_gates`](crate::workflow::list_person_waiting_gates), so a `pr_checks`,
//! `pr_approval` or quality gate, which waits on a resource, sends no `gate.waiting` (#3928).
//! Each alert names the gate's person request kind.
//!
//! The TUI and web pollers each list the pending items and call [`PendingNotifier::poll`],
//! which claims every new item in `notification_log` and fires hooks for the ones it won.
//! With both running, each item is therefore announced once.
//!
//! A gate has one claim, `(step_id, "gate_waiting")`, whether it is announced alone or in a
//! grouped alert. An alert covers only the gates its process won, so pollers that see a
//! run's gates at different moments never announce the same gate twice.

use std::collections::HashSet;

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;

use crate::agent::FeedbackRequest;
use crate::config::NotificationConfig;
use crate::db::immediate;
use crate::error::Result;
use crate::waits::{person_kind_of_gate, PersonRequestKind};
use crate::workflow::{GateType, WorkflowRunStep};

use super::gates::{
    gate_event, grouped_gate_event, should_notify_gate, GateNotificationParams,
    GroupedGateNotificationParams,
};
use super::runs::{feedback_event, feedback_run_contexts, FeedbackNotificationParams};
use super::{
    is_recent, notification_sink_configured, parse_target_label, try_claim_notification,
    NotifyHooks, NOTIFY_MAX_AGE_SECS,
};

/// `notification_log.event_type` for hook delivery of `gate.waiting`, keyed by step id.
pub const GATE_WAITING_EVENT_TYPE: &str = "gate_waiting";

/// `notification_log.event_type` for hook delivery of `feedback.requested`, keyed by
/// request id.
pub const FEEDBACK_REQUESTED_EVENT_TYPE: &str = "feedback_requested";

/// `(step, workflow_name, target_label)`, as
/// [`list_person_waiting_gates`](crate::workflow::list_person_waiting_gates) returns it.
pub type WaitingGate = (WorkflowRunStep, String, Option<String>);

/// What one [`PendingNotifier::poll`] handed to hook dispatch.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PendingFired {
    /// Feedback request ids, one alert each.
    pub feedback: Vec<String>,
    /// The step ids each gate alert covers: one id for a single alert, more for a grouped one.
    pub gates: Vec<Vec<String>>,
}

/// Fires `feedback.requested` and `gate.waiting` once per item. Holds the ids already
/// handled so a steady poll doesn't write to `notification_log` every tick.
#[derive(Debug, Default)]
pub struct PendingNotifier {
    seen_feedback: HashSet<String>,
    seen_gates: HashSet<String>,
}

impl PendingNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim the new items in `feedback` and `gates` and fire hooks for those won.
    ///
    /// Both slices are the full current lists: ids missing from them are forgotten. Does
    /// nothing, and claims nothing, unless a notification sink is configured. An item whose
    /// claim fails isn't announced and is retried on the next poll.
    pub fn poll(
        &mut self,
        conn: &Connection,
        config: &NotificationConfig,
        hooks: NotifyHooks<'_>,
        now: DateTime<Utc>,
        feedback: &[FeedbackRequest],
        gates: &[WaitingGate],
    ) -> PendingFired {
        if !notification_sink_configured(config, hooks) {
            return PendingFired::default();
        }
        let fired = PendingFired {
            feedback: self.poll_feedback(conn, hooks, now, feedback),
            gates: self.poll_gates(conn, config, hooks, gates),
        };

        let pending: HashSet<&str> = feedback.iter().map(|r| r.id.as_str()).collect();
        self.seen_feedback
            .retain(|id| pending.contains(id.as_str()));
        let waiting: HashSet<&str> = gates.iter().map(|(s, _, _)| s.id.as_str()).collect();
        self.seen_gates.retain(|id| waiting.contains(id.as_str()));
        fired
    }

    fn poll_feedback(
        &mut self,
        conn: &Connection,
        hooks: NotifyHooks<'_>,
        now: DateTime<Utc>,
        feedback: &[FeedbackRequest],
    ) -> Vec<String> {
        let max_age = Duration::seconds(NOTIFY_MAX_AGE_SECS);
        let mut won: Vec<&FeedbackRequest> = Vec::new();
        for req in feedback {
            if self.seen_feedback.contains(&req.id) {
                continue;
            }
            if is_recent(&req.created_at, now, max_age) {
                match try_claim_notification(conn, &req.id, FEEDBACK_REQUESTED_EVENT_TYPE) {
                    Ok(true) => won.push(req),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(feedback_id = %req.id, "feedback hook claim failed: {e}");
                        continue;
                    }
                }
            }
            self.seen_feedback.insert(req.id.clone());
        }
        if won.is_empty() {
            return Vec::new();
        }

        let run_ids: Vec<&str> = won.iter().map(|r| r.run_id.as_str()).collect();
        let contexts = feedback_run_contexts(conn, &run_ids).unwrap_or_else(|e| {
            tracing::warn!("feedback run context lookup failed: {e}");
            Default::default()
        });
        won.into_iter()
            .map(|req| {
                let ctx = contexts.get(&req.run_id).cloned().unwrap_or_default();
                let event = feedback_event(&FeedbackNotificationParams {
                    request_id: &req.id,
                    run_id: &req.run_id,
                    prompt_preview: &req.prompt,
                    repo_slug: &ctx.repo_slug,
                    branch: &ctx.branch,
                    worktree_slug: ctx.worktree_slug.as_deref(),
                });
                hooks.runner_for(conn, &event).fire(&event);
                req.id.clone()
            })
            .collect()
    }

    fn poll_gates(
        &mut self,
        conn: &Connection,
        config: &NotificationConfig,
        hooks: NotifyHooks<'_>,
        gates: &[WaitingGate],
    ) -> Vec<Vec<String>> {
        // Unhandled gates by run, in list order.
        let mut by_run: Vec<(&str, Vec<&WaitingGate>)> = Vec::new();
        for gate in gates {
            let step = &gate.0;
            if self.seen_gates.contains(&step.id)
                || (hooks.is_empty() && !should_notify_gate(config, gate_type(step).as_ref()))
            {
                continue;
            }
            let run_id = step.workflow_run_id.as_str();
            match by_run.iter_mut().find(|(id, _)| *id == run_id) {
                Some((_, run_gates)) => run_gates.push(gate),
                None => by_run.push((run_id, vec![gate])),
            }
        }

        let mut fired = Vec::new();
        for (run_id, run_gates) in by_run {
            // The claims are committed before dispatch, which may run git for a trusted repo.
            let won = match claim_gates(conn, &run_gates) {
                Ok(won) => won,
                Err(e) => {
                    tracing::warn!(run_id, "gate hook claim failed: {e}");
                    continue;
                }
            };
            self.seen_gates
                .extend(run_gates.iter().map(|(s, _, _)| s.id.clone()));
            if won.is_empty() {
                continue;
            }
            fire_gates(conn, hooks, run_id, &won);
            fired.push(won.iter().map(|(s, _, _)| s.id.clone()).collect());
        }
        fired
    }
}

fn gate_type(step: &WorkflowRunStep) -> Option<GateType> {
    step.gate_type.as_deref().map(GateType::from)
}

/// Claim one run's gates in a single transaction and return those this call won.
///
/// IMMEDIATE takes the write lock up front, so another poller can't claim part of the group
/// in between. An error rolls back every claim.
fn claim_gates<'g>(conn: &Connection, gates: &[&'g WaitingGate]) -> Result<Vec<&'g WaitingGate>> {
    let tx = immediate(conn)?;
    let mut won = Vec::new();
    for &gate in gates {
        if try_claim_notification(&tx, &gate.0.id, GATE_WAITING_EVENT_TYPE)? {
            won.push(gate);
        }
    }
    tx.commit()?;
    Ok(won)
}

/// Fire one alert for `won`, the claimed gates of run `run_id`: the single form for one
/// gate, the grouped form for more.
fn fire_gates(conn: &Connection, hooks: NotifyHooks<'_>, run_id: &str, won: &[&WaitingGate]) {
    let Some((step, workflow_name, target_label)) = won.first() else {
        return;
    };
    let target_label = target_label.as_deref();
    let types: Vec<Option<GateType>> = won.iter().map(|(s, _, _)| gate_type(s)).collect();
    // The oldest won gate's kind. The list holds only gates that wait for a person, so a
    // resource gate can't come here; should one, it is announced as a plain gate.
    let kind = person_kind_of_gate(conn, step, workflow_name).unwrap_or(PersonRequestKind::Gate);
    let event = if won.len() == 1 {
        let (repo_slug, branch) = parse_target_label(target_label);
        gate_event(&GateNotificationParams {
            workflow_run_id: run_id,
            step_id: &step.id,
            step_name: &step.step_name,
            workflow_name,
            target_label,
            gate_type: types[0].as_ref(),
            gate_prompt: step.gate_prompt.as_deref(),
            repo_slug,
            branch,
            ticket_url: None,
            kind: &kind,
        })
    } else {
        grouped_gate_event(&GroupedGateNotificationParams {
            run_id,
            workflow_name,
            target_label,
            gate_types: types.iter().map(Option::as_ref).collect(),
            step_ids: won.iter().map(|(s, _, _)| s.id.as_str()).collect(),
            count: won.len(),
            kind: &kind,
        })
    };
    hooks.runner_for(conn, &event).fire(&event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentManager;
    use crate::config::{HookConfig, WorkflowNotificationConfig};
    use crate::test_helpers::{
        insert_test_agent_run, insert_test_repo, insert_test_wf_run, insert_test_worktree,
        open_test_db_file,
    };
    use crate::workflow::{
        insert_step, list_person_waiting_gates, set_step_gate_info, update_step_status,
        WorkflowStepStatus,
    };

    /// One database file with two connections, standing for the TUI and conductor's server.
    struct Fixture {
        dir: tempfile::TempDir,
        tui: Connection,
        web: Connection,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("conductor.db");
            let tui = open_test_db_file(&path);
            insert_test_repo(&tui, "r1", "test-repo", "/tmp/repo");
            insert_test_worktree(&tui, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
            insert_test_agent_run(&tui, "ar1", "w1");
            insert_test_wf_run(&tui, "run1", "wf", "running", None);
            insert_test_wf_run(&tui, "run2", "wf", "running", None);
            let web = crate::db::open_database(&path).unwrap();
            Self { dir, tui, web }
        }

        fn add_gate(&self, run_id: &str, name: &str, gate_type: GateType) -> String {
            let id = insert_step(&self.tui, run_id, name, "gate", false, 0, 0).unwrap();
            set_step_gate_info(&self.tui, &id, &gate_type, None, "1h").unwrap();
            update_step_status(
                &self.tui,
                &id,
                WorkflowStepStatus::Waiting,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            id
        }

        fn gate(&self, run_id: &str, name: &str) -> String {
            self.add_gate(run_id, name, GateType::HumanApproval)
        }

        /// The waiting gates with these ids, in this order: what a poller saw at one moment.
        fn view(&self, ids: &[&String]) -> Vec<WaitingGate> {
            let all = list_person_waiting_gates(&self.tui).unwrap();
            ids.iter()
                .map(|id| all.iter().find(|(s, _, _)| s.id == **id).unwrap().clone())
                .collect()
        }

        fn feedback(&self) -> Vec<FeedbackRequest> {
            AgentManager::new(&self.tui)
                .list_all_pending_feedback_requests()
                .unwrap()
        }

        fn claims(&self) -> i64 {
            self.tui
                .query_row("SELECT count(*) FROM notification_log", [], |r| r.get(0))
                .unwrap()
        }
    }

    /// A sink without hooks: items are claimed and reported, and nothing is spawned.
    fn enabled() -> NotificationConfig {
        NotificationConfig {
            enabled: true,
            ..Default::default()
        }
    }

    fn poll_gates(
        n: &mut PendingNotifier,
        conn: &Connection,
        gates: &[WaitingGate],
    ) -> Vec<Vec<String>> {
        n.poll(
            conn,
            &enabled(),
            NotifyHooks::none(),
            Utc::now(),
            &[],
            gates,
        )
        .gates
    }

    fn poll_feedback(
        n: &mut PendingNotifier,
        conn: &Connection,
        now: DateTime<Utc>,
        feedback: &[FeedbackRequest],
    ) -> Vec<String> {
        n.poll(conn, &enabled(), NotifyHooks::none(), now, feedback, &[])
            .feedback
    }

    /// A `pr_checks` or `pr_approval` gate waits on a resource, not a person: it isn't
    /// listed, so it sends no `gate.waiting` and takes no claim (#3928).
    #[test]
    fn a_pr_checks_or_pr_approval_gate_sends_no_gate_waiting() {
        let f = Fixture::new();
        f.add_gate("run1", "ci", GateType::PrChecks);
        f.add_gate("run1", "pr", GateType::PrApproval);
        let person = f.gate("run2", "approve");
        let gates = list_person_waiting_gates(&f.tui).unwrap();
        let fired = poll_gates(&mut PendingNotifier::new(), &f.tui, &gates);
        assert_eq!(fired, vec![vec![person]]);
        assert_eq!(f.claims(), 1);
    }

    /// Reads the lines a `gate.waiting` hook wrote to `out`, waiting for `expected` of them.
    fn hook_lines(out: &std::path::Path, expected: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut lines: Vec<String> = Vec::new();
        while lines.len() < expected && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            lines = std::fs::read_to_string(out)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
        }
        lines
    }

    /// A ticket-to-pr plan gate's alert says it asks for plan decisions (#3928).
    #[test]
    fn a_person_gate_alert_names_its_kind() {
        let fx = Fixture::new();
        insert_test_wf_run(&fx.tui, "t2p", "ticket-to-pr", "running", None);
        let gate = fx.add_gate("t2p", "plan", GateType::HumanReview);
        let out = fx.dir.path().join("kind");
        let hook = HookConfig::shell(
            "gate.waiting",
            format!(
                "echo \"$RUNKON_NOTIFY_FIELD_KIND|$RUNKON_NOTIFY_FIELD_ASKS\" >> '{}'",
                out.display()
            ),
        );
        let hooks = NotifyHooks::user_only(std::slice::from_ref(&hook));
        let gates = fx.view(&[&gate]);
        PendingNotifier::new().poll(
            &fx.tui,
            &NotificationConfig::default(),
            hooks,
            Utc::now(),
            &[],
            &gates,
        );
        let kind = PersonRequestKind::PlanDecisions;
        assert_eq!(
            hook_lines(&out, 1),
            [format!("{}|{}", kind.as_str(), kind.asks())]
        );
    }

    #[test]
    fn a_gate_waiting_title_names_the_kind() {
        let kind = PersonRequestKind::ReviewStopped;
        let event = gate_event(&GateNotificationParams {
            workflow_run_id: "run1",
            step_id: "s1",
            step_name: "approve",
            workflow_name: "iterate-pr",
            target_label: None,
            gate_type: Some(&GateType::HumanApproval),
            gate_prompt: None,
            repo_slug: "",
            branch: "",
            ticket_url: None,
            kind: &kind,
        });
        assert_eq!(
            event.title,
            "Conductor \u{2014} Gate Waiting: Review stopped"
        );
        assert_eq!(event.fields["kind"], "review_stopped");
        assert_eq!(event.fields["asks"], kind.asks());

        let grouped = grouped_gate_event(&GroupedGateNotificationParams {
            run_id: "run1",
            workflow_name: "iterate-pr",
            target_label: None,
            gate_types: vec![],
            step_ids: vec!["s1", "s2"],
            count: 2,
            kind: &kind,
        });
        assert_eq!(
            grouped.title,
            "Conductor \u{2014} Gate Waiting: Review stopped"
        );
        assert_eq!(grouped.fields["kind"], "review_stopped");
        assert_eq!(grouped.fields["asks"], kind.asks());
    }

    #[test]
    fn single_alert_then_the_other_process_sees_a_group() {
        let fx = Fixture::new();
        let (g1, g2) = (fx.gate("run1", "g1"), fx.gate("run1", "g2"));
        let (mut tui, mut web) = (PendingNotifier::new(), PendingNotifier::new());

        let first = poll_gates(&mut tui, &fx.tui, &fx.view(&[&g1]));
        assert_eq!(first, vec![vec![g1.clone()]]);
        let both = fx.view(&[&g1, &g2]);
        let second = poll_gates(&mut web, &fx.web, &both);
        assert_eq!(second, vec![vec![g2]], "g1 was already announced");
        assert!(poll_gates(&mut tui, &fx.tui, &both).is_empty());
        assert!(poll_gates(&mut web, &fx.web, &both).is_empty());
    }

    #[test]
    fn grouped_alert_then_the_other_process_sees_one_gate() {
        let fx = Fixture::new();
        let (g1, g2) = (fx.gate("run1", "g1"), fx.gate("run1", "g2"));
        let (mut tui, mut web) = (PendingNotifier::new(), PendingNotifier::new());

        let both = fx.view(&[&g1, &g2]);
        let first = poll_gates(&mut web, &fx.web, &both);
        assert_eq!(first, vec![vec![g1.clone(), g2]]);
        assert!(poll_gates(&mut tui, &fx.tui, &fx.view(&[&g1])).is_empty());
        assert!(poll_gates(&mut tui, &fx.tui, &both).is_empty());
    }

    #[test]
    fn grouped_alert_counts_only_the_gates_it_announces() {
        let fx = Fixture::new();
        let ids = [
            fx.gate("run1", "g1"),
            fx.gate("run1", "g2"),
            fx.gate("run1", "g3"),
        ];
        let out = fx.dir.path().join("fired");
        let hook = HookConfig::shell(
            "gate.waiting",
            format!(
                "echo \"$RUNKON_NOTIFY_FIELD_STEP_NAME|$RUNKON_NOTIFY_FIELD_WORKFLOW_RUN_ID|\
                 $RUNKON_NOTIFY_FIELD_STEP_ID$RUNKON_NOTIFY_FIELD_STEP_IDS\" >> '{}'",
                out.display()
            ),
        );
        let hooks = NotifyHooks::user_only(std::slice::from_ref(&hook));
        let cfg = NotificationConfig::default();

        let one = fx.view(&[&ids[0]]);
        let fired = PendingNotifier::new().poll(&fx.tui, &cfg, hooks, Utc::now(), &[], &one);
        assert_eq!(fired.gates, vec![vec![ids[0].clone()]]);
        let all = fx.view(&[&ids[0], &ids[1], &ids[2]]);
        let fired = PendingNotifier::new().poll(&fx.web, &cfg, hooks, Utc::now(), &[], &all);
        assert_eq!(fired.gates, vec![vec![ids[1].clone(), ids[2].clone()]]);

        // Hooks run on detached threads, so wait for both and ignore their order.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut lines: Vec<String> = Vec::new();
        while lines.len() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            lines = std::fs::read_to_string(&out)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect();
        }
        lines.sort();
        assert_eq!(
            lines,
            [
                format!("2 gates pending|run1|{},{}", ids[1], ids[2]),
                format!("g1|run1|{}", ids[0]),
            ]
        );
    }

    #[test]
    fn a_single_gate_alert_carries_the_gates_prompt() {
        let fx = Fixture::new();
        let id = fx.gate("run1", "human_review");
        let prompt = "1. Use \"bats\"?\n   **Default:** `no` $HOME\n\n2. Next?";
        set_step_gate_info(&fx.tui, &id, &GateType::HumanReview, Some(prompt), "72h").unwrap();
        let out = fx.dir.path().join("prompt");
        let hook = HookConfig::shell(
            "gate.waiting",
            format!(
                "printf '%s' \"$RUNKON_NOTIFY_FIELD_GATE_PROMPT\" > '{0}.tmp' && mv '{0}.tmp' '{0}'",
                out.display()
            ),
        );
        let hooks = NotifyHooks::user_only(std::slice::from_ref(&hook));
        let cfg = NotificationConfig::default();
        let gates = fx.view(&[&id]);
        PendingNotifier::new().poll(&fx.tui, &cfg, hooks, Utc::now(), &[], &gates);

        // Hooks run on detached threads.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !out.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(std::fs::read_to_string(&out).unwrap(), prompt);
    }

    #[test]
    fn later_gates_in_a_grouped_run_are_announced() {
        let fx = Fixture::new();
        let (g1, g2) = (fx.gate("run1", "g1"), fx.gate("run1", "g2"));
        let mut n = PendingNotifier::new();
        let first = poll_gates(&mut n, &fx.tui, &fx.view(&[&g1, &g2]));
        assert_eq!(first, vec![vec![g1.clone(), g2.clone()]]);

        let (g3, g4) = (fx.gate("run1", "g3"), fx.gate("run1", "g4"));
        let later = poll_gates(&mut n, &fx.tui, &fx.view(&[&g1, &g2, &g3, &g4]));
        assert_eq!(later, vec![vec![g3, g4]]);
    }

    #[test]
    fn gates_of_different_runs_are_not_grouped() {
        let fx = Fixture::new();
        let (a, b) = (fx.gate("run1", "a"), fx.gate("run2", "b"));
        let fired = poll_gates(&mut PendingNotifier::new(), &fx.tui, &fx.view(&[&a, &b]));
        assert_eq!(fired, vec![vec![a], vec![b]]);
    }

    #[test]
    fn resolved_gates_are_forgotten() {
        let fx = Fixture::new();
        let g1 = fx.gate("run1", "g1");
        let mut n = PendingNotifier::new();
        poll_gates(&mut n, &fx.tui, &fx.view(&[&g1]));
        assert_eq!(n.seen_gates.len(), 1);
        poll_gates(&mut n, &fx.tui, &[]);
        assert!(n.seen_gates.is_empty());
    }

    #[test]
    fn feedback_fires_once_across_processes_and_restarts() {
        let fx = Fixture::new();
        let id = AgentManager::new(&fx.tui)
            .request_feedback("ar1", "Allow Bash?", None)
            .unwrap()
            .id;
        let pending = fx.feedback();
        let now = Utc::now();
        let mut tui = PendingNotifier::new();
        assert_eq!(poll_feedback(&mut tui, &fx.tui, now, &pending), vec![id]);
        assert!(poll_feedback(&mut tui, &fx.tui, now, &pending).is_empty());
        let mut web = PendingNotifier::new();
        assert!(poll_feedback(&mut web, &fx.web, now, &pending).is_empty());
        let mut restarted = PendingNotifier::new();
        assert!(poll_feedback(&mut restarted, &fx.tui, now, &pending).is_empty());
    }

    #[test]
    fn stale_feedback_is_not_announced_but_a_stale_gate_is() {
        let fx = Fixture::new();
        AgentManager::new(&fx.tui)
            .request_feedback("ar1", "Allow Bash?", None)
            .unwrap();
        let g1 = fx.gate("run1", "g1");
        let later = Utc::now() + Duration::seconds(NOTIFY_MAX_AGE_SECS + 60);
        let fired = PendingNotifier::new().poll(
            &fx.tui,
            &enabled(),
            NotifyHooks::none(),
            later,
            &fx.feedback(),
            &fx.view(&[&g1]),
        );
        assert!(fired.feedback.is_empty());
        assert_eq!(fired.gates, vec![vec![g1]]);
    }

    #[test]
    fn without_a_sink_nothing_is_claimed_until_one_is_added() {
        let fx = Fixture::new();
        AgentManager::new(&fx.tui)
            .request_feedback("ar1", "Allow Bash?", None)
            .unwrap();
        let g1 = fx.gate("run1", "g1");
        let (feedback, gates) = (fx.feedback(), fx.view(&[&g1]));
        let mut n = PendingNotifier::new();
        let mut poll = |cfg: &NotificationConfig| {
            n.poll(
                &fx.tui,
                cfg,
                NotifyHooks::none(),
                Utc::now(),
                &feedback,
                &gates,
            )
        };
        assert_eq!(
            poll(&NotificationConfig::default()),
            PendingFired::default()
        );
        assert_eq!(fx.claims(), 0);
        let fired = poll(&enabled());
        assert_eq!(fired.feedback.len(), 1);
        assert_eq!(fired.gates, vec![vec![g1]]);
    }

    #[test]
    fn a_gate_type_turned_off_is_neither_claimed_nor_announced() {
        let fx = Fixture::new();
        let human = fx.gate("run1", "approve");
        let cfg = NotificationConfig {
            enabled: true,
            workflows: Some(WorkflowNotificationConfig {
                on_gate_human: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let gates = fx.view(&[&human]);
        let fired = PendingNotifier::new().poll(
            &fx.tui,
            &cfg,
            NotifyHooks::none(),
            Utc::now(),
            &[],
            &gates,
        );
        assert!(fired.gates.is_empty());
        assert_eq!(fx.claims(), 0);
    }

    /// verify-and-merge's gate before the merge (#3778), with the human gates on (the default).
    #[test]
    fn a_human_review_gate_of_a_merge_run_is_announced_once() {
        let fx = Fixture::new();
        insert_test_wf_run(&fx.tui, "merge", "verify-and-merge", "waiting", None);
        let gate = fx.add_gate("merge", "human_review", GateType::HumanReview);
        let cfg = NotificationConfig {
            enabled: true,
            workflows: Some(WorkflowNotificationConfig::default()),
            ..Default::default()
        };
        let (mut tui, mut web) = (PendingNotifier::new(), PendingNotifier::new());
        let gates = fx.view(&[&gate]);
        let poll = |n: &mut PendingNotifier, conn: &Connection| {
            n.poll(conn, &cfg, NotifyHooks::none(), Utc::now(), &[], &gates)
                .gates
        };
        assert_eq!(poll(&mut tui, &fx.tui), vec![vec![gate.clone()]]);
        assert!(poll(&mut tui, &fx.tui).is_empty());
        assert!(poll(&mut web, &fx.web).is_empty());
    }

    #[test]
    fn a_failed_claim_rolls_back_the_run_and_is_retried() {
        let fx = Fixture::new();
        AgentManager::new(&fx.tui)
            .request_feedback("ar1", "Allow Bash?", None)
            .unwrap();
        let (g1, g2) = (fx.gate("run1", "g1"), fx.gate("run1", "g2"));
        let (feedback, gates) = (fx.feedback(), fx.view(&[&g1, &g2]));
        let mut n = PendingNotifier::new();
        let mut poll = || {
            n.poll(
                &fx.tui,
                &enabled(),
                NotifyHooks::none(),
                Utc::now(),
                &feedback,
                &gates,
            )
        };
        // g1 is claimed first, then g2 and the feedback request fail.
        fx.tui
            .execute_batch(&format!(
                "CREATE TRIGGER fail_claim BEFORE INSERT ON notification_log \
                 WHEN NEW.entity_id <> '{g1}' BEGIN SELECT RAISE(ABORT, 'no'); END;"
            ))
            .unwrap();
        assert_eq!(poll(), PendingFired::default());
        assert_eq!(fx.claims(), 0, "g1's claim must be rolled back");

        fx.tui.execute_batch("DROP TRIGGER fail_claim;").unwrap();
        let fired = poll();
        assert_eq!(fired.feedback.len(), 1);
        assert_eq!(fired.gates, vec![vec![g1, g2]]);
    }
}

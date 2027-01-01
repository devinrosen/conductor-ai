//! Whether an agent may answer an item's request now, and why not (#4514): shown on each waiting
//! gate, sign-off, held check and failed item of `queue status` and `queue wait`, so an agent
//! needn't learn it by trying.
//!
//! It is worked out by [`decide`], the check that refuses an agent's call, under the watch mode
//! in force at the time of the call and the repo's `[queue.agent]`, so the two can't differ.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::authorize::{decide, repo_policy, turn_limit_retry_refusal, AgentAction};
use super::hands::gate_asks;
use super::modes::{current_mode, GateKind, WatchModeStatus};
use crate::config::Config;
use crate::error::Result;
use crate::pipeline::AgentPolicy;
use crate::queue::parking::{park_kind_at, ParkKind};
use crate::queue::QueueItem;
use crate::workflow::{GateType, WaitGateSummary};

/// Whether an agent may answer a request now: a waiting gate (its approval or rejection), a
/// sign-off (`queue approve`), a held check (`queue recheck`) or a failed or already-fixed item
/// (`queue retry`). Worked out by the check that refuses an agent's call, under the watch mode in
/// force at the time of the call and the repo's `[queue.agent]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentMay {
    /// True when an agent's call would be taken now.
    pub allowed: bool,
    /// The kinds of gate the answer gives, as `answer_gates` names them: a gate's (those of a
    /// gate only a person answers too), `pipeline` for a sign-off, and none for a retry or a
    /// recheck.
    pub kinds: Vec<GateKind>,
    /// `null` when allowed; otherwise the refusal's own text, which names the watch mode, the key
    /// and who refused: the mode, the repo's policy, or the rule that only a person answers it.
    pub reason: Option<String>,
}

/// [`AgentMay`] for `action` under the watch mode `mode`, on the repo `repo` with its `policy`.
pub fn agent_may(
    action: &AgentAction,
    mode: &WatchModeStatus,
    repo: Option<&str>,
    policy: &AgentPolicy,
) -> AgentMay {
    let reason = decide(action, &mode.mode, &mode.limits, repo, policy)
        .err()
        .map(|refusal| refusal.message);
    AgentMay {
        allowed: reason.is_none(),
        kinds: action.kinds(),
        reason,
    }
}

/// Whether `gate` asks for an answer, as the queue's person request reads it, rather than
/// waiting on checks.
fn gate_asks_an_answer(gate: &WaitGateSummary) -> bool {
    !matches!(
        GateType::from(gate.gate_type.as_str()),
        GateType::PrChecks | GateType::QualityGate
    )
}

/// The action that answers what a parked `item` asks at `now`: a sign-off, a recheck or a retry.
/// `None` for an item that asks for none of them. A gate's answer is built from what the gate
/// asks, by the caller.
fn item_action(item: &QueueItem, now: DateTime<Utc>) -> Option<AgentAction> {
    match park_kind_at(item, now)? {
        ParkKind::SignOff => Some(AgentAction::SignOff),
        ParkKind::NotReady => Some(AgentAction::Recheck),
        // Only a person starts it (#4600), in every watch mode.
        ParkKind::StartHeld => Some(AgentAction::StartHeldTicket {
            triage: crate::queue::start_hold::has_triage(&item.start_holds),
        }),
        ParkKind::Failed | ParkKind::AlreadyFixed | ParkKind::BeingFixed => {
            Some(AgentAction::Retry)
        }
        _ => None,
    }
}

/// [`AgentMay`] for each of `items` with its waiting gate, by item ID, at `now`. The mode is read
/// once, the gates in a fixed number of queries for all of them, and each repo's policy once. A
/// gate is checked on its run's repo, else on the item's, as the answer is. An item that asks for
/// none of the four has no entry.
pub fn agent_may_by_item(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    items: &[(&QueueItem, Option<&WaitGateSummary>)],
) -> Result<HashMap<String, AgentMay>> {
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    let gates: Vec<(&str, &str)> = items
        .iter()
        .filter_map(|(_, gate)| *gate)
        .filter(|gate| gate_asks_an_answer(gate))
        .map(|gate| (gate.step_id.as_str(), gate.run_id.as_str()))
        .collect();
    let asks = gate_asks(conn, &gates)?;
    let mut policies: HashMap<String, (Option<String>, AgentPolicy)> = HashMap::new();
    let mut out = HashMap::new();
    for (item, gate) in items {
        let (action, repo_id) = match gate.filter(|gate| gate_asks_an_answer(gate)) {
            Some(gate) => match asks.get(&gate.step_id) {
                Some((ask, run_repo)) => (
                    AgentAction::Gate(ask.clone()),
                    run_repo.clone().unwrap_or_else(|| item.repo_id.clone()),
                ),
                None => continue,
            },
            None => match item_action(item, now) {
                Some(action) => (action, item.repo_id.clone()),
                None => continue,
            },
        };
        if !policies.contains_key(&repo_id) {
            let policy = repo_policy(conn, &repo_id)?;
            policies.insert(repo_id.clone(), policy);
        }
        let (slug, policy) = &policies[&repo_id];
        let mut may = agent_may(&action, &mode, slug.as_deref(), policy);
        // An item stopped at its turn limit has rules of its own for an agent's retry (#4089).
        if let Some(refusal) = turn_limit_retry_refusal(
            conn,
            item,
            Some(&action),
            may.allowed,
            &mode.mode,
            &mode.limits,
            slug.as_deref(),
        )? {
            may.allowed = false;
            may.reason = Some(refusal.message);
        }
        out.insert(item.id.clone(), may);
    }
    Ok(out)
}

/// [`agent_may_by_item`], or an empty map when it fails (logged), so the items are listed all
/// the same.
pub fn agent_may_by_item_or_empty(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
    items: &[(&QueueItem, Option<&WaitGateSummary>)],
) -> HashMap<String, AgentMay> {
    agent_may_by_item(conn, config, now, items).unwrap_or_else(|e| {
        tracing::warn!("reading whether an agent may answer each item failed: {e}");
        HashMap::new()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::error::ConductorError;
    use crate::queue::start_hold::{
        StartHoldRecord, TicketHold, AGENT_REFUSAL_AUTHOR, AGENT_REFUSAL_TRIAGE,
    };
    use crate::queue::{
        answer_gate, approve_item, edit_item, park_item, recheck_item_by_id, retry_item_by_id,
        status_json_with, AlreadyFixed, Caller, CheckState, GateAnswer, IssueCloser, ParkedFrom,
        QueueState, RetryRequest, RunnerStatus, SignOff,
    };
    use crate::test_helpers::queue_fixture::check;
    use crate::test_helpers::{
        insert_test_step_output, let_agents_act, set_watch_mode, setup_db, write_pipeline_toml,
    };
    use crate::waits::test_support::{gate, queue_item, run};

    const MERGE_GATE: &str = "merge-gate";

    /// A gate whose kind a case names, and whether `night` with the night policy lets an agent
    /// answer it.
    struct GateCase {
        label: &'static str,
        workflow: &'static str,
        gate_type: &'static str,
        /// merge-gate's structured output before the gate.
        merge_gate: Option<&'static str>,
        kinds: &'static [GateKind],
        night_allows: bool,
    }

    fn gate_cases() -> Vec<GateCase> {
        use GateKind::*;
        let merge = |label, output, kinds, night_allows| GateCase {
            label,
            workflow: "prepare-merge",
            gate_type: "human_review",
            merge_gate: Some(output),
            kinds,
            night_allows,
        };
        vec![
            GateCase {
                label: "1",
                workflow: "ticket-to-pr",
                gate_type: "human_review",
                merge_gate: None,
                kinds: &[Plan],
                night_allows: true,
            },
            GateCase {
                label: "2",
                workflow: "iterate-pr",
                gate_type: "human_approval",
                merge_gate: None,
                kinds: &[ReviewStop],
                night_allows: true,
            },
            merge(
                "3",
                r#"{"asked_sign_off":true,"shown_criteria":[]}"#,
                &[Pipeline],
                true,
            ),
            merge(
                "4",
                r#"{"asked_sign_off":false,"shown_criteria":[],"asked_findings":[{}]}"#,
                &[RemovedTests],
                true,
            ),
            merge(
                "5",
                r#"{"asked_sign_off":true,"shown_criteria":[],"asked_findings":[{}]}"#,
                &[Pipeline, RemovedTests],
                true,
            ),
            // A pipeline sign-off and a criterion only a person can check.
            merge(
                "6",
                r#"{"asked_sign_off":true,"shown_criteria":["The page loads on a phone"]}"#,
                &[Pipeline],
                false,
            ),
            // A pipeline sign-off and an entry an agent says needs a person (#4785).
            merge(
                "8",
                r#"{"asked_sign_off":"true","shown_criteria":"[]","asked_needs_person":"[{\"what\":\"Delete the branch release/0.22.2 on GitHub.\"}]"}"#,
                &[Pipeline],
                false,
            ),
            // A release's gate.
            GateCase {
                label: "7",
                workflow: "release",
                gate_type: "human_approval",
                merge_gate: None,
                kinds: &[],
                night_allows: false,
            },
        ]
    }

    /// A queue item `label` of repo `r1`, gated at the waiting gate `<label>-gate` of its ticket
    /// run `<label>-run`. Returns the item's ID, the run and the gate's step.
    fn gated(conn: &Connection, case: &GateCase) -> (String, String, String) {
        let run_id = format!("{}-run", case.label);
        let step_id = format!("{}-gate", case.label);
        run(conn, &run_id, case.workflow, "waiting", None);
        if let Some(output) = case.merge_gate {
            insert_test_step_output(
                conn,
                &format!("{}-merge-gate", case.label),
                &run_id,
                MERGE_GATE,
                "script",
                1,
                "2026-12-16T09:59:00Z",
                "[]",
                output,
            );
        }
        gate(conn, &step_id, &run_id, case.gate_type, "waiting");
        let item = queue_item(conn, case.label, "gated", Some(run_id.as_str()), None);
        (item, run_id, step_id)
    }

    /// The status JSON `queue status --json` prints now, by item ID.
    fn status_items(conn: &Connection, config: &Config) -> HashMap<String, Value> {
        let now = Utc::now();
        let entries = crate::queue::snapshot_at(conn, config, now).unwrap();
        let mode = config.current_watch_mode(conn, now).unwrap();
        let may = crate::queue::agent_may_of_entries(conn, config, &entries, now);
        let json = status_json_with(
            &entries,
            &RunnerStatus::default(),
            &mode,
            &HashMap::new(),
            &may,
        );
        json["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| (item["id"].as_str().unwrap().to_string(), item.clone()))
            .collect()
    }

    fn may_of(item: &Value) -> AgentMay {
        serde_json::from_value(item["agent_may"].clone())
            .unwrap_or_else(|e| panic!("no agent_may in {item}: {e}"))
    }

    /// The refusal's text when an agent's call is refused, else `None`.
    fn refusal<T>(result: crate::error::Result<T>) -> Option<String> {
        match result {
            Err(ConductorError::QueueAgentRefused(refusal)) => Some(refusal.message),
            _ => None,
        }
    }

    fn agent_answers(conn: &Connection, config: &Config, run: &str, step: &str) -> Option<String> {
        let answer = GateAnswer::Approve {
            feedback: None,
            selections: None,
        };
        refusal(answer_gate(
            conn,
            run,
            Some(step),
            "devin",
            answer,
            Caller::agent(config),
        ))
    }

    /// `agent_may` on the status JSON matches what an agent's answer gets, for every kind of gate
    /// and in `off`, `day` and `night` (#4514).
    #[test]
    fn agent_may_of_each_gate_is_what_an_agents_answer_gets_in_every_mode() {
        let config = Config::default();
        for mode in ["off", "day", "night"] {
            let conn = setup_db();
            let checkout = tempfile::tempdir().unwrap();
            let_agents_act(&conn, "r1", checkout.path());
            set_watch_mode(&conn, mode);
            let cases = gate_cases();
            let gates: Vec<_> = cases.iter().map(|case| gated(&conn, case)).collect();
            let items = status_items(&conn, &config);
            for (case, (item, run, step)) in cases.iter().zip(&gates) {
                let json = &items[item];
                let may = may_of(json);
                assert_eq!(
                    json["waiting_gate"]["agent_may"], json["agent_may"],
                    "{mode} {}: the gate shows the item's",
                    case.label
                );
                assert_eq!(may.kinds, case.kinds, "{mode} {}", case.label);
                let refused = agent_answers(&conn, &config, run, step);
                assert_eq!(
                    may.allowed,
                    refused.is_none(),
                    "{mode} {}: {refused:?}",
                    case.label
                );
                assert_eq!(may.reason, refused, "{mode} {}", case.label);
                let expected = mode == "night" && case.night_allows;
                assert_eq!(may.allowed, expected, "{mode} {}: {may:?}", case.label);
            }
        }
    }

    /// A merge gate that asks for a pipeline sign-off and has a criterion only a person can check
    /// is a person's in `night`, and says why (#4514).
    #[test]
    fn a_pipeline_sign_off_with_a_criterion_for_a_person_is_refused_in_night_and_names_it() {
        let config = Config::default();
        let conn = setup_db();
        let checkout = tempfile::tempdir().unwrap();
        let_agents_act(&conn, "r1", checkout.path());
        let cases = gate_cases();
        let case = cases.iter().find(|c| c.label == "6").unwrap();
        let (item, run, step) = gated(&conn, case);
        let may = may_of(&status_items(&conn, &config)[&item]);
        assert!(!may.allowed, "{may:?}");
        assert_eq!(may.kinds, vec![GateKind::Pipeline]);
        let reason = may.reason.clone().unwrap();
        assert!(
            reason.contains("it has 1 criterion only a person can check"),
            "{reason}"
        );
        assert!(reason.contains("it also asks for pipeline"), "{reason}");
        assert!(reason.contains("`night`"), "{reason}");
        assert_eq!(agent_answers(&conn, &config, &run, &step), Some(reason));
    }

    /// A merge gate with an entry an agent says needs a person is a person's in `night`, also
    /// when its other reason is one an agent may answer, and `agent_may` says why (#4785).
    #[test]
    fn a_gate_with_an_entry_an_agent_says_needs_a_person_is_refused_in_night_and_names_it() {
        let config = Config::default();
        let conn = setup_db();
        let checkout = tempfile::tempdir().unwrap();
        let_agents_act(&conn, "r1", checkout.path());
        set_watch_mode(&conn, "night");
        let cases = gate_cases();
        let case = cases.iter().find(|c| c.label == "8").unwrap();
        let (item, run, step) = gated(&conn, case);
        let may = may_of(&status_items(&conn, &config)[&item]);
        assert!(!may.allowed, "{may:?}");
        assert_eq!(may.kinds, vec![GateKind::Pipeline]);
        let reason = may.reason.clone().unwrap();
        assert!(
            reason.contains("it has 1 entry an agent says needs a person"),
            "{reason}"
        );
        assert!(reason.contains("`night`"), "{reason}");
        assert_eq!(agent_answers(&conn, &config, &run, &step), Some(reason));
    }

    fn park(conn: &Connection, id: &str, from: ParkedFrom, sign_off: Option<SignOff>) {
        park_item(conn, id, "the reason", from, None, sign_off, None).unwrap();
    }

    fn not_ready(conn: &Connection, id: &str) {
        edit_item(conn, id, |item| {
            item.state = QueueState::Parked;
            item.parked_from = Some(ParkedFrom::Run);
            item.parked_reason = Some("not ready: Which API?".into());
            item.check = Some(check(CheckState::Held));
        })
        .unwrap();
    }

    struct NoClose;
    impl IssueCloser for NoClose {
        fn close_issue(&self, _: &str, _: &str, _: &str) -> crate::error::Result<()> {
            Ok(())
        }
    }

    fn agent_retries(conn: &Connection, id: &str) -> Option<String> {
        let config = Config::default();
        refusal(retry_item_by_id(
            conn,
            id,
            &RetryRequest::Default,
            &NoClose,
            Caller::agent(&config),
        ))
    }

    fn agent_rechecks(conn: &Connection, id: &str) -> Option<String> {
        let config = Config::default();
        refusal(recheck_item_by_id(
            conn,
            &config,
            id,
            Caller::agent(&config),
        ))
    }

    fn agent_approves(conn: &Connection, label: &str) -> Option<String> {
        let config = Config::default();
        refusal(approve_item(
            conn,
            &config,
            label,
            &crate::queue::readiness::StoredLookup,
            Caller::agent(&config),
        ))
    }

    /// A held check, a sign-off, a failed item and an already-fixed one show `agent_may` too,
    /// as their `queue recheck`, `queue approve` and `queue retry` get it (#4514).
    #[test]
    fn held_checks_sign_offs_and_failed_items_show_what_their_command_gets() {
        let config = Config::default();
        for mode in ["off", "night"] {
            let conn = setup_db();
            let checkout = tempfile::tempdir().unwrap();
            let_agents_act(&conn, "r1", checkout.path());
            set_watch_mode(&conn, mode);
            let held = crate::queue::insert_item(&conn, "r1", "11");
            not_ready(&conn, &held);
            let sign_off = crate::queue::insert_item(&conn, "r1", "12");
            park(&conn, &sign_off, ParkedFrom::Merge, Some(SignOff::Needed));
            let failed = crate::queue::insert_item(&conn, "r1", "13");
            park(&conn, &failed, ParkedFrom::Run, None);
            let fixed = crate::queue::insert_item(&conn, "r1", "14");
            let found = AlreadyFixed {
                run_id: "01RUN".into(),
                base: "main".into(),
                fixed_by: None,
                comment_url: None,
            };
            park_item(
                &conn,
                &fixed,
                "the reason",
                ParkedFrom::Run,
                None,
                None,
                Some(&found),
            )
            .unwrap();

            let items = status_items(&conn, &config);
            let may = |id: &str| may_of(&items[id]);
            let night = mode == "night";
            for (id, kinds) in [
                (&held, vec![]),
                (&sign_off, vec![GateKind::Pipeline]),
                (&failed, vec![]),
                (&fixed, vec![]),
            ] {
                let got = may(id.as_str());
                assert_eq!(got.allowed, night, "{mode} {id}: {got:?}");
                assert_eq!(got.kinds, kinds, "{mode} {id}");
            }
            let label = |id: &str| crate::queue::find_item(&conn, id).unwrap().unwrap().label();
            // Read before the calls, which may change the items when they are allowed.
            let (held_may, sign_off_may, failed_may, fixed_may) = (
                may(held.as_str()),
                may(sign_off.as_str()),
                may(failed.as_str()),
                may(fixed.as_str()),
            );
            assert_eq!(held_may.reason, agent_rechecks(&conn, &held), "{mode}");
            assert_eq!(
                sign_off_may.reason,
                agent_approves(&conn, &label(sign_off.as_str())),
                "{mode}"
            );
            assert_eq!(failed_may.reason, agent_retries(&conn, &failed), "{mode}");
            assert_eq!(fixed_may.reason, agent_retries(&conn, &fixed), "{mode}");
            if !night {
                let reason = held_may.reason.unwrap();
                assert!(reason.contains("`answer_holds`"), "{reason}");
                assert!(reason.contains("watch mode `off`"), "{reason}");
            }
        }
    }

    /// A repo's `[queue.agent]` stricter than the mode shows in `allowed` and `reason`, and so
    /// does a repo without one (#4514).
    #[test]
    fn a_repos_policy_stricter_than_the_mode_shows_in_allowed_and_reason() {
        let config = Config::default();
        let conn = setup_db();
        let checkout = tempfile::tempdir().unwrap();
        let_agents_act(&conn, "r1", checkout.path());
        write_pipeline_toml(
            checkout.path(),
            "[queue.agent]\nanswer_holds = true\nanswer_gates = [\"plan\"]\nretry = false\n",
        );
        let cases = gate_cases();
        let plan = cases.iter().find(|c| c.label == "1").unwrap();
        let pipeline = cases.iter().find(|c| c.label == "3").unwrap();
        let (plan_item, ..) = gated(&conn, plan);
        let (pipeline_item, run, step) = gated(&conn, pipeline);
        let failed = crate::queue::insert_item(&conn, "r1", "13");
        park(&conn, &failed, ParkedFrom::Run, None);
        // A repo without a `[queue.agent]`.
        let elsewhere = crate::queue::insert_item(&conn, "r2", "21");
        park(&conn, &elsewhere, ParkedFrom::Run, None);

        let items = status_items(&conn, &config);
        assert!(may_of(&items[&plan_item]).allowed, "the policy allows plan");

        let gate_may = may_of(&items[&pipeline_item]);
        assert!(!gate_may.allowed);
        let reason = gate_may.reason.clone().unwrap();
        assert!(
            reason.contains("(the repo's policy refuses it)"),
            "{reason}"
        );
        assert!(
            reason.contains("`answer_gates` to have pipeline"),
            "{reason}"
        );
        assert!(reason.contains("`night`"), "{reason}");
        assert_eq!(agent_answers(&conn, &config, &run, &step), Some(reason));

        let retry_may = may_of(&items[&failed]);
        assert!(!retry_may.allowed);
        let reason = retry_may.reason.clone().unwrap();
        assert!(
            reason.contains("(the repo's policy refuses it)"),
            "{reason}"
        );
        assert!(reason.contains("`retry`"), "{reason}");
        assert_eq!(agent_retries(&conn, &failed), Some(reason));

        let missing = may_of(&items[&elsewhere]);
        assert!(!missing.allowed);
        let reason = missing.reason.clone().unwrap();
        assert!(reason.contains("has no `[queue.agent]`"), "{reason}");
        assert_eq!(agent_retries(&conn, &elsewhere), Some(reason));
    }

    /// Hold item `id` before it starts (#4600), as the runner does once it read its ticket.
    fn hold_start(conn: &Connection, id: &str, holds: &[TicketHold]) {
        crate::queue::store::Stores::on(conn)
            .unwrap()
            .update(id, Utc::now(), |item| {
                item.payload.start_hold = Some(StartHoldRecord {
                    holds: holds.to_vec(),
                    approval: None,
                });
                Ok(())
            })
            .unwrap();
    }

    /// A ticket held before it starts (#4600) shows each hold in `start_holds`, the hold's reason
    /// in `parked_reason`, and an `agent_may` that refuses with the interface's reason, also in
    /// `night`, the mode that allows most: for the label, the author, both at once (the label's
    /// first) and an author who couldn't be read. An agent's approve and recheck get that
    /// refusal and change nothing.
    #[test]
    fn a_ticket_held_before_it_starts_shows_why_and_is_a_persons_in_every_mode() {
        let author = |login: Option<&str>| TicketHold::UntrustedAuthor {
            author: login.map(str::to_string),
            author_association: login.map(|_| "NONE".to_string()),
            changed_since_approval: false,
        };
        let cases = [
            (
                "31",
                vec![TicketHold::NeedsTriage],
                AGENT_REFUSAL_TRIAGE,
                "not ready: has the label needs-triage",
            ),
            (
                "32",
                vec![author(Some("octocat"))],
                AGENT_REFUSAL_AUTHOR,
                "not ready: written by octocat, who isn't a trusted author of this repo",
            ),
            (
                "33",
                vec![TicketHold::NeedsTriage, author(Some("octocat"))],
                AGENT_REFUSAL_TRIAGE,
                "not ready: has the label needs-triage",
            ),
            (
                "34",
                vec![author(None)],
                AGENT_REFUSAL_AUTHOR,
                "not ready: its author couldn't be read",
            ),
        ];
        let config = Config::default();
        for mode in ["off", "day", "night"] {
            let conn = setup_db();
            let checkout = tempfile::tempdir().unwrap();
            let_agents_act(&conn, "r1", checkout.path());
            set_watch_mode(&conn, mode);
            let ids: Vec<String> = cases
                .iter()
                .map(|(label, holds, ..)| {
                    let id = crate::queue::insert_item(&conn, "r1", label);
                    hold_start(&conn, &id, holds);
                    id
                })
                .collect();
            let items = status_items(&conn, &config);
            for ((label, holds, refusal, reason), id) in cases.iter().zip(&ids) {
                let json = &items[id];
                assert_eq!(
                    json["start_holds"],
                    serde_json::to_value(holds).unwrap(),
                    "{mode} {label}"
                );
                assert_eq!(json["parked_reason"], *reason, "{mode} {label}");
                assert_eq!(json["state"], "parked", "{mode} {label}");
                assert_eq!(json["needs_person"], true, "{mode} {label}");
                assert!(json["check"].is_null(), "{mode} {label}: unchecked");
                let may = may_of(json);
                assert!(!may.allowed, "{mode} {label}: {may:?}");
                assert_eq!(may.reason.as_deref(), Some(*refusal), "{mode} {label}");

                let before = crate::queue::find_item(&conn, id).unwrap().unwrap();
                assert_eq!(before.shown_state(), "not-ready", "{mode} {label}");
                assert_eq!(
                    agent_approves(&conn, &before.label()).as_deref(),
                    Some(*refusal),
                    "{mode} {label}"
                );
                assert_eq!(
                    agent_rechecks(&conn, id).as_deref(),
                    Some(*refusal),
                    "{mode} {label}"
                );
                let after = crate::queue::find_item(&conn, id).unwrap().unwrap();
                assert_eq!(after, before, "{mode} {label}: a refusal changes nothing");
            }
        }
    }

    #[test]
    fn an_item_that_asks_for_nothing_has_no_agent_may() {
        let config = Config::default();
        let conn = setup_db();
        let pending = crate::queue::insert_item(&conn, "r1", "1");
        let items = status_items(&conn, &config);
        assert!(
            items[&pending].get("agent_may").is_none(),
            "{}",
            items[&pending]
        );
    }
}

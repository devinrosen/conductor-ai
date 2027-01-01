//! Whether a request is in an agent's hands (#4473), so a person is told only of what no agent is
//! handling.
//!
//! A request ([`crate::needs_you`] lists them) is in an agent's hands while all of these hold:
//!
//! 1. **Allowed:** the watch mode in force and the repo's `[queue.agent]` let an agent act on it,
//!    by the check that refuses an agent's action ([`super::decide`]).
//! 2. **Watched:** an agent's `queue wait` that covers the item's repo runs in a live process, or
//!    returned less than `[queue] agent_minutes` ago ([`super::watchers`]). A person's never counts.
//! 3. **Not left:** the latest such wait didn't name the item in `--ignore`.
//! 4. **Not too long:** it began to wait less than `agent_minutes` ago, or a `queue fixing` mark
//!    on it lasts.
//!
//! A request outside the queue has no watcher, so it is always the person's. [`decide_handling`]
//! is the rule over the facts, and [`handling_for`] reads them.

use std::collections::HashMap;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::authorize::{decide, repo_policy, turn_limit_retry_refusal, AgentAction, RefusedBy};
use super::modes::{current_mode, WatchModeStatus};
use super::watchers::{agent_watches, QueueWatch};
use crate::config::Config;
use crate::error::Result;
use crate::pipeline::AgentPolicy;
use crate::queue::QueueItem;
use crate::waits::gate_kind::{ask_with_preceding, GateAsk, PersonGate};
use crate::waits::{parse_since, PersonRequest, PersonRequestKind, Subject};
use crate::workflow::manager::wait::{preceding_step_outputs, PrecedingOutput};
use crate::workflow::WorkflowRunStep;

/// Why a request is, or isn't, in an agent's hands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum HandlingReason {
    /// It isn't a queue item's: no agent watches it.
    OutsideQueue,
    /// The watch mode in force doesn't let an agent act on it.
    NotAllowedByMode,
    /// The repo's `[queue.agent]` doesn't let an agent act on it, or the repo has none.
    NotAllowedByPolicy,
    /// Only a person answers it, in every mode.
    PersonOnly,
    /// No agent's `queue wait` that covers it runs, or returned in the last `agent_minutes`. Also
    /// what a request is when its handling can't be read.
    #[default]
    NotWatched,
    /// The agent's wait named it in `--ignore`: it left it to the person.
    Ignored,
    /// It waited longer than `agent_minutes`, with no `queue fixing` mark that lasts.
    TimedOut,
    /// An agent may act on it and is watching it.
    InHands,
}

impl HandlingReason {
    /// Its name, as serialized.
    pub fn as_str(self) -> &'static str {
        match self {
            HandlingReason::OutsideQueue => "outside_queue",
            HandlingReason::NotAllowedByMode => "not_allowed_by_mode",
            HandlingReason::NotAllowedByPolicy => "not_allowed_by_policy",
            HandlingReason::PersonOnly => "person_only",
            HandlingReason::NotWatched => "not_watched",
            HandlingReason::Ignored => "ignored",
            HandlingReason::TimedOut => "timed_out",
            HandlingReason::InHands => "in_hands",
        }
    }
}

/// Whether a request is in an agent's hands, and until when. A request that isn't is the
/// person's, and they are told of it as the watch mode's `notify` says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AgentHandling {
    /// True while an agent may act on it and is watching it.
    pub in_agent_hands: bool,
    /// When it is the person's at the latest, unless the agent goes on watching (RFC 3339): the
    /// time limit, the end of the minutes after the wait returned, or the end of the watch mode.
    /// `null` when it isn't in an agent's hands.
    pub until: Option<String>,
    /// True when an agent watched it and gave it back (`--ignore`) or ran out of time.
    pub left_by_agent: bool,
    /// Why.
    pub reason: HandlingReason,
}

impl AgentHandling {
    /// The person's, for `reason`.
    pub fn persons(reason: HandlingReason) -> Self {
        AgentHandling {
            in_agent_hands: false,
            until: None,
            left_by_agent: false,
            reason,
        }
    }
}

/// The queue item a request is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemRef<'a> {
    pub id: &'a str,
    pub repo_id: &'a str,
}

/// What the rule reads about one request. Plain values, so each condition can be tested alone.
#[derive(Debug, Clone)]
pub struct HandlingFacts<'a> {
    /// The queue item it is about; `None` outside the queue.
    pub item: Option<ItemRef<'a>>,
    /// The agent's action that answers it; `None` for one only a person answers.
    pub action: Option<AgentAction>,
    /// The watch mode in force.
    pub mode: &'a WatchModeStatus,
    /// The repo's slug, for the check.
    pub repo_slug: Option<&'a str>,
    /// The repo's `[queue.agent]`.
    pub policy: &'a AgentPolicy,
    /// The agents' recorded waits.
    pub watches: &'a [QueueWatch],
    /// When it began to wait; `None` when that can't be read.
    pub since: Option<DateTime<Utc>>,
    /// When the item's `queue fixing` mark runs out, when it has one.
    pub mark_until: Option<DateTime<Utc>>,
    /// `[queue] agent_minutes`.
    pub agent_minutes: u32,
}

fn rfc3339(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The rule, over the facts `f`, at `now`.
pub fn decide_handling(f: &HandlingFacts<'_>, now: DateTime<Utc>) -> AgentHandling {
    let Some(item) = f.item else {
        return AgentHandling::persons(HandlingReason::OutsideQueue);
    };
    // 1. Allowed.
    let Some(action) = &f.action else {
        return AgentHandling::persons(HandlingReason::PersonOnly);
    };
    if let Err(refusal) = decide(action, &f.mode.mode, &f.mode.limits, f.repo_slug, f.policy) {
        return AgentHandling::persons(match refusal.by {
            RefusedBy::Mode => HandlingReason::NotAllowedByMode,
            RefusedBy::Policy => HandlingReason::NotAllowedByPolicy,
            RefusedBy::Person => HandlingReason::PersonOnly,
        });
    }
    let minutes = f.agent_minutes.max(1);
    let window = Duration::minutes(i64::from(minutes));
    let covering: Vec<&QueueWatch> = f
        .watches
        .iter()
        .filter(|w| w.covers(item.repo_id))
        .collect();
    // 2. Watched: the latest of the agents' waits that watch now.
    let watching = covering
        .iter()
        .copied()
        .filter(|w| w.watches_at(now, minutes))
        .max_by_key(|w| w.started_at);
    // An agent watched it at some time since it began to wait.
    let watched_it = |since: DateTime<Utc>| covering.iter().any(|w| w.watched_during(since, now));
    // 3. Not left: the wait that matters is the latest one that watches, else the latest one that
    // watched it.
    let deciding = watching.or_else(|| {
        f.since.and_then(|since| {
            covering
                .iter()
                .copied()
                .filter(|w| w.watched_during(since, now))
                .max_by_key(|w| w.started_at)
        })
    });
    if deciding.is_some_and(|w| w.ignored_item_ids.iter().any(|id| id == item.id)) {
        return AgentHandling {
            left_by_agent: true,
            ..AgentHandling::persons(HandlingReason::Ignored)
        };
    }
    // 4. Not too long: a mark that lasts, else the minutes from when it began to wait.
    let limit = match f.mark_until {
        Some(until) if until > now => Some(until),
        _ => f.since.map(|since| since + window),
    };
    let Some(limit) = limit.filter(|limit| *limit > now) else {
        return AgentHandling {
            left_by_agent: f.since.is_some_and(watched_it),
            ..AgentHandling::persons(HandlingReason::TimedOut)
        };
    };
    let Some(watch) = watching else {
        return AgentHandling::persons(HandlingReason::NotWatched);
    };
    let mut until = limit;
    if let Some(returned) = watch.returned_at {
        until = until.min(returned + window);
    }
    if let Some(mode_until) = f.mode.until.as_deref().and_then(parse_since) {
        until = until.min(mode_until);
    }
    AgentHandling {
        in_agent_hands: true,
        until: Some(rfc3339(until)),
        left_by_agent: false,
        reason: HandlingReason::InHands,
    }
}

/// What gates whose source read it with the gate ask (#4494), by the gate's step ID: what an
/// agent answering the gate has to give, as `ask_with_preceding` gives it. A crate-internal
/// carrier next to the requests, so the public request has no hidden field.
pub(crate) type KnownGateReasons = HashMap<String, GateAsk>;

/// What each of the gates `gates` (step ID, run ID) asks, and the repo of its run when the run
/// has one, by step ID, read in three queries for all of them: their steps, their runs and the
/// outputs before them. A gate whose step or run can't be found asks what a gate of a kind that
/// can't be told does.
pub(crate) fn gate_asks(
    conn: &Connection,
    gates: &[(&str, &str)],
) -> Result<HashMap<String, (GateAsk, Option<String>)>> {
    let step_ids: Vec<&str> = gates.iter().map(|(step, _)| *step).collect();
    let run_ids: Vec<&str> = gates.iter().map(|(_, run)| *run).collect();
    let steps = crate::workflow::get_steps_by_ids(conn, &step_ids)?;
    let runs = crate::workflow::get_workflow_runs_unenriched(conn, &run_ids)?;
    let classified: Vec<&WorkflowRunStep> = gates
        .iter()
        .filter(|(_, run)| runs.contains_key(*run))
        .filter_map(|(step, _)| steps.get(*step))
        .collect();
    let preceding = preceding_step_outputs(conn, &classified)?;
    let none = PrecedingOutput::default();
    Ok(gates
        .iter()
        .map(|(step_id, run_id)| {
            let read = match (steps.get(*step_id), runs.get(*run_id)) {
                (Some(step), Some(run)) => (
                    ask_with_preceding(
                        step,
                        &run.workflow_name,
                        preceding.get(&step.id).unwrap_or(&none),
                    ),
                    run.repo_id.clone(),
                ),
                _ => (GateAsk::persons(PersonGate::Unreadable), None),
            };
            (step_id.to_string(), read)
        })
        .collect())
}

/// The agent's action that answers each of `requests`, in their order: a gate's answer with what
/// it asks, a sign-off, a retry or a recheck. `None` for one only a person answers. The gates
/// whose requests don't carry what they ask are read in three queries for all of them.
fn actions_for(
    conn: &Connection,
    requests: &[&PersonRequest],
    known: &KnownGateReasons,
) -> Result<Vec<Option<AgentAction>>> {
    // A gate whose source read what it asks with it needs no lookup (#4494).
    let gates: Vec<(&str, &str)> = requests
        .iter()
        .filter_map(|r| r.gate.as_ref())
        .filter(|g| !known.contains_key(&g.step_id))
        .map(|g| (g.step_id.as_str(), g.run_id.as_str()))
        .collect();
    let read = gate_asks(conn, &gates)?;
    Ok(requests
        .iter()
        .map(|request| {
            if let Some(gate) = &request.gate {
                let ask = known
                    .get(&gate.step_id)
                    .or_else(|| read.get(&gate.step_id).map(|(ask, _)| ask))
                    .cloned()
                    .unwrap_or_else(|| GateAsk::persons(PersonGate::Unreadable));
                return Some(AgentAction::Gate(ask));
            }
            match request.kind {
                PersonRequestKind::MergeSignOff { .. } => Some(AgentAction::SignOff),
                PersonRequestKind::Failed | PersonRequestKind::AlreadyFixed => {
                    Some(AgentAction::Retry)
                }
                PersonRequestKind::NotReady => Some(AgentAction::Recheck),
                // Only a person at the machine can do what a script waits for (#4616), whatever
                // the watch mode.
                PersonRequestKind::ScriptWait => None,
                _ => None,
            }
        })
        .collect())
}

/// Whether each of `requests` is in an agent's hands at `now`, in their order. Reads the mode and
/// the agents' waits once, and the policy of each repo once. `alive` decides whether a wait's
/// process is alive.
pub fn handling_for(
    conn: &Connection,
    config: &Config,
    requests: &[&PersonRequest],
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<Vec<AgentHandling>> {
    let mode = current_mode(conn, &config.watch_modes(), now)?;
    handling_in_mode(conn, config, &mode, requests, now, alive)
}

/// [`handling_for`] with the watch mode `mode` in force at `now`, which the caller has read.
///
/// The queue items are read in one query, the policy of each repo once (its file is read again
/// only when it changed, see [`repo_policy`]), and the gates' steps and runs once for all the
/// requests that wait on a gate.
pub fn handling_in_mode(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    requests: &[&PersonRequest],
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
) -> Result<Vec<AgentHandling>> {
    handling_with_items(
        conn,
        config,
        mode,
        requests,
        now,
        alive,
        None,
        &KnownGateReasons::new(),
    )
}

/// [`handling_in_mode`], with the live queue items by ID and the reasons of the gates when the
/// caller read them already.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handling_with_items(
    conn: &Connection,
    config: &Config,
    mode: &WatchModeStatus,
    requests: &[&PersonRequest],
    now: DateTime<Utc>,
    alive: &dyn Fn(u32) -> bool,
    live: Option<&HashMap<String, QueueItem>>,
    known: &KnownGateReasons,
) -> Result<Vec<AgentHandling>> {
    let watches = agent_watches(conn, now, alive)?;
    let in_queue: Vec<&PersonRequest> = requests
        .iter()
        .copied()
        .filter(|request| matches!(request.subject, Subject::QueueItem { .. }))
        .collect();
    let read;
    let live = match live {
        Some(live) => live,
        None if in_queue.is_empty() => {
            read = HashMap::new();
            &read
        }
        None => {
            read = crate::queue::store::live_items_by_id(conn)?;
            &read
        }
    };
    let mut actions = actions_for(conn, &in_queue, known)?.into_iter();
    let mut policies: HashMap<String, (Option<String>, AgentPolicy)> = HashMap::new();
    let mut out = Vec::with_capacity(requests.len());
    for request in requests {
        let Subject::QueueItem { id } = &request.subject else {
            out.push(AgentHandling::persons(HandlingReason::OutsideQueue));
            continue;
        };
        // One for each request in the queue, in their order.
        let action = actions.next().flatten();
        let found = match live.get(id) {
            Some(item) => Some(item.clone()),
            // Not live (finished): the one item, by its ID.
            None => crate::queue::store::find_item(conn, id)?,
        };
        let Some(item) = found else {
            out.push(AgentHandling::persons(HandlingReason::NotWatched));
            continue;
        };
        if !policies.contains_key(&item.repo_id) {
            let policy = repo_policy(conn, &item.repo_id)?;
            policies.insert(item.repo_id.clone(), policy);
        }
        let (slug, policy) = &policies[&item.repo_id];
        // An agent's retry of an item stopped at its turn limit has rules of its own (#4089): one
        // it may not make leaves the item to the person.
        let retry_allowed = action == Some(AgentAction::Retry)
            && decide(
                &AgentAction::Retry,
                &mode.mode,
                &mode.limits,
                slug.as_deref(),
                policy,
            )
            .is_ok();
        if turn_limit_retry_refusal(
            conn,
            &item,
            action.as_ref(),
            retry_allowed,
            &mode.mode,
            &mode.limits,
            slug.as_deref(),
        )?
        .is_some()
        {
            out.push(AgentHandling::persons(HandlingReason::PersonOnly));
            continue;
        }
        let facts = HandlingFacts {
            item: Some(ItemRef {
                id: &item.id,
                repo_id: &item.repo_id,
            }),
            action,
            mode,
            repo_slug: slug.as_deref(),
            policy,
            watches: &watches,
            since: parse_since(&request.since),
            mark_until: request
                .claim
                .as_ref()
                .and_then(|claim| claim.until.as_deref())
                .and_then(parse_since),
            agent_minutes: config.queue.agent_minutes(),
        };
        out.push(decide_handling(&facts, now));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::watch::{GateKind, Limits, ModeOverride, NotifyMode};
    use crate::queue::Actor;
    use crate::test_helpers::t0;

    fn at(minutes: i64) -> DateTime<Utc> {
        t0() + Duration::minutes(minutes)
    }

    fn mode(name: &str, limits: Limits) -> WatchModeStatus {
        WatchModeStatus {
            mode: name.to_string(),
            until: None,
            limits,
            notify: NotifyMode::Unhandled,
        }
    }

    fn night() -> WatchModeStatus {
        mode("night", Limits::night())
    }

    /// A policy that allows what `night` does.
    fn allowing() -> AgentPolicy {
        AgentPolicy::Table(ModeOverride {
            answer_holds: Some(true),
            answer_gates: Some(GateKind::ALL.to_vec()),
            retry: Some(true),
            fixes: Some(Some(
                crate::queue::watch::Fixes::new(1, std::time::Duration::from_secs(3600)).unwrap(),
            )),
            cost_cap_usd: None,
        })
    }

    /// An agent's wait on every repo, started at minute `started`, that runs in a live process.
    fn running(started: i64) -> QueueWatch {
        QueueWatch {
            id: format!("w{started}"),
            started_at: at(started),
            actor: Actor::Agent,
            pid: 7,
            repo_ids: Vec::new(),
            ignored_item_ids: Vec::new(),
            returned_at: None,
            alive: true,
        }
    }

    fn returned(started: i64, returned: i64) -> QueueWatch {
        QueueWatch {
            returned_at: Some(at(returned)),
            alive: false,
            ..running(started)
        }
    }

    fn plan_gate() -> AgentAction {
        AgentAction::gate([GateKind::Plan])
    }

    /// The facts of a failed item of repo `r1` that began to wait at minute 0, which an agent may
    /// retry, in `night`, watched by `watches`.
    fn decide_at(
        watches: &[QueueWatch],
        action: Option<AgentAction>,
        mode: &WatchModeStatus,
        policy: &AgentPolicy,
        mark_until: Option<DateTime<Utc>>,
        now: i64,
    ) -> AgentHandling {
        decide_handling(
            &HandlingFacts {
                action,
                mark_until,
                ..base_facts(watches, mode, policy)
            },
            at(now),
        )
    }

    /// The facts of a retry of item `i1` of repo `r1` that began to wait at minute 0, watched by
    /// `watches`; a test changes the one it is about.
    fn base_facts<'a>(
        watches: &'a [QueueWatch],
        mode: &'a WatchModeStatus,
        policy: &'a AgentPolicy,
    ) -> HandlingFacts<'a> {
        HandlingFacts {
            item: Some(ItemRef {
                id: "i1",
                repo_id: "r1",
            }),
            action: Some(AgentAction::Retry),
            mode,
            repo_slug: Some("alpha"),
            policy,
            watches,
            since: Some(at(0)),
            mark_until: None,
            agent_minutes: 15,
        }
    }

    fn retry(watches: &[QueueWatch], now: i64) -> AgentHandling {
        decide_at(
            watches,
            Some(AgentAction::Retry),
            &night(),
            &allowing(),
            None,
            now,
        )
    }

    #[test]
    fn an_allowed_and_watched_request_is_in_an_agents_hands_until_its_limit() {
        let got = retry(&[running(0)], 5);
        assert_eq!(
            got,
            AgentHandling {
                in_agent_hands: true,
                until: Some(rfc3339(at(15))),
                left_by_agent: false,
                reason: HandlingReason::InHands,
            }
        );
        // A gate of a kind the mode allows, too.
        let gate = decide_at(
            &[running(0)],
            Some(plan_gate()),
            &night(),
            &allowing(),
            None,
            5,
        );
        assert!(gate.in_agent_hands, "{gate:?}");
    }

    #[test]
    fn a_kind_the_mode_doesnt_allow_is_the_persons() {
        // `day` answers no gate.
        let got = decide_at(
            &[running(0)],
            Some(plan_gate()),
            &mode("day", Limits::day()),
            &allowing(),
            None,
            5,
        );
        assert_eq!(
            got,
            AgentHandling::persons(HandlingReason::NotAllowedByMode)
        );
        // In `off` an agent may do nothing, so every request is the person's.
        let got = decide_at(
            &[running(0)],
            Some(AgentAction::Retry),
            &mode("off", Limits::off()),
            &allowing(),
            None,
            5,
        );
        assert_eq!(got.reason, HandlingReason::NotAllowedByMode);
        assert!(!got.in_agent_hands);
    }

    #[test]
    fn a_kind_the_policy_doesnt_allow_is_the_persons() {
        let no_retry = AgentPolicy::Table(ModeOverride {
            answer_holds: Some(true),
            ..ModeOverride::default()
        });
        let got = decide_at(
            &[running(0)],
            Some(AgentAction::Retry),
            &night(),
            &no_retry,
            None,
            5,
        );
        assert_eq!(
            got,
            AgentHandling::persons(HandlingReason::NotAllowedByPolicy)
        );
        // A repo without a policy allows agents nothing.
        let got = decide_at(
            &[running(0)],
            Some(AgentAction::Retry),
            &night(),
            &AgentPolicy::Missing,
            None,
            5,
        );
        assert_eq!(got.reason, HandlingReason::NotAllowedByPolicy);
    }

    #[test]
    fn a_kind_only_a_person_answers_and_one_outside_the_queue_are_the_persons() {
        let got = decide_at(&[running(0)], None, &night(), &allowing(), None, 5);
        assert_eq!(got, AgentHandling::persons(HandlingReason::PersonOnly));
        let release_gate = AgentAction::Gate(GateAsk::persons(PersonGate::Release));
        let got = decide_at(
            &[running(0)],
            Some(release_gate),
            &night(),
            &allowing(),
            None,
            5,
        );
        assert_eq!(got.reason, HandlingReason::PersonOnly);
        let (mode, policy, watches) = (night(), allowing(), [running(0)]);
        let outside = decide_handling(
            &HandlingFacts {
                item: None,
                repo_slug: None,
                ..base_facts(&watches, &mode, &policy)
            },
            at(1),
        );
        assert_eq!(
            outside,
            AgentHandling::persons(HandlingReason::OutsideQueue)
        );
    }

    /// No agent can do what a script waits for (#4616): no action answers it, so it is the
    /// person's in every watch mode, also one that lets agents answer gates and retry.
    #[test]
    fn a_script_wait_is_the_persons_in_every_mode() {
        let conn = crate::test_helpers::create_test_conn();
        let request = crate::waits::PersonRequest::new(
            PersonRequestKind::ScriptWait,
            crate::waits::Subject::QueueItem { id: "i1".into() },
            Some(crate::waits::Subject::Run { id: "run".into() }),
            rfc3339(at(0)),
            Vec::new(),
            None,
        );
        let actions = actions_for(&conn, &[&request], &KnownGateReasons::new()).unwrap();
        assert_eq!(actions, [None]);
        for mode in [
            night(),
            mode("day", Limits::day()),
            mode("off", Limits::off()),
        ] {
            let got = decide_at(&[running(0)], None, &mode, &allowing(), None, 5);
            assert!(!got.in_agent_hands, "{}: {got:?}", mode.mode);
        }
        let got = decide_at(&[running(0)], None, &night(), &allowing(), None, 5);
        assert_eq!(got, AgentHandling::persons(HandlingReason::PersonOnly));
    }

    #[test]
    fn with_no_wait_running_it_is_the_persons() {
        assert_eq!(
            retry(&[], 5),
            AgentHandling::persons(HandlingReason::NotWatched)
        );
    }

    #[test]
    fn a_wait_that_doesnt_cover_the_repo_doesnt_watch_it() {
        let other_repo = QueueWatch {
            repo_ids: vec!["r2".into()],
            ..running(0)
        };
        assert_eq!(retry(&[other_repo], 5).reason, HandlingReason::NotWatched);
        let both = QueueWatch {
            repo_ids: vec!["r2".into(), "r1".into()],
            ..running(0)
        };
        assert!(retry(&[both], 5).in_agent_hands);
    }

    #[test]
    fn a_wait_whose_process_died_doesnt_watch() {
        let dead = QueueWatch {
            alive: false,
            ..running(0)
        };
        assert_eq!(retry(&[dead], 5).reason, HandlingReason::NotWatched);
    }

    #[test]
    fn a_wait_that_returned_watches_for_the_minutes_after() {
        // Returned at minute 2: it watches until minute 17, but the request's own limit (minute
        // 15) comes first. A request that began later shows the wait's end.
        let got = retry(&[returned(0, 2)], 10);
        assert!(got.in_agent_hands);
        assert_eq!(got.until, Some(rfc3339(at(15))));
        let (mode, policy, watches) = (night(), allowing(), [returned(0, 2)]);
        let began_at_10 = HandlingFacts {
            since: Some(at(10)),
            ..base_facts(&watches, &mode, &policy)
        };
        let later = decide_handling(&began_at_10, at(16));
        assert!(later.in_agent_hands, "within the minutes: {later:?}");
        assert_eq!(later.until, Some(rfc3339(at(17))));
        let after = decide_handling(&began_at_10, at(17));
        assert!(!after.in_agent_hands, "after the minutes: {after:?}");
        assert_eq!(after.reason, HandlingReason::NotWatched);
    }

    #[test]
    fn a_ticket_in_ignore_is_left_to_the_person() {
        let ignoring = QueueWatch {
            ignored_item_ids: vec!["i1".into()],
            ..running(0)
        };
        assert_eq!(
            retry(std::slice::from_ref(&ignoring), 5),
            AgentHandling {
                left_by_agent: true,
                ..AgentHandling::persons(HandlingReason::Ignored)
            }
        );
        // Another item's ignore leaves this one in hands.
        let other = QueueWatch {
            ignored_item_ids: vec!["i2".into()],
            ..running(0)
        };
        assert!(retry(&[other], 5).in_agent_hands);
        // A newer wait that doesn't ignore it takes it back.
        let newer = QueueWatch {
            id: "newer".into(),
            ..running(3)
        };
        assert!(retry(&[ignoring, newer], 5).in_agent_hands);
    }

    #[test]
    fn past_the_time_limit_it_is_the_persons_and_left_by_the_agent() {
        assert!(retry(&[running(0)], 14).in_agent_hands);
        assert_eq!(
            retry(&[running(0)], 15),
            AgentHandling {
                left_by_agent: true,
                ..AgentHandling::persons(HandlingReason::TimedOut)
            }
        );
        // The limit is `agent_minutes`.
        let (mode, policy, watches) = (night(), allowing(), [running(0)]);
        let longer = HandlingFacts {
            agent_minutes: 30,
            ..base_facts(&watches, &mode, &policy)
        };
        assert!(decide_handling(&longer, at(20)).in_agent_hands);
        assert!(!decide_handling(&longer, at(30)).in_agent_hands);
    }

    #[test]
    fn a_fixing_mark_that_lasts_keeps_it_in_hands_and_one_that_ran_out_doesnt() {
        let lasting = decide_at(
            &[running(0)],
            Some(AgentAction::Retry),
            &night(),
            &allowing(),
            Some(at(60)),
            30,
        );
        assert!(lasting.in_agent_hands, "{lasting:?}");
        assert_eq!(lasting.until, Some(rfc3339(at(60))));
        let ran_out = decide_at(
            &[running(0)],
            Some(AgentAction::Retry),
            &night(),
            &allowing(),
            Some(at(20)),
            30,
        );
        assert_eq!(ran_out.reason, HandlingReason::TimedOut);
        assert!(ran_out.left_by_agent);
    }

    #[test]
    fn a_wait_started_by_a_person_doesnt_count_as_an_agent_watching() {
        let persons = QueueWatch {
            actor: Actor::Person,
            ..running(0)
        };
        assert_eq!(
            retry(std::slice::from_ref(&persons), 5),
            AgentHandling::persons(HandlingReason::NotWatched)
        );
        // Nor once it returned, nor for `left_by_agent`.
        let returned = QueueWatch {
            returned_at: Some(at(1)),
            ..persons
        };
        assert_eq!(
            retry(std::slice::from_ref(&returned), 5).reason,
            HandlingReason::NotWatched
        );
        assert!(!retry(&[returned], 20).left_by_agent);
    }

    #[test]
    fn the_end_of_the_mode_bounds_until() {
        let ending = WatchModeStatus {
            until: Some(rfc3339(at(10))),
            ..night()
        };
        let got = decide_at(
            &[running(0)],
            Some(AgentAction::Retry),
            &ending,
            &allowing(),
            None,
            5,
        );
        assert_eq!(got.until, Some(rfc3339(at(10))));
    }

    #[test]
    fn the_reasons_are_named_as_serde_writes_them() {
        for reason in [
            HandlingReason::OutsideQueue,
            HandlingReason::NotAllowedByMode,
            HandlingReason::NotAllowedByPolicy,
            HandlingReason::PersonOnly,
            HandlingReason::NotWatched,
            HandlingReason::Ignored,
            HandlingReason::TimedOut,
            HandlingReason::InHands,
        ] {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                serde_json::Value::String(reason.as_str().into())
            );
        }
    }
}

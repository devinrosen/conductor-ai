//! An agent step stopped at its turn limit (#4089): a second stop in a row fails the run, which
//! parks the item for a person with a reason that names the step, the turns, the limit and what
//! changed between the two stops; `queue retry --from-step <step> --max-turns N` goes on with
//! more turns for that step of that run; and an agent may give that answer once, under rules.

use super::*;
use crate::needs_you::needs_you;
use crate::queue::cost::tests::spend;
use crate::queue::test_support::NoClose;
use crate::queue::watch::agent_may_by_item;
use crate::queue::{retry_item_after_at, Actor, Caller, RetryOptions, RetryOutcome, RetryRequest};
use crate::waits::Subject;
use crate::workflow::turn_limit::{
    effective_max_turns, record_stop, step_turn_limit, TreeDiff, TurnLimitStop, NOTHING_CHANGED,
};
use runkon_flow::types::StepFailureCause;

/// The limit the stops are at.
const LIMIT: u32 = 100;

/// Three files changed between the two stops.
fn changes() -> TreeDiff {
    TreeDiff {
        files: 3,
        insertions: 120,
        deletions: 14,
        paths: vec!["src/a.rs".into(), "src/b.rs".into(), "src/c.rs".into()],
    }
}

/// One attempt of `implement` in `run_id`, at retry `retry`, failed at its turn limit.
fn stopped_attempt(f: &Fixture, run_id: &str, retry: i64, started: &str) -> String {
    let id = format!("{run_id}-implement-{retry}");
    insert_test_wf_step(
        &f.conn,
        &id,
        run_id,
        "implement",
        "actor",
        "failed",
        0,
        started,
        None,
        Some("turn_cap_reached: 100 turns"),
    );
    let cause = StepFailureCause::TurnLimit {
        turns: LIMIT,
        limit: LIMIT,
    }
    .to_json();
    f.conn
        .execute(
            "UPDATE workflow_run_steps SET retry_count = ?1, failure_cause = ?2 WHERE id = ?3",
            rusqlite::params![retry, cause, id],
        )
        .unwrap();
    id
}

/// The run of item `n` stops twice in a row at its turn limit at `implement`, from retry
/// `first`, with `diff` between the two stops, and fails, ended `ended` after the fixture's start.
fn stops_twice(f: &Fixture, n: usize, first: i64, diff: Option<TreeDiff>, ended: i64) {
    let run = f.run_of(n);
    let at = |s: i64| (crate::test_helpers::t0() + Duration::seconds(s)).to_rfc3339();
    stopped_attempt(f, &run, first, &at(ended - 2));
    let second = stopped_attempt(f, &run, first + 1, &at(ended - 1));
    record_stop(
        &f.conn,
        &TurnLimitStop {
            id: crate::new_id(),
            workflow_run_id: run.clone(),
            step_id: second,
            step_name: "implement".into(),
            iteration: 0,
            turns: LIMIT,
            limit: LIMIT,
            tree: Some("tree-2".into()),
            follows_stop: true,
            diff,
            stopped_at: at(ended - 1),
        },
    )
    .unwrap();
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = ?2, ended_at = ?3 WHERE id = ?1",
            rusqlite::params![run, "turn_cap_reached: 100 turns", at(ended)],
        )
        .unwrap();
}

/// alpha#1 running, then parked after two stops in a row at its turn limit, with `diff`.
fn parked_at_the_limit(diff: Option<TreeDiff>) -> Fixture {
    let f = Fixture::new(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    stops_twice(&f, 1, 0, diff, 5);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    f
}

/// `queue retry alpha#1 --from-step implement --max-turns <max_turns>` by `caller`.
fn retry_with_turns(
    f: &Fixture,
    max_turns: Option<u32>,
    caller: impl Into<Caller>,
) -> crate::error::Result<RetryOutcome> {
    let request = RetryRequest::new(None, Some("implement".into())).unwrap();
    retry_item_after_at(
        &f.conn,
        "alpha#1",
        &request,
        &NoClose,
        RetryOptions {
            max_turns,
            ..Default::default()
        },
        f.now.get(),
        caller,
    )
}

/// The refusal of an agent's retry, by its message.
fn agent_refused(f: &Fixture, max_turns: Option<u32>) -> String {
    match retry_with_turns(f, max_turns, Caller::agent(&f.config)) {
        Err(ConductorError::QueueAgentRefused(refusal)) => {
            assert_eq!(refusal.key, "retry");
            refusal.message
        }
        other => panic!("not an agent refusal: {other:?}"),
    }
}

/// What `agent_may` says of an agent's retry of alpha#1.
fn agent_may_retry(f: &Fixture) -> (bool, Option<String>) {
    let item = f.item(1);
    let may = agent_may_by_item(&f.conn, &f.config, f.now.get(), &[(&item, None)]).unwrap();
    let may = may.get(&item.id).expect("a failed item asks for a retry");
    (may.allowed, may.reason.clone())
}

/// Let an agent act in alpha as the `night` watch mode allows: `retry`, a cost cap of $20.
fn agents_act(f: &Fixture) {
    crate::test_helpers::let_agents_act(&f.conn, "r1", f.alpha_dir.path());
}

#[test]
fn two_stops_in_a_row_park_the_item_with_what_changed_and_free_its_place() {
    let f = Fixture::with_slots(1, 2);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_ne!(
        f.state(2),
        QueueState::Running,
        "one place, which alpha#1 has"
    );
    stops_twice(&f, 1, 0, Some(changes()), 5);
    f.settle();

    assert_eq!(f.state(1), QueueState::Parked);
    let reason = f.reason(1);
    assert!(
        reason.contains("stopped at its turn limit twice in a row at step implement"),
        "{reason}"
    );
    assert!(reason.contains("100 turns, limit 100"), "{reason}");
    assert!(
        reason.contains("since the last stop: 3 files, +120"),
        "{reason}"
    );
    assert!(reason.contains("src/a.rs"), "{reason}");
    assert!(
        reason.contains("conductor queue retry alpha#1 --from-step implement --max-turns 200"),
        "{reason}"
    );
    // A failed item: a person is asked, and its place goes to the next item.
    let needs = needs_you(&f.conn, &f.config).unwrap();
    let subject = Subject::QueueItem { id: f.item(1).id };
    assert!(
        needs.requests.iter().any(|e| e.request.subject == subject),
        "{needs:?}"
    );
    assert_eq!(f.state(2), QueueState::Running, "the place was freed");
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn two_stops_in_a_row_without_a_change_say_nothing_changed() {
    let f = parked_at_the_limit(Some(TreeDiff::default()));
    let reason = f.reason(1);
    assert!(
        reason.contains("twice in a row at step implement"),
        "{reason}"
    );
    assert!(reason.contains("limit 100"), "{reason}");
    assert!(reason.contains(NOTHING_CHANGED), "{reason}");
    let needs = needs_you(&f.conn, &f.config).unwrap();
    let subject = Subject::QueueItem { id: f.item(1).id };
    assert!(needs.requests.iter().any(|e| e.request.subject == subject));
}

#[test]
fn a_retry_with_max_turns_goes_on_in_the_same_run_with_that_limit_for_its_step_only() {
    let f = parked_at_the_limit(Some(changes()));
    let run = f.run_of(1);
    let worktree = f.item(1).worktree_id;

    let outcome = retry_with_turns(&f, Some(500), Actor::Person).unwrap();
    assert_eq!(outcome.max_turns, Some(500));
    let message = outcome.message(false);
    assert!(message.contains("with a limit of 500 turns"), "{message}");
    assert_eq!(
        step_turn_limit(&f.conn, &run, "implement").unwrap(),
        Some(500)
    );
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("implement".into()))]);
    assert_eq!(f.run_of(1), run, "the same run");
    assert_eq!(f.item(1).worktree_id, worktree, "the same worktree");
    assert_eq!(f.state(1), QueueState::Running);

    // The agent executor's limit: 500 for implement, the usual one for the step after it.
    let agents = &f.config.agents;
    let given = |step: &str| step_turn_limit(&f.conn, &run, step).unwrap();
    assert_eq!(
        effective_max_turns(given("implement"), None, agents),
        Some(500)
    );
    assert_eq!(given("verify"), None);
    assert_eq!(
        effective_max_turns(given("verify"), None, agents),
        agents.workflow_max_turns(None)
    );
}

#[test]
fn a_refused_retry_puts_back_the_turn_limits_it_replaced() {
    use crate::queue::change::retry_loaded;
    use crate::workflow::turn_limit::step_turn_limits;

    let f = parked_at_the_limit(Some(changes()));
    let run = f.run_of(1);
    // The item as a caller loaded it, before another retry changed it.
    let seen = f.item(1);
    retry_with_turns(&f, Some(500), Actor::Person).unwrap();
    let limits = step_turn_limits(&f.conn, &run).unwrap();
    assert_eq!(limits.len(), 1, "{limits:?}");

    // Refused by the guarded write after the limits were replaced: the stored item has changed.
    let request = RetryRequest::new(None, Some("implement".into())).unwrap();
    let err = retry_loaded(
        &f.conn,
        &seen,
        &request,
        &NoClose,
        RetryOptions::max_turns(800),
        f.now.get(),
        Actor::Person.into(),
    )
    .unwrap_err();
    assert!(
        matches!(err, ConductorError::QueueRetryRefused(_)),
        "{err:?}"
    );
    assert_eq!(step_turn_limits(&f.conn, &run).unwrap(), limits);
}

#[test]
fn a_retry_without_max_turns_gives_the_usual_limit_again() {
    let f = parked_at_the_limit(Some(changes()));
    let run = f.run_of(1);
    retry_with_turns(&f, Some(500), Actor::Person).unwrap();
    f.settle();
    f.wait(130);
    stops_twice(&f, 1, 2, Some(changes()), 9);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);

    retry_with_turns(&f, None, Actor::Person).unwrap();
    assert_eq!(step_turn_limit(&f.conn, &run, "implement").unwrap(), None);
}

#[test]
fn the_limit_given_survives_a_restart_of_the_runner() {
    let mut f = parked_at_the_limit(Some(changes()));
    let run = f.run_of(1);
    retry_with_turns(&f, Some(500), Actor::Person).unwrap();

    f.restart();
    f.settle();
    assert_eq!(f.fake().resumes, [(run.clone(), Some("implement".into()))]);
    assert_eq!(
        step_turn_limit(&f.conn, &run, "implement").unwrap(),
        Some(500)
    );

    // A runner's own resume of the run, as after a died engine, leaves it too.
    f.restart();
    f.settle();
    assert_eq!(
        step_turn_limit(&f.conn, &run, "implement").unwrap(),
        Some(500)
    );
}

#[test]
fn max_turns_of_0_and_without_a_step_are_refused_and_change_nothing() {
    let f = parked_at_the_limit(Some(changes()));
    let run = f.run_of(1);
    let zero = retry_with_turns(&f, Some(0), Actor::Person).unwrap_err();
    assert!(zero.to_string().contains("at least 1"), "{zero}");
    let request = RetryRequest::new(None, None).unwrap();
    let no_step = retry_item_after_at(
        &f.conn,
        "alpha#1",
        &request,
        &NoClose,
        RetryOptions {
            max_turns: Some(500),
            ..Default::default()
        },
        f.now.get(),
        Actor::Person,
    )
    .unwrap_err();
    assert!(
        no_step.to_string().contains("needs --from-step"),
        "{no_step}"
    );
    let start_over = RetryRequest::new(Some(crate::queue::RetryAction::StartOver), None).unwrap();
    let refused = retry_item_after_at(
        &f.conn,
        "alpha#1",
        &start_over,
        &NoClose,
        RetryOptions {
            max_turns: Some(500),
            ..Default::default()
        },
        f.now.get(),
        Actor::Person,
    )
    .unwrap_err();
    assert!(refused.to_string().contains("--start-over"), "{refused}");
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(step_turn_limit(&f.conn, &run, "implement").unwrap(), None);
}

#[test]
fn an_agent_retries_a_turn_limit_park_once_and_is_refused_the_second_time() {
    let f = parked_at_the_limit(Some(changes()));
    agents_act(&f);
    assert!(agent_may_retry(&f).0, "{:?}", agent_may_retry(&f));
    retry_with_turns(&f, Some(200), Caller::agent(&f.config)).unwrap();
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);

    f.wait(130);
    stops_twice(&f, 1, 2, Some(changes()), 9);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    let refused = agent_refused(&f, Some(400));
    assert!(refused.contains("once"), "{refused}");
    let (allowed, reason) = agent_may_retry(&f);
    assert!(!allowed);
    assert_eq!(reason.as_deref(), Some(refused.as_str()));
    assert_eq!(f.state(1), QueueState::Parked, "a refusal changes nothing");

    // A person's isn't refused.
    retry_with_turns(&f, Some(400), Actor::Person).unwrap();
    assert_ne!(f.state(1), QueueState::Parked);
}

#[test]
fn an_agent_is_refused_without_a_change_in_the_worktree() {
    for diff in [Some(TreeDiff::default()), None] {
        let f = parked_at_the_limit(diff.clone());
        agents_act(&f);
        let refused = agent_refused(&f, Some(200));
        assert!(
            refused.contains("between the two stops"),
            "{diff:?}: {refused}"
        );
        assert!(!agent_may_retry(&f).0);
        assert_eq!(f.state(1), QueueState::Parked);
        retry_with_turns(&f, Some(200), Actor::Person).unwrap();
        assert_ne!(f.state(1), QueueState::Parked, "a person may");
    }
}

#[test]
fn an_agent_is_refused_over_the_cost_cap() {
    let f = parked_at_the_limit(Some(changes()));
    agents_act(&f);
    spend(&f.conn, &f.run_of(1), 25.0);
    let refused = agent_refused(&f, Some(200));
    assert!(refused.contains("over its cap"), "{refused}");
    assert!(!agent_may_retry(&f).0);
    assert_eq!(f.state(1), QueueState::Parked);
    retry_with_turns(&f, Some(200), Actor::Person).unwrap();
    assert_ne!(f.state(1), QueueState::Parked, "a person may");
}

#[test]
fn an_agent_is_refused_where_retry_isnt_allowed() {
    let f = parked_at_the_limit(Some(changes()));
    agents_act(&f);
    crate::test_helpers::set_watch_mode(&f.conn, "off");
    let refused = agent_refused(&f, Some(200));
    assert!(refused.contains("`retry`"), "{refused}");
    assert!(!agent_may_retry(&f).0);

    crate::test_helpers::set_watch_mode(&f.conn, "night");
    let no_retry = "[queue.agent]\nanswer_holds = true\n";
    crate::test_helpers::write_pipeline_toml(f.alpha_dir.path(), no_retry);
    let refused = agent_refused(&f, Some(200));
    assert!(refused.contains("`retry`"), "{refused}");
    assert_eq!(f.state(1), QueueState::Parked);

    retry_with_turns(&f, Some(200), Actor::Person).unwrap();
    assert_ne!(f.state(1), QueueState::Parked, "a person may");
}

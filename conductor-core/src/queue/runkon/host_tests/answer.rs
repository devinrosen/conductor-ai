//! `queue answer` (#4519): a held ticket's answer is posted, its ticket synced and its check made
//! again, in that order, by the runner that checks it.

use super::*;
use crate::github_deps::{DepRef, GithubDeps};
use crate::private_names::{FixedVisibility, RepoVisibility};
use crate::queue::{
    actions_between, answer_item, answer_item_at, recheck_item, Actor, AnswerOutcome,
    AnswerRefusalReason, AnswerStep, Caller, QueueActionKind, RecheckStatus,
};
use crate::tickets::TicketInput;

/// [`crate::queue::AnswerGithub`] that posts and fetches nothing. It records each call, with
/// alpha#1's check as it is when the issue is fetched.
struct FakeGithub<'a> {
    conn: &'a Connection,
    calls: RefCell<Vec<String>>,
    /// What a fetch of each issue returns, once; by default the issue as [`make_ticket`] makes it.
    issues: RefCell<HashMap<i64, TicketInput>>,
    fail_fetch: bool,
    /// Fetching this issue number fails.
    fail_fetch_of: Option<i64>,
    /// Posting fails with this error.
    fail_post: RefCell<Option<ConductorError>>,
}

impl<'a> FakeGithub<'a> {
    fn new(conn: &'a Connection) -> Self {
        FakeGithub {
            conn,
            calls: RefCell::default(),
            issues: RefCell::default(),
            fail_fetch: false,
            fail_fetch_of: None,
            fail_post: RefCell::default(),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    fn returns(&self, ticket: TicketInput) {
        let number = ticket.source_id.parse().unwrap();
        self.issues.borrow_mut().insert(number, ticket);
    }
}

impl crate::queue::AnswerGithub for FakeGithub<'_> {
    fn post_comment(
        &self,
        owner: &str,
        name: &str,
        number: &str,
        body: &str,
    ) -> Result<Option<String>> {
        let call = format!("post {owner}/{name}#{number}: {body}");
        self.calls.borrow_mut().push(call);
        if let Some(e) = self.fail_post.borrow_mut().take() {
            return Err(e);
        }
        Ok(Some(format!(
            "https://github.com/{owner}/{name}/issues/{number}#issuecomment-1"
        )))
    }

    fn fetch_issue(&self, owner: &str, name: &str, number: i64) -> Result<TicketInput> {
        let check = crate::queue::resolve_item(self.conn, "alpha#1")
            .unwrap()
            .check_state()
            .map_or("none".to_string(), |state| state.to_string());
        let call = format!("fetch {owner}/{name}#{number} (alpha#1's check {check})");
        self.calls.borrow_mut().push(call);
        if self.fail_fetch || self.fail_fetch_of == Some(number) {
            return Err(ConductorError::TicketSync("gh: offline".into()));
        }
        let given = self.issues.borrow_mut().remove(&number);
        let n = number.to_string();
        Ok(given.unwrap_or_else(|| make_ticket(&n, &format!("ticket {n}"))))
    }
}

/// alpha's remote is public, and the registered `secret-ios` private.
fn visibility() -> FixedVisibility {
    FixedVisibility::default()
        .with("test/repo", RepoVisibility::Public)
        .with("acme/secret-ios", RepoVisibility::Private)
}

/// alpha#1 queued with the check that declares the blockers input, checked and held as not ready.
fn held() -> Fixture {
    let f = Fixture::checked(&["1"]);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    f.settle();
    f.fails_check("Which API?");
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::NotReady));
    f
}

/// `conductor queue answer alpha#1` with `text`.
fn answer(
    f: &Fixture,
    text: &str,
    caller: impl Into<Caller>,
    github: &FakeGithub,
) -> Result<AnswerOutcome> {
    let now = f.now.get();
    answer_item_at(
        &f.conn,
        &f.config,
        "alpha#1",
        text,
        caller,
        github,
        &visibility(),
        now,
    )
}

/// The rechecks recorded: who, and the detail.
fn rechecks(f: &Fixture) -> Vec<(Actor, Option<String>)> {
    let (from, to) = (
        f.now.get() - Duration::days(365),
        f.now.get() + Duration::days(365),
    );
    let actions = actions_between(&f.conn, from, to, None).unwrap();
    actions
        .into_iter()
        .filter(|a| a.kind == QueueActionKind::Recheck)
        .map(|a| (a.actor, a.detail))
        .collect()
}

/// What the newest check was told about the ticket's blockers.
fn told_blockers(f: &Fixture) -> String {
    let launch = f.check_launches().pop().unwrap();
    launch.inputs[check::BLOCKERS_INPUT].clone()
}

/// A refusal posted nothing, recorded nothing and left the check as it was.
#[track_caller]
fn assert_nothing_done(f: &Fixture, github: &FakeGithub, state: CheckState) {
    assert!(github.calls().is_empty(), "posted: {:?}", github.calls());
    assert!(rechecks(f).is_empty(), "recorded: {:?}", rechecks(f));
    assert_eq!(f.check_state(1), Some(state), "the check is unchanged");
}

#[test]
fn a_held_item_gets_one_comment_a_sync_and_a_new_check_in_that_order() {
    let f = held();
    let checks = f.check_launches().len();
    let github = FakeGithub::new(&f.conn);
    let outcome = answer(&f, "Use the v2 API.", Actor::Person, &github).unwrap();

    // One post, then the sync, while the check still held the ticket.
    assert_eq!(
        github.calls(),
        [
            "post test/repo#1: Use the v2 API.",
            "fetch test/repo#1 (alpha#1's check held)",
        ]
    );
    // Then the check is due, as `queue recheck` makes it.
    assert_eq!(outcome.recheck.status, RecheckStatus::Due);
    assert_eq!(f.state(1), QueueState::Pending);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    assert_eq!(
        rechecks(&f),
        [(Actor::Person, Some("answered: due".to_string()))]
    );
    let message = outcome.message(true);
    assert!(
        message.starts_with(
            "Posted the answer on alpha#1 \
             (https://github.com/test/repo/issues/1#issuecomment-1) and synced its ticket. \
             Checking alpha#1 again"
        ),
        "{message}"
    );

    // And the runner checks it again.
    f.settle();
    assert_eq!(f.check_launches().len(), checks + 1);
    assert_eq!(f.check_state(1), Some(CheckState::Checking));
}

#[test]
fn a_blocked_by_link_added_just_before_the_call_is_known_to_the_new_check() {
    let f = held();
    // alpha#2 is a synced ticket, and nothing linked it to alpha#1 when it was held.
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    TicketSyncer::new(&f.conn)
        .upsert_tickets(&repo.id, &[make_ticket("2", "ticket 2")])
        .unwrap();
    let before = told_blockers(&f);
    assert!(before.contains("no unmerged blocker"), "{before}");

    // On GitHub, alpha#1 is now "blocked by" #2, and #2 was renamed.
    let github = FakeGithub::new(&f.conn);
    let mut one = make_ticket("1", "ticket 1");
    one.github_deps = Some(GithubDeps {
        relation: Some(vec![DepRef::Issue {
            repo: None,
            number: 2,
        }]),
        own_repo: Some(("test".into(), "repo".into())),
        ..GithubDeps::default()
    });
    github.returns(one);
    github.returns(make_ticket("2", "ticket 2, renamed on GitHub"));
    let outcome = answer(&f, "It waits for #2.", Actor::Person, &github).unwrap();
    assert_eq!(
        github.calls()[1..],
        [
            "fetch test/repo#1 (alpha#1's check held)",
            "fetch test/repo#2 (alpha#1's check held)",
        ]
    );
    assert_eq!(outcome.blockers_synced, 1);
    assert!(outcome
        .message(true)
        .contains("synced its ticket and its blocker."));

    f.settle();
    let told = told_blockers(&f);
    assert!(
        told.contains("alpha#2 \"ticket 2, renamed on GitHub\""),
        "the new check is told of the blocker, as it is now: {told}"
    );
}

#[test]
fn a_private_name_in_the_text_is_refused_and_nothing_is_posted() {
    let f = held();
    f.conn
        .execute(
            "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
             VALUES ('r-secret', 'secret-ios', '/tmp/secret-ios', \
             'https://github.com/acme/secret-ios.git', '/tmp/ws', '2024-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    let github = FakeGithub::new(&f.conn);
    let refused = answer(
        &f,
        "Done the way secret-ios does it.",
        Actor::Person,
        &github,
    );
    assert!(
        matches!(refused, Err(ConductorError::PrivateNamesInText(_))),
        "{refused:?}"
    );
    assert_nothing_done(&f, &github, CheckState::Held);
}

#[test]
fn an_item_that_isnt_held_is_refused_and_nothing_is_posted() {
    let f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.passes_check();
    let github = FakeGithub::new(&f.conn);
    match answer(&f, "Use the v2 API.", Actor::Person, &github) {
        Err(ConductorError::QueueAnswerRefused(refused)) => {
            assert_eq!(refused.reason, AnswerRefusalReason::NotHeld);
            assert_eq!(refused.reason.code(), "queue_item_not_held");
            assert!(
                refused.message.contains("isn't held as not ready"),
                "{refused:?}"
            );
        }
        other => panic!("not an answer refusal: {other:?}"),
    }
    assert_nothing_done(&f, &github, CheckState::Passed);
}

#[test]
fn an_agent_without_answer_holds_is_refused_and_nothing_is_posted() {
    let f = held();
    crate::test_helpers::set_watch_mode(&f.conn, "off");
    let github = FakeGithub::new(&f.conn);
    let refused = answer_item(
        &f.conn,
        &f.config,
        "alpha#1",
        "Use the v2 API.",
        Caller::agent(&f.config),
        &github,
        &visibility(),
    );
    match refused {
        Err(ConductorError::QueueAgentRefused(refused)) => {
            assert!(refused.message.contains("`answer_holds`"), "{refused:?}")
        }
        other => panic!("not an agent refusal: {other:?}"),
    }
    assert_nothing_done(&f, &github, CheckState::Held);
}

#[test]
fn a_ticket_of_another_source_is_refused_and_nothing_is_posted() {
    let f = held();
    f.conn
        .execute(
            "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
            [f.item(1).ticket_id],
        )
        .unwrap();
    let github = FakeGithub::new(&f.conn);
    match answer(&f, "Use the v2 API.", Actor::Person, &github) {
        Err(ConductorError::QueueAnswerRefused(refused)) => {
            assert_eq!(refused.reason, AnswerRefusalReason::NotGithub);
            assert!(
                refused.message.contains("posts only to GitHub issues")
                    && refused
                        .message
                        .contains("`conductor queue recheck alpha#1`"),
                "{refused:?}"
            );
        }
        other => panic!("not an answer refusal: {other:?}"),
    }
    assert_nothing_done(&f, &github, CheckState::Held);
}

#[test]
fn a_failed_sync_after_the_post_says_the_comment_was_posted_and_names_the_next_command() {
    let f = held();
    let mut github = FakeGithub::new(&f.conn);
    github.fail_fetch = true;
    let err = answer(&f, "Use the v2 API.", Actor::Person, &github).unwrap_err();
    let ConductorError::QueueAnswerUnfinished(unfinished) = &err else {
        panic!("not an unfinished answer: {err:?}");
    };
    assert_eq!(unfinished.failed, AnswerStep::Sync);
    assert_eq!(
        unfinished.next,
        "conductor tickets sync alpha, then conductor queue recheck alpha#1"
    );
    let message = err.to_string();
    for said in [
        "The answer was posted on alpha#1 (https://github.com/test/repo/issues/1#issuecomment-1)",
        "syncing its ticket failed: ticket sync error: reading test/repo#1: ticket sync error: gh: offline",
        "Don't post it again",
        "run `conductor tickets sync alpha`, then `conductor queue recheck alpha#1`.",
    ] {
        assert!(message.contains(said), "no {said:?} in: {message}");
    }
    assert_eq!(err.exit_code(), 76);

    // The one post stays; nothing after it happened.
    let posts = github
        .calls()
        .iter()
        .filter(|c| c.starts_with("post "))
        .count();
    assert_eq!(posts, 1);
    assert_eq!(f.check_state(1), Some(CheckState::Held));
    assert!(rechecks(&f).is_empty(), "{:?}", rechecks(&f));

    // The command it names checks the ticket again.
    let outcome = recheck_item(&f.conn, &f.config, "alpha#1", Actor::Person).unwrap();
    assert_eq!(outcome.status, RecheckStatus::Due);
}

#[test]
fn a_post_that_gh_refused_says_nothing_was_posted() {
    let f = held();
    let github = FakeGithub::new(&f.conn);
    *github.fail_post.borrow_mut() = Some(ConductorError::TicketSync(
        "gh issue comment on test/repo#1 failed (exit status: 1): bad credentials".into(),
    ));
    let err = answer(&f, "Use the v2 API.", Actor::Person, &github).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("nothing was posted"), "{message}");
    assert!(message.contains("bad credentials"), "{message}");
    assert_eq!(f.check_state(1), Some(CheckState::Held));
    assert!(rechecks(&f).is_empty());
}

#[test]
fn a_post_with_an_unknown_outcome_says_to_look_at_the_issue_before_trying_again() {
    let f = held();
    let github = FakeGithub::new(&f.conn);
    *github.fail_post.borrow_mut() = Some(ConductorError::Io(std::io::Error::other("pipe closed")));
    let err = answer(&f, "Use the v2 API.", Actor::Person, &github).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("may or may not have worked"), "{message}");
    assert!(message.contains("look at the issue"), "{message}");
    assert!(!message.contains("nothing was posted"), "{message}");
}

#[test]
fn a_blocker_that_cannot_be_read_is_named_in_the_error() {
    let f = held();
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    TicketSyncer::new(&f.conn)
        .upsert_tickets(&repo.id, &[make_ticket("2", "ticket 2")])
        .unwrap();
    let mut one = make_ticket("1", "ticket 1");
    one.github_deps = Some(GithubDeps {
        relation: Some(vec![DepRef::Issue {
            repo: None,
            number: 2,
        }]),
        own_repo: Some(("test".into(), "repo".into())),
        ..GithubDeps::default()
    });
    let mut github = FakeGithub::new(&f.conn);
    github.returns(one);
    github.fail_fetch_of = Some(2);
    let err = answer(&f, "Use the v2 API.", Actor::Person, &github).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("reading blocker test/repo#2"), "{message}");
}

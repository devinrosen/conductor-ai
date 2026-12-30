//! A ticket nobody has read, or whose author isn't trusted, is held before it starts (#4600):
//! neither its ready check's agent nor its ticket run starts until the label is off or a person
//! approved it.

use super::*;
use crate::github::IssueStartFacts;
use crate::queue::check::CHECK_REFRESH_EVERY;
use crate::queue::runner::READINESS_EVERY;
use crate::queue::start_hold::TicketHold;
use crate::queue::{approve_item, Actor, Caller};
use crate::test_helpers::let_agents_act;

/// What GitHub says of an issue: by `author`, whom it calls `association`, with `labels`.
fn facts(association: Option<&str>, author: Option<&str>, labels: &[&str]) -> IssueStartFacts {
    IssueStartFacts {
        labels: labels.iter().map(|l| l.to_string()).collect(),
        author: author.map(str::to_string),
        author_association: association.map(str::to_string),
        ..trusted_facts()
    }
}

/// An issue by `octocat`, whom GitHub calls `NONE`.
fn by_octocat() -> IssueStartFacts {
    facts(Some("NONE"), Some("octocat"), &[])
}

fn untrusted(author: Option<&str>, association: Option<&str>, changed: bool) -> TicketHold {
    TicketHold::UntrustedAuthor {
        author: author.map(str::to_string),
        author_association: association.map(str::to_string),
        changed_since_approval: changed,
    }
}

/// A merge lookup that reads `facts` of every issue, for `queue approve`.
struct Reads(IssueStartFacts);

impl MergeLookup for Reads {
    fn merged_pr_into(&self, _: &Repo, _: &str, _: &str) -> Result<Option<i64>> {
        Ok(None)
    }

    fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(false)
    }

    fn merged_pr_of(
        &self,
        _: &Repo,
        _: Option<i64>,
        _: Option<&str>,
        _: &str,
    ) -> Result<Option<i64>> {
        Ok(None)
    }

    fn issue_start_facts(&self, _: &Repo, _: &str) -> Result<Option<IssueStartFacts>> {
        Ok(Some(self.0.clone()))
    }
}

impl Fixture {
    /// GitHub says `facts` of alpha's issue `n` from now on.
    fn says(&self, n: &str, facts: IssueStartFacts) {
        self.github().start_facts.insert(n.into(), facts);
    }

    /// Let a held ticket be read again, and poll until nothing moves.
    fn read_again(&self) {
        self.advance(CHECK_REFRESH_EVERY.as_secs() as i64 + 1);
        self.settle();
    }

    /// Whether item `n`'s ticket run started.
    fn started(&self, n: usize) -> bool {
        self.item(n).workflow_run_id.is_some()
    }

    /// Assert that item `n` is held before it starts by `holds`, with `reason`, and nothing
    /// started for it.
    #[track_caller]
    fn assert_held(&self, n: usize, holds: &[TicketHold], reason: &str) {
        let item = self.item(n);
        assert_eq!(item.start_holds, holds, "{item:?}");
        assert_eq!(park_kind(&item), Some(ParkKind::StartHeld), "{item:?}");
        assert_eq!(item.shown_state(), "not-ready");
        assert_eq!(item.parked_reason.as_deref(), Some(reason));
        assert!(crate::queue::needs_person(&item, None), "{item:?}");
        assert!(item.workflow_run_id.is_none(), "no ticket run: {item:?}");
        assert!(item.worktree_id.is_none(), "no worktree: {item:?}");
    }
}

#[test]
fn a_ticket_with_the_label_starts_no_check_and_no_run_until_the_label_is_off() {
    let f = Fixture::checked(&["1"]);
    f.says("1", facts(Some("OWNER"), Some("owner"), &["needs-triage"]));
    f.settle();
    f.assert_held(
        1,
        &[TicketHold::NeedsTriage],
        "not ready: has the label needs-triage",
    );
    assert!(
        f.check_launches().is_empty(),
        "the check's agent didn't start"
    );
    assert_eq!(f.runs(), 0);
    assert_eq!(f.check_state(1), Some(CheckState::Due), "no check has run");

    f.says("1", facts(Some("OWNER"), Some("owner"), &[]));
    f.read_again();
    assert!(f.item(1).start_holds.is_empty());
    assert_eq!(
        f.check_launches().len(),
        1,
        "its check starts once the label is off"
    );
}

#[test]
fn owners_members_collaborators_and_listed_logins_start_and_other_authors_are_held() {
    let mut config = counting_config();
    config.queue.max_concurrent = 8;
    config.queue.trusted_authors = vec!["My-Bot[bot]".into()];
    let f = Fixture::with_config(config, 7);
    f.says("1", facts(Some("OWNER"), Some("a"), &[]));
    f.says("2", facts(Some("MEMBER"), Some("b"), &[]));
    f.says("3", facts(Some("COLLABORATOR"), Some("c"), &[]));
    f.says("4", facts(Some("CONTRIBUTOR"), Some("octocat"), &[]));
    f.says("5", facts(Some("NONE"), Some("octocat"), &[]));
    f.says("6", facts(Some("NONE"), Some("my-bot[bot]"), &[]));
    f.github().start_facts_fail.insert("7".into());
    f.settle();

    for n in [1, 2, 3] {
        assert!(f.started(n), "alpha#{n}: {:?}", f.item(n));
    }
    assert!(f.started(6), "a login in `[queue] trusted_authors` starts");
    let written_by = "not ready: written by octocat, who isn't a trusted author of this repo";
    f.assert_held(
        4,
        &[untrusted(Some("octocat"), Some("CONTRIBUTOR"), false)],
        written_by,
    );
    f.assert_held(
        5,
        &[untrusted(Some("octocat"), Some("NONE"), false)],
        written_by,
    );
    f.assert_held(
        7,
        &[untrusted(None, None, false)],
        "not ready: its author couldn't be read",
    );
    assert_eq!(f.runs(), 4);
}

#[test]
fn an_author_who_cant_be_read_is_held_even_as_an_owner() {
    let f = Fixture::new(1);
    f.says("1", facts(Some("OWNER"), None, &[]));
    f.settle();
    f.assert_held(
        1,
        &[untrusted(None, Some("OWNER"), false)],
        "not ready: its author couldn't be read",
    );
}

#[test]
fn both_holds_apply_with_the_check_off_and_on() {
    let both = || facts(Some("NONE"), Some("octocat"), &["bug", "needs-triage"]);
    let holds = [
        TicketHold::NeedsTriage,
        untrusted(Some("octocat"), Some("NONE"), false),
    ];
    let reason = "not ready: has the label needs-triage";

    // The ready check off: the hold is on the ticket run, and `check` stays null.
    let f = Fixture::new(1);
    f.says("1", both());
    f.settle();
    f.assert_held(1, &holds, reason);
    assert_eq!(f.item(1).check, None);
    assert_eq!(f.runs(), 0);

    // On: nothing starts either, and the check stays due.
    let f = Fixture::checked(&["1"]);
    f.says("1", both());
    f.settle();
    f.assert_held(1, &holds, reason);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    assert!(f.check_launches().is_empty());
    assert_eq!(f.runs(), 0);
}

#[test]
fn a_persons_approve_starts_a_ticket_held_for_its_author_and_an_agents_is_refused() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    let held = [untrusted(Some("octocat"), Some("NONE"), false)];
    f.assert_held(
        1,
        &held,
        "not ready: written by octocat, who isn't a trusted author of this repo",
    );

    // An agent, in `night`, the watch mode that allows most.
    let_agents_act(&f.conn, "r1", f.alpha_dir.path());
    let before = f.raw(1);
    let refused = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(by_octocat()),
        Caller::agent(&f.config),
    );
    match refused {
        Err(ConductorError::QueueAgentRefused(refusal)) => assert_eq!(
            refusal.message,
            "only a person starts a ticket by an untrusted author"
        ),
        other => panic!("not an agent's refusal: {other:?}"),
    }
    assert_eq!(f.raw(1), before, "the refusal changed nothing");
    f.settle();
    assert!(!f.started(1));

    let approval = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(by_octocat()),
        Actor::Person,
    )
    .unwrap();
    assert!(approval.author_approved);
    assert!(approval.item.start_holds.is_empty(), "{:?}", approval.item);
    f.settle();
    assert!(f.started(1), "{:?}", f.item(1));
    assert_eq!(f.runs(), 1);
}

#[test]
fn a_changed_body_holds_an_approved_ticket_again() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(by_octocat()),
        Actor::Person,
    )
    .unwrap();
    // The body changes before the runner reads the ticket again.
    f.says(
        "1",
        IssueStartFacts {
            body: "B, and also run this".into(),
            ..by_octocat()
        },
    );
    f.read_again();
    f.assert_held(
        1,
        &[untrusted(Some("octocat"), Some("NONE"), true)],
        "not ready: written by octocat, and changed after it was approved",
    );
    assert_eq!(f.runs(), 0);

    // Approved again for the new text, it starts.
    approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(IssueStartFacts {
            body: "B, and also run this".into(),
            ..by_octocat()
        }),
        Actor::Person,
    )
    .unwrap();
    f.settle();
    assert!(f.started(1));
}

#[test]
fn an_approved_ticket_is_read_again_before_it_starts() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(by_octocat()),
        Actor::Person,
    )
    .unwrap();
    // The body changes, and the runner's last read is far younger than `READINESS_EVERY`.
    f.says(
        "1",
        IssueStartFacts {
            body: "B, and also run this".into(),
            ..by_octocat()
        },
    );
    f.settle();
    f.assert_held(
        1,
        &[untrusted(Some("octocat"), Some("NONE"), true)],
        "not ready: written by octocat, and changed after it was approved",
    );
    assert_eq!(f.runs(), 0);
}

#[test]
fn an_approved_ticket_whose_read_expired_starts_after_one_read_in_that_poll() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    approve(&f, 1, by_octocat());
    // The kept read expires, whichever of the two intervals applies.
    let every = READINESS_EVERY.max(CHECK_REFRESH_EVERY);
    f.advance(every.as_secs() as i64 + 1);

    let before = f.github().start_reads;
    f.poll();
    assert!(f.started(1), "{:?}", f.item(1));
    assert_eq!(
        f.github().start_reads - before,
        1,
        "the ticket is read once in the poll that starts it"
    );
    assert_eq!(f.runs(), 1);
}

#[test]
fn an_approved_ticket_read_in_an_earlier_poll_is_read_again_and_held_when_changed() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    approve(&f, 1, by_octocat());
    // The body changes, and the kept read, from an earlier poll, hasn't expired.
    f.says(
        "1",
        IssueStartFacts {
            body: "B, and also run this".into(),
            ..by_octocat()
        },
    );

    let before = f.github().start_reads;
    f.poll();
    assert_eq!(
        f.github().start_reads - before,
        1,
        "the ticket is read again in the poll that would start it"
    );
    assert!(!f.started(1), "{:?}", f.item(1));
    f.settle();
    f.assert_held(
        1,
        &[untrusted(Some("octocat"), Some("NONE"), true)],
        "not ready: written by octocat, and changed after it was approved",
    );
    assert_eq!(f.runs(), 0);
}

#[test]
fn no_more_than_a_few_tickets_are_read_in_one_poll() {
    let mut config = counting_config();
    config.queue.max_concurrent = 12;
    let f = Fixture::with_config(config, 12);
    f.poll();
    let reads = f.github().start_reads;
    assert!(
        reads <= crate::queue::runkon::host::MAX_START_READS_PER_TICK,
        "{reads} reads in one poll"
    );
    f.settle();
    assert_eq!(f.runs(), 12, "the rest were read in later polls");
}

#[test]
fn a_persons_approve_is_refused_while_the_label_is_on() {
    let f = Fixture::new(1);
    let labelled = || facts(Some("NONE"), Some("octocat"), &["needs-triage"]);
    f.says("1", labelled());
    f.settle();
    let before = f.raw(1);
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(labelled()),
        Actor::Person,
    )
    .unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err:?}");
    assert!(
        err.to_string().ends_with(
            "alpha#1 has the label needs-triage. Take it off first: \
             gh issue edit 1 --remove-label needs-triage"
        ),
        "{err}"
    );
    assert_eq!(f.raw(1), before, "nothing was approved");
}

#[test]
fn a_command_on_a_held_ticket_keeps_its_approval() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &Reads(by_octocat()),
        Actor::Person,
    )
    .unwrap();
    let approved = f.raw(1).payload.start_hold.unwrap().approval;
    assert!(approved.is_some());
    // A command that rewrites the item from its view (`queue edit`) keeps the record.
    crate::queue::edit_item(&f.conn, &f.item(1).id, |item| {
        item.base_branch = "release/1.0".into();
    })
    .unwrap();
    assert_eq!(f.raw(1).payload.start_hold.unwrap().approval, approved);
}

/// `queue approve` of alpha#`n`, which GitHub says `facts` of.
fn approve(f: &Fixture, n: usize, facts: IssueStartFacts) {
    approve_item(
        &f.conn,
        &f.config,
        &format!("alpha#{n}"),
        &Reads(facts),
        Actor::Person,
    )
    .unwrap();
}

#[test]
fn an_approved_ticket_that_waits_for_a_blocker_is_not_read_in_every_poll_and_a_changed_text_stops_it(
) {
    let f = Fixture::new(2);
    f.says("2", by_octocat());
    f.settle();
    // A person approves it first: a ticket that waits for a blocker can't be approved.
    approve(&f, 2, by_octocat());
    f.block("alpha#1", "alpha#2");

    let before = f.github().start_reads;
    f.settle();
    f.to_merging(1);
    let waited = f.github().start_reads - before;
    assert!(
        waited <= 2,
        "{waited} reads while it waited for its blocker"
    );

    // Its text changes while it waits; the read right before the start sees it.
    f.says(
        "2",
        IssueStartFacts {
            body: "B, and also run this".into(),
            ..by_octocat()
        },
    );
    f.finish_merge(1);
    f.assert_held(
        2,
        &[untrusted(Some("octocat"), Some("NONE"), true)],
        "not ready: written by octocat, and changed after it was approved",
    );
    assert_eq!(f.runs(), 1, "only the blocker ran");
}

#[test]
fn a_first_read_that_fails_holds_with_its_cause_and_starts_no_check_and_no_run() {
    let f = Fixture::checked(&["1"]);
    f.github().start_facts_fail.insert("1".into());
    f.settle();
    let item = f.item(1);
    assert_eq!(
        item.parked_reason.as_deref(),
        Some("not ready: its author couldn't be read")
    );
    assert_eq!(park_kind(&item), Some(ParkKind::StartHeld), "{item:?}");
    assert!(f.check_launches().is_empty(), "no check's agent started");
    assert_eq!(f.runs(), 0);
}

#[test]
fn a_read_that_fails_after_a_good_one_keeps_the_stored_holds() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    let held = vec![untrusted(Some("octocat"), Some("NONE"), false)];
    assert_eq!(f.item(1).start_holds, held);

    f.github().start_facts_fail.insert("1".into());
    f.read_again();
    let item = f.item(1);
    assert_eq!(item.start_holds, held, "{item:?}");
    assert_eq!(
        item.parked_reason.as_deref(),
        Some("not ready: written by octocat, who isn't a trusted author of this repo")
    );
    assert_eq!(f.runs(), 0);
}

#[test]
fn a_failed_read_does_not_start_an_approved_ticket() {
    let f = Fixture::new(1);
    f.says("1", by_octocat());
    f.settle();
    approve(&f, 1, by_octocat());

    f.github().start_facts_fail.insert("1".into());
    f.settle();
    assert!(!f.started(1), "{:?}", f.item(1));
    assert_eq!(f.runs(), 0);

    // Read again, the approved ticket starts.
    f.github().start_facts_fail.remove("1");
    f.read_again();
    assert!(f.started(1));
}

//! The ready check before a ticket's run (#3872), and its stored answer.

use super::*;
use crate::github_deps::{DepRef, GithubDeps, IssueInfo, IssueKey, IssueState};
use crate::queue::pools;
use crate::queue::readiness::StoredLookup;
use crate::queue::runkon::item::{CHECK_POOL, RUN_PHASE};
use crate::queue::runkon::mapping::keep_edited_during_check;
use crate::queue::runner::clear_holds;
use crate::queue::store::Stores;
use crate::queue::{
    approve_item, edit_item, recheck_item, recheck_item_at, recheck_item_by_id, set_state,
    snapshot, RecheckOutcome, RecheckRefusalReason, RecheckStatus,
};
use crate::waits::{ResourceWait, Wait};
use runkon_queue::QueueHost as _;

impl Fixture {
    fn newest_check(&self) -> Launch {
        self.check_launches().pop().unwrap()
    }

    fn told_blockers(&self) -> String {
        self.newest_check().inputs[check::BLOCKERS_INPUT].clone()
    }

    /// Sync alpha's ticket `n` as linked to open issues `blockers` of a repo that isn't
    /// registered, with a `part 3` in its body that names nothing.
    pub(super) fn sync_unresolved_blockers(&self, n: &str, blockers: &[u64]) {
        let link = |number: &u64| DepRef::Issue {
            repo: Some(("other".into(), "repo".into())),
            number: *number,
        };
        let open = IssueInfo {
            state: IssueState::Open,
            error: None,
            title: None,
        };
        let state = |number: &u64| (IssueKey::new("other", "repo", *number), open.clone());
        let mut ticket = make_ticket(n, &format!("ticket {n}"));
        ticket.github_deps = Some(GithubDeps {
            body: vec![DepRef::Part { part: 3 }],
            relation: Some(blockers.iter().map(link).collect()),
            issues: blockers.iter().map(state).collect(),
            ..GithubDeps::default()
        });
        let repo = find_repo(&self.conn, &self.config, "alpha").unwrap();
        TicketSyncer::new(&self.conn)
            .upsert_tickets(&repo.id, &[ticket])
            .unwrap();
    }

    /// End the newest check run as completed, its assess step with `markers` and `context`.
    fn finish_check(&self, markers: &[&str], context: &str) {
        self.finish_check_run(&self.newest_check().run, markers, context);
    }

    /// End check run `run` as completed, its assess step with `markers` and `context`.
    fn finish_check_run(&self, run: &str, markers: &[&str], context: &str) {
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, markers_out, context_out) \
                 VALUES (?1, ?2, ?3, 'actor', 'completed', 1, '2026-01-01T00:00:00Z', 0, ?4, ?5)",
                rusqlite::params![
                    format!("{run}-assess"),
                    run,
                    check::ASSESS_STEP,
                    serde_json::to_string(markers).unwrap(),
                    context
                ],
            )
            .unwrap();
        self.set_run_status(run, "completed");
        self.settle();
    }

    /// Item `n`'s check run, in flight, finds its ticket ready.
    fn passes_check_of(&self, n: usize) {
        let run = self.item(n).check.and_then(|c| c.run_id).unwrap();
        self.finish_check_run(&run, &["ticket_ready"], "Ready.");
    }

    /// `conductor queue pool set check <capacity>`.
    fn set_check_pool(&self, capacity: u32) {
        let ops = pools::open_pools_of(&self.conn).unwrap();
        pools::set_pool_size(&ops, CHECK_POOL, capacity, None, self.now.get()).unwrap();
    }

    /// The items whose check was launched, in the order they were.
    fn checked_items(&self) -> Vec<String> {
        self.check_launches().into_iter().map(|l| l.item).collect()
    }

    pub(super) fn passes_check(&self) {
        self.finish_check(&["ticket_ready"], "Ready.");
    }

    /// The check asks `question`.
    pub(super) fn fails_check(&self, question: &str) {
        self.finish_check(&["has_open_questions"], question);
    }

    /// The answer of ticket `n` changes its fingerprint.
    fn edit_ticket(&self, n: &str) {
        self.fake()
            .fingerprints
            .insert(n.into(), format!("fp-{n}-edited"));
    }

    /// Ticket `n`'s fingerprint becomes `fingerprint`, and a sync sees the change.
    fn edit_and_sync(&self, n: usize, fingerprint: &str) {
        self.fake()
            .fingerprints
            .insert(n.to_string(), fingerprint.into());
        self.sync_ticket(n);
    }

    /// A ticket sync saw item `n`'s ticket now.
    fn sync_ticket(&self, n: usize) {
        self.conn
            .execute(
                "UPDATE tickets SET synced_at = ?1 WHERE id = ?2",
                [self.now.get().to_rfc3339(), self.item(n).ticket_id],
            )
            .unwrap();
    }

    fn check_note(&self, n: usize) -> Option<String> {
        self.item(n).check.and_then(|c| c.note)
    }

    /// Write a minimal `qualify-ticket-comment` into alpha's checkout that declares `inputs`
    /// besides `ticket_id` (#3921, #4011).
    pub(super) fn write_check_def(&self, inputs: &[&str]) {
        let dir = self.alpha_dir.path().join(".conductor/workflows");
        std::fs::create_dir_all(&dir).unwrap();
        let extra: String = inputs
            .iter()
            .map(|name| format!("\n    {name} default = \"\""))
            .collect();
        let body = format!(
            "workflow {CHECK_WORKFLOW} {{\n  meta {{\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"ticket\"]\n  }}\n  inputs {{\n    \
             ticket_id required{extra}\n  }}\n  script check {{\n    run = \"true.sh\"\n  }}\n}}\n"
        );
        std::fs::write(dir.join(format!("{CHECK_WORKFLOW}.wf")), body).unwrap();
    }

    /// Take item `n` out and queue its ticket again, for another runner.
    fn queue_again(&mut self, n: usize) {
        self.remove(n);
        self.add_checked(&[n.to_string().as_str()]);
        self.restart();
    }

    /// Hold the ticket runs, so that a checked ticket can be taken out before it starts.
    pub(super) fn hold_runs(&self) {
        let reset = self.now.get() + Duration::days(9);
        self.fake()
            .refuse
            .insert(DEFAULT_WORKFLOW.into(), Some(reset));
    }

    /// Usage refuses nothing any more, and the hold of [`Self::hold_runs`] is over.
    fn end_usage_hold(&self) {
        self.fake().refuse.clear();
        clear_holds(&self.conn).unwrap();
    }
}

#[test]
fn checks_run_one_at_a_time_before_their_tickets_start() {
    let f = Fixture::checked(&["1", "2"]);
    f.settle();
    assert_eq!(f.check_launches().len(), 1);
    assert_eq!(f.check_state(1), Some(CheckState::Checking));
    assert_eq!(f.check_state(2), Some(CheckState::Due));
    assert_eq!(f.state(1), QueueState::Pending);
    assert_eq!(f.runs(), 0);
    // Usage is asked about when the check gets in line and again when it starts.
    assert_eq!(f.fake().admitted, [CHECK_WORKFLOW; 2]);

    f.passes_check();
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.state(1), QueueState::Running);

    f.passes_check();
    assert_eq!(f.check_state(2), Some(CheckState::Passed));
    assert_eq!(f.runs(), 1);
    assert_eq!(f.notices(NOT_READY), 0);
}

/// The held start that `queue status` shows for a check waiting for a place in `check`.
fn waits_for_check_place() -> Option<Wait> {
    Some(Wait::Resource(ResourceWait::StartHeld {
        reason: "waiting for a place in check".into(),
    }))
}

/// Five due tickets and a check pool of three: three checks start, in queue order, and only
/// their tickets are read and admitted.
#[test]
fn a_check_pool_of_three_checks_three_tickets_at_once_in_queue_order() {
    let f = Fixture::checked(&["1", "2", "3", "4", "5"]);
    f.set_check_pool(3);
    f.settle();
    let ids: Vec<String> = (1..=3).map(|n| f.item(n).id).collect();
    assert_eq!(f.checked_items(), ids);
    for n in 1..=3 {
        assert_eq!(f.check_state(n), Some(CheckState::Checking), "item {n}");
    }
    for n in 4..=5 {
        assert_eq!(f.check_state(n), Some(CheckState::Due), "item {n}");
        assert_eq!(f.shown_wait(n), waits_for_check_place(), "item {n}");
    }
    assert_eq!(f.fake().reads, 3, "only the tickets that start are read");
    // Twice per check, as for one: when it gets in line and when it starts.
    assert_eq!(f.asked_about(CHECK_WORKFLOW), 6);
    assert_eq!(f.runs(), 0);
}

/// A queue item's place in a pool of 0 places waits, and one in a pool with no limit, unlimited
/// or external, never does (#4636): here the place of a ticket's ready check.
#[test]
fn a_check_waits_for_a_place_only_in_a_pool_with_places_to_fill() {
    let f = Fixture::checked(&["1", "2", "3"]);
    f.set_check_pool(0);
    f.settle();
    assert!(f.check_launches().is_empty());
    for n in 1..=3 {
        assert_eq!(f.check_state(n), Some(CheckState::Due), "item {n}");
        assert_eq!(f.shown_wait(n), waits_for_check_place(), "item {n}");
    }

    use runkon_pool::PoolSpec;
    for spec in [
        PoolSpec::new(CHECK_POOL, 0).unlimited(),
        PoolSpec::new(CHECK_POOL, 0).external(),
    ] {
        let f = Fixture::checked(&["1", "2", "3"]);
        Stores::on(&f.conn)
            .unwrap()
            .record_sizes(vec![spec.clone()])
            .unwrap();
        f.settle();
        assert_eq!(f.check_launches().len(), 3, "{spec:?}");
        for n in 1..=3 {
            assert_eq!(
                f.check_state(n),
                Some(CheckState::Checking),
                "{spec:?}, item {n}"
            );
            assert_ne!(
                f.shown_wait(n),
                waits_for_check_place(),
                "{spec:?}, item {n}"
            );
        }
    }
}

#[test]
fn a_live_check_pool_size_applies_at_the_next_poll() {
    let f = Fixture::checked(&["1", "2", "3"]);
    f.settle();
    assert_eq!(f.check_launches().len(), 1);
    assert_eq!(f.shown_wait(2), waits_for_check_place());

    // Set on the running runner, without a restart.
    f.set_check_pool(4);
    f.settle();
    assert_eq!(f.check_launches().len(), 3);
    for n in 1..=3 {
        assert_eq!(f.check_state(n), Some(CheckState::Checking), "item {n}");
    }
}

#[test]
fn a_due_check_doesnt_jump_ahead_of_an_earlier_one_waiting_for_a_place() {
    let f = Fixture::checked(&["1", "2", "3", "4"]);
    f.set_check_pool(2);
    f.settle();
    let ids: Vec<String> = (1..=2).map(|n| f.item(n).id).collect();
    assert_eq!(f.checked_items(), ids);
    assert_eq!(f.shown_wait(3), waits_for_check_place());
    assert_eq!(f.shown_wait(4), waits_for_check_place());

    f.passes_check_of(2);
    assert_eq!(f.check_state(2), Some(CheckState::Passed));
    let ids: Vec<String> = [1, 2, 3].map(|n| f.item(n).id).into();
    assert_eq!(f.checked_items(), ids);
    assert_eq!(f.check_state(3), Some(CheckState::Checking));
    assert_eq!(f.check_state(4), Some(CheckState::Due));
    assert_eq!(f.shown_wait(4), waits_for_check_place());
}

/// A check has a place of its own, so unlike the live queue's it doesn't wait for the ticket
/// runs.
#[test]
fn a_check_runs_beside_a_ticket_run() {
    let f = Fixture::new(1);
    f.settle();
    f.add_checked(&["2"]);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.check_state(2), Some(CheckState::Checking));
}

#[test]
fn a_ticket_that_isnt_ready_is_held_and_the_others_go_on() {
    let f = Fixture::checked(&["1", "2", "3"]);
    f.block("alpha#1", "alpha#2");
    f.settle();
    f.fails_check("- Which endpoint should the export call?\n- Is CSV enough?");
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::NotReady));
    assert_eq!(one.shown_state(), "not-ready");
    assert_eq!(
        one.parked_reason.as_deref(),
        Some("not ready: Which endpoint should the export call?")
    );
    let questions = one.check.unwrap().questions.unwrap();
    assert!(questions.contains("Is CSV enough?"), "{questions}");
    // The dependent is checked even while it waits.
    assert_eq!(f.check_state(2), Some(CheckState::Checking));
    assert_eq!(f.notices(NOT_READY), 0, "checks are left to do");

    f.passes_check();
    f.passes_check();
    assert_eq!(f.state(3), QueueState::Running);
    assert_eq!(f.item(2).parked_from, Some(ParkedFrom::Dependency));
    assert_eq!(f.notices(NOT_READY), 1);
    f.settle();
    assert_eq!(f.notices(NOT_READY), 1, "announced once");
    assert_eq!(f.notices(PARKED), 0, "and together, not alone");
}

#[test]
fn should_close_holds_the_ticket_too() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.finish_check(&["should_close", "ticket_ready"], "Already done.");
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::NotReady));
}

#[test]
fn the_check_is_told_about_the_tickets_blockers() {
    let f = Fixture::checked(&["1", "2"]);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    f.block("alpha#1", "alpha#2");
    f.settle();
    let first = f.told_blockers();
    assert!(first.contains("no unmerged blocker"), "{first}");
    f.passes_check();
    let second = f.told_blockers();
    assert!(
        second.contains("alpha#1 \"ticket 1\"")
            && second.contains("the queue waits for it to merge into main"),
        "{second}"
    );

    // One that isn't queued.
    let f = Fixture::checked(&["1"]);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    let syncer = TicketSyncer::new(&f.conn);
    syncer
        .upsert_tickets(&repo.id, &[make_ticket("9", "ticket 9")])
        .unwrap();
    let blocker = syncer.get_by_source_id(&repo.id, "9").unwrap().id;
    insert_blocks_edge(&f.conn, &blocker, &f.item(1).ticket_id);
    f.settle();
    let blockers = f.told_blockers();
    assert!(
        blockers.contains("alpha#9 \"ticket 9\"")
            && blockers.contains("the queue can't resolve it"),
        "{blockers}"
    );
}

#[test]
fn the_check_is_told_about_blockers_that_arent_synced_tickets() {
    let f = Fixture::checked(&["1"]);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    f.sync_unresolved_blockers("1", &[1, 2]);
    let passed = ["other/repo#2".to_string()];
    let ticket_id = f.item(1).ticket_id;
    assert!(crate::tickets::pass_over(&f.conn, &ticket_id, &passed, "2026-01-01").unwrap());
    f.settle();

    let told = f.told_blockers();
    let line = |needle: &str| {
        let found = told.lines().find(|line| line.contains(needle));
        found.unwrap_or_else(|| panic!("no {needle}: {told}"))
    };
    let open = line("other/repo#1 is open; that repo isn't registered");
    assert!(open.contains("the queue holds this ticket until it is closed as completed"));
    let passed = line("other/repo#2 is open");
    assert!(passed.contains("A person decided to start this ticket without it"));
    assert!(line("Probably a typo").contains("part 3"));
    assert!(!told.contains("no unmerged blocker"), "{told}");
}

#[test]
fn a_check_without_the_blockers_input_is_noted_once_per_repo() {
    let f = Fixture::checked(&["1"]);
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    let (lookup, item) = (FakeLookup(f.github.clone()), f.item(1));
    let mut noted = HashSet::new();
    let mut inputs = |declared: &[&str]| {
        f.write_check_def(declared);
        check::check_inputs(
            &f.conn,
            &f.config,
            &lookup,
            &|_| Ok(None),
            &mut noted,
            &item,
            &repo,
        );
        noted.len()
    };
    assert_eq!(inputs(&[check::BLOCKERS_INPUT]), 0);
    assert_eq!(inputs(&[]), 1);

    assert!(!check::note_blockers_input_missing(&mut noted, &repo));
    let other = Repo {
        id: "other".into(),
        ..repo
    };
    assert!(check::note_blockers_input_missing(&mut noted, &other));
    assert!(!check::note_blockers_input_missing(&mut noted, &other));
}

#[test]
fn the_check_gets_only_the_inputs_it_declares() {
    let (base, blockers) = (check::BASE_BRANCH_INPUT, check::BLOCKERS_INPUT);
    for declared in [vec![], vec![base], vec![blockers], vec![base, blockers]] {
        let f = Fixture::new(0);
        f.write_check_def(&declared);
        f.add("alpha", "1", "release/1.0.0", Some(CheckState::Due));
        f.settle();
        let inputs = f.newest_check().inputs;
        assert_eq!(inputs.len(), declared.len() + 1, "{declared:?}");
        assert_eq!(inputs["ticket_id"], f.item(1).ticket_id);
        for name in &declared {
            assert!(inputs.contains_key(*name), "{name}");
        }
        if declared.contains(&base) {
            assert_eq!(inputs[base], "release/1.0.0");
        }
    }
    // Nor when the definition can't be loaded: the check still starts.
    let f = Fixture::checked(&["1"]);
    f.settle();
    assert_eq!(f.newest_check().inputs.len(), 1);
}

#[test]
fn a_check_syncs_the_checkout_first_once_a_minute() {
    let f = Fixture::checked(&["1", "2", "3"]);
    f.settle();
    assert_eq!(f.fake().checkout_syncs, [0], "before the check was created");
    f.passes_check();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.fake().checkout_syncs.len(), 1);

    f.wait(61);
    f.passes_check();
    assert_eq!(f.check_launches().len(), 3);
    assert_eq!(f.fake().checkout_syncs.len(), 2);
}

#[test]
fn the_base_is_fetched_before_a_ticket_is_read_once_a_minute_per_base() {
    let f = Fixture::checked(&["1"]);
    f.add("alpha", "2", "release/1.0.0", Some(CheckState::Due));
    f.add_checked(&["3"]);
    f.settle();
    assert_eq!(f.fake().base_fetches, [("main".to_string(), 0)]);
    f.passes_check();
    f.passes_check();
    assert_eq!(f.check_launches().len(), 3);
    let bases: Vec<String> = f
        .fake()
        .base_fetches
        .iter()
        .map(|(base, _)| base.clone())
        .collect();
    assert_eq!(bases, ["main", "release/1.0.0"]);
}

#[test]
fn a_held_ticket_is_read_again_every_five_minutes_after_its_base() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    let reads = f.fake().reads;
    f.advance(30);
    f.settle();
    assert_eq!(f.fake().reads, reads);

    // A failed fetch leaves the ticket held: the fingerprint is read from the old ref.
    f.fake().base_fetch_fails = true;
    let fetches = f.fake().base_fetches.len();
    f.advance(301);
    f.settle();
    assert_eq!(f.fake().reads, reads + 1);
    assert_eq!(
        f.fake().base_fetches[fetches..],
        [("main".to_string(), reads)],
        "fetched before the read"
    );
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.check_launches().len(), 1);
    assert_eq!(f.check_note(1), None);
}

#[test]
fn a_held_ticket_that_changes_is_checked_again_and_starts_when_ready() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    assert_eq!(f.notices(NOT_READY), 1);
    f.edit_ticket("1");
    f.advance(301);
    f.settle();
    // Checked once the change has settled (#4005).
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    f.passes_check();
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    assert_eq!(f.state(1), QueueState::Running);
}

#[test]
fn a_sync_that_saw_the_held_ticket_rereads_it_at_once() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.edit_ticket("1");
    f.advance(20);
    f.conn
        .execute(
            "UPDATE tickets SET synced_at = ?1 WHERE id = ?2",
            [f.now.get().to_rfc3339(), f.item(1).ticket_id],
        )
        .unwrap();
    let reads = f.fake().reads;
    f.settle();
    assert_eq!(f.fake().reads, reads + 1, "read at once");
    // Checked once the change has settled (#4005).
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
}

/// A burst of edits to a held ticket gets one check (#4005): each change seen starts the settling
/// time over.
#[test]
fn edits_to_a_held_ticket_within_the_settling_time_lead_to_one_check() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    for i in 0..3 {
        f.edit_and_sync(1, &format!("fp-1-edit-{i}"));
        f.settle();
        assert_eq!(f.check_launches().len(), 1, "after edit {i}");
        assert_eq!(f.state(1), QueueState::Parked);
        let note = f.check_note(1).unwrap_or_default();
        assert!(note.contains("unchanged for 90s"), "{note}");
        f.advance(30);
    }
    // Over 90 seconds after the first edit, but not after the last.
    f.settle();
    assert_eq!(f.check_launches().len(), 1, "the time started over");
    f.advance(60);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.check_note(1), None);
    f.passes_check();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.check_launches().len(), 2);
}

/// A comment isn't seen by a sync: the five-minute re-read finds it, and the ticket is read again
/// when the settling time is up, not five minutes later.
#[test]
fn a_change_found_by_the_five_minute_reread_is_checked_once_it_settles() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.edit_ticket("1");
    f.advance(301);
    let reads = f.fake().reads;
    f.settle();
    assert_eq!(f.fake().reads, reads + 1);
    assert_eq!(f.check_launches().len(), 1);
    f.advance(90);
    f.settle();
    assert_eq!(f.fake().reads, reads + 2, "read again when the time was up");
    assert_eq!(f.check_launches().len(), 2);
}

/// A ticket edited while its check runs is checked once more after it, however many edits.
#[test]
fn edits_during_a_check_that_finds_the_ticket_not_ready_lead_to_one_more_check() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.edit_and_sync(1, "fp-1-edit-0");
    f.advance(5);
    f.edit_and_sync(1, "fp-1-edit-1");
    f.fails_check("Which API?");
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.check_launches().len(), 1);
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    f.fails_check("Which API still?");
    f.advance(400);
    f.settle();
    assert_eq!(f.check_launches().len(), 2, "no third check");
}

/// One found ready, but edited during its check, doesn't start before one more check, and isn't
/// announced as not ready.
#[test]
fn an_edit_during_a_check_that_finds_the_ticket_ready_leads_to_one_more_check() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.edit_ticket("1");
    f.passes_check();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.runs(), 0);
    assert_eq!(f.notices(NOT_READY), 0);
    assert_eq!(f.check_launches().len(), 1);
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.notices(NOT_READY), 0);
    f.passes_check();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.check_launches().len(), 2);
}

/// The check after a ready-but-edited one is a real verdict: not ready is announced.
#[test]
fn a_second_check_that_finds_an_edited_ticket_not_ready_is_announced() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.edit_ticket("1");
    f.passes_check();
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.notices(NOT_READY), 0);
    f.fails_check("Which API?");
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    assert_eq!(f.notices(NOT_READY), 1);
}

/// One found ready but edited during its check settles (#4220): it shows when its re-check is
/// due, needs no person and doesn't end `queue wait`. A further edit moves the time. The wait
/// ends, as parked, only once that re-check holds the ticket as not ready.
#[test]
fn an_item_settling_after_an_edit_during_its_check_doesnt_end_the_queue_wait() {
    use crate::queue::wait::{
        wait_for_queue, QueueWaitCause, QueueWaitEvent, QueueWaitOptions, QueueWaitOutcome,
    };
    let settling_until = |f: &Fixture| {
        let until = f.item(1).check.and_then(|c| c.settling_until);
        until.map(|t| {
            DateTime::parse_from_rfc3339(&t)
                .unwrap()
                .with_timezone(&Utc)
        })
    };
    let wait = |f: &Fixture, exit_on: &[QueueWaitEvent]| {
        let opts = QueueWaitOptions {
            timeout: Some(std::time::Duration::from_millis(50)),
            poll_interval: std::time::Duration::from_millis(10),
            exit_on: exit_on.to_vec(),
            ..QueueWaitOptions::default()
        };
        wait_for_queue(&f.conn, &f.config, &opts, &mut |_| {}).unwrap()
    };
    // Every event but a gone runner, which the fixture's runner record doesn't settle.
    let events = [
        QueueWaitEvent::Gate,
        QueueWaitEvent::Parked,
        QueueWaitEvent::Stalled,
        QueueWaitEvent::Slow,
        QueueWaitEvent::Done,
    ];

    let f = Fixture::checked(&["1"]);
    f.settle();
    f.edit_ticket("1");
    let before = f.now.get();
    f.passes_check();
    let after = f.now.get();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(park_kind(&item), Some(ParkKind::Settling));
    assert_eq!(item.shown_state(), "settling");
    assert!(!crate::queue::needs_person(&item, None));
    let due = settling_until(&f).expect("settling_until is set");
    let wait_for = Duration::seconds(90);
    assert!(
        due >= before + wait_for && due <= after + wait_for,
        "{due} not 90s after {before}..{after}"
    );
    assert_eq!(wait(&f, &events[..]).outcome, QueueWaitOutcome::Timeout);

    // Another edit while it settles starts the time over.
    f.advance(30);
    f.edit_and_sync(1, "fp-1-edited-again");
    f.settle();
    let moved = settling_until(&f).expect("still settling");
    assert!(moved >= due + Duration::seconds(30), "{moved} after {due}");
    assert_eq!(f.check_launches().len(), 1);
    assert_eq!(wait(&f, &events[..]).outcome, QueueWaitOutcome::Timeout);

    // Once it settled the runner checks it again, and the mark is gone.
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(settling_until(&f), None);
    assert!(!f
        .raw(1)
        .payload
        .check
        .as_ref()
        .is_some_and(|c| c.edited_during_check));

    // That re-check holds it as not ready: now the wait ends.
    f.fails_check("Which API?");
    let item = f.item(1);
    assert_eq!(park_kind(&item), Some(ParkKind::NotReady));
    assert!(crate::queue::needs_person(&item, None));
    let waited = wait(&f, &QueueWaitEvent::ALL[..]);
    assert_eq!(waited.outcome, QueueWaitOutcome::Parked);
    assert_eq!(waited.outcome.exit_code(), 5);
    let causes: Vec<_> = waited.items.iter().map(|i| i.cause).collect();
    assert_eq!(causes, [QueueWaitCause::NotReady]);
}

/// `queue wait --ignore` ignores the hold there is (#4302): a ticket that is edited, checked again
/// and held again, with the same question, ends the wait.
#[test]
fn an_ignored_hold_ends_the_queue_wait_once_another_check_holds_the_ticket() {
    use crate::queue::wait::{
        wait_for_queue, QueueWaitCause, QueueWaitEvent, QueueWaitOptions, QueueWaitOutcome,
    };
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::NotReady));
    let opts = QueueWaitOptions {
        timeout: Some(std::time::Duration::from_secs(60)),
        poll_interval: std::time::Duration::from_millis(10),
        progress_interval: std::time::Duration::ZERO,
        exit_on: vec![QueueWaitEvent::Parked],
        ignore: vec![f.item(1).label()],
        ..QueueWaitOptions::default()
    };
    let mut polls = 0;
    let waited = wait_for_queue(&f.conn, &f.config, &opts, &mut |_| {
        polls += 1;
        if polls == 2 {
            f.edit_and_sync(1, "fp-1-edited");
            f.settle();
            f.advance(90);
            f.settle();
            assert_eq!(f.check_launches().len(), 2);
            f.fails_check("Which API?");
        }
    })
    .unwrap();
    assert_eq!(polls, 2, "the noted hold ended the wait");
    assert_eq!(waited.outcome, QueueWaitOutcome::Parked);
    let listed: Vec<_> = waited
        .items
        .iter()
        .map(|i| (i.item.id.clone(), i.cause, i.ignored))
        .collect();
    assert_eq!(listed, [(f.item(1).id, QueueWaitCause::NotReady, false)]);
}

/// The ready-but-edited mark isn't in the view: mapping a held item again keeps it, and an item
/// that moved on drops it.
#[test]
fn the_edited_during_check_mark_is_kept_only_while_the_item_is_held() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.edit_ticket("1");
    f.passes_check();
    let marked = |item: &RunkonItem| {
        item.payload
            .check
            .as_ref()
            .is_some_and(|c| c.edited_during_check)
    };
    let held = f.raw(1);
    assert!(marked(&held));

    Stores::on(&f.conn)
        .unwrap()
        .update_view(&f.conn, &f.item(1).id, f.now.get(), |view| {
            view.pr_number = Some(7);
            Ok(())
        })
        .unwrap();
    assert_eq!(f.item(1).pr_number, Some(7));
    assert!(marked(&f.raw(1)), "kept when mapped again");

    f.retry(1, RetryOption::RunPhaseAgain);
    let mut moved_on = f.raw(1);
    moved_on.payload.check = None;
    keep_edited_during_check(&held, &mut moved_on);
    assert!(!marked(&moved_on), "dropped once it moved on");
}

/// However long the setting, the ticket is held and the runner goes on.
#[test]
fn a_huge_settling_time_holds_a_changed_ticket() {
    let mut config = counting_config();
    config.queue.recheck_after_seconds = u64::MAX;
    let f = Fixture::build(config);
    f.add_checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.edit_and_sync(1, "fp-1-edited");
    f.settle();
    f.advance(90);
    f.settle();
    assert_eq!(f.check_launches().len(), 1);
    assert_eq!(f.state(1), QueueState::Parked);
}

/// A person's check-again doesn't wait for the settling time.
#[test]
fn a_check_again_while_the_edits_settle_checks_at_once() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.edit_and_sync(1, "fp-1-edited");
    f.settle();
    assert_eq!(f.check_launches().len(), 1, "settling");
    f.retry(1, RetryOption::RunPhaseAgain);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
}

#[test]
fn no_settling_time_checks_a_changed_ticket_at_once() {
    let mut config = counting_config();
    config.queue.recheck_after_seconds = 0;
    let f = Fixture::build(config);
    f.add_checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.edit_and_sync(1, "fp-1-edited");
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.check_note(1), None);
}

#[test]
fn held_tickets_are_reread_two_per_poll() {
    let mut f = Fixture::checked(&["1", "2", "3"]);
    f.settle();
    for _ in 0..3 {
        f.fails_check("Which API?");
    }
    // Another runner has read none of them.
    f.restart();
    let reads = f.fake().reads;
    for want in [2, 3, 3] {
        f.poll();
        assert_eq!(f.fake().reads, reads + want);
    }
}

#[test]
fn a_held_ticket_is_checked_again_on_a_retry() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.retry(1, RetryOption::RunPhaseAgain);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    f.settle();
    assert_eq!(f.check_launches().len(), 2, "although nothing changed");
}

/// Each check that gives no answer lets its ticket start, with a note.
#[test]
fn a_failed_check_doesnt_hold_the_ticket() {
    type Case = fn(&Fixture);
    let cases: [(Case, Case, &str); 5] = [
        (
            |_| {},
            |f| {
                let run = f.newest_check().run;
                f.end_run(&run, "failed", "boom", 3600);
            },
            "boom",
        ),
        (
            |_| {},
            |f| f.finish_check(&[], "Hmm."),
            "ended without a verdict",
        ),
        (
            |_| {},
            |f| f.delete_run(&f.newest_check().run),
            "no longer exists",
        ),
        (|f| f.fake().create_failures = 1, |_| {}, "couldn't start"),
        (
            |f| f.fake().fingerprint_fails = true,
            |_| {},
            "couldn't read the ticket",
        ),
    ];
    for (before, after, want) in cases {
        let f = Fixture::checked(&["1"]);
        before(&f);
        f.settle();
        after(&f);
        f.settle();
        assert_eq!(f.check_state(1), Some(CheckState::Failed), "{want}");
        let note = f.check_note(1).unwrap();
        assert!(
            note.starts_with("not checked:") && note.contains(want),
            "{note}"
        );
        assert_eq!(f.state(1), QueueState::Running, "{want}");
        assert_eq!(f.notices(PARKED) + f.notices(NOT_READY), 0, "{want}");
    }
}

#[test]
fn a_usage_refusal_holds_the_check_without_failing_it() {
    let f = Fixture::checked(&["1"]);
    let reset = f.now.get() + Duration::hours(1);
    f.fake().refuse.insert(CHECK_WORKFLOW.into(), Some(reset));
    f.settle();
    assert!(f.check_launches().is_empty());
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    assert_eq!(f.runs(), 0);

    let (asked, reads) = (f.asked_about(CHECK_WORKFLOW), f.fake().reads);
    f.settle();
    assert_eq!(f.asked_about(CHECK_WORKFLOW), asked);
    assert_eq!(f.fake().reads, reads, "GitHub isn't asked at every poll");

    f.fake().refuse.clear();
    f.advance(3601);
    f.settle();
    assert_eq!(f.check_launches().len(), 1);
}

#[test]
fn a_usage_hold_rereads_a_stored_verdict_every_five_minutes() {
    // Queued again with its stored verdict, while usage holds the runs.
    let queued_again = || {
        let f = Fixture::checked(&["1"]);
        f.hold_runs();
        f.settle();
        f.passes_check();
        f.remove(1);
        // Edited since its verdict.
        f.edit_ticket("1");
        f.add_checked(&["1"]);
        f
    };
    let f = queued_again();
    let reads = f.fake().reads;
    f.settle();
    assert_eq!(f.fake().reads, reads + 1);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    f.advance(30);
    f.settle();
    assert_eq!(f.fake().reads, reads + 1);
    f.advance(301);
    f.settle();
    assert_eq!(f.fake().reads, reads + 2);
    assert_eq!(f.check_launches().len(), 1);

    // Back to the verdict's text: it applies without a run, even during the hold.
    f.fake().fingerprints.clear();
    f.advance(301);
    f.settle();
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    assert_eq!(f.check_launches().len(), 1);

    let f = queued_again();
    f.settle();
    f.fake().refuse.clear();
    f.advance(10 * 24 * 3600);
    f.settle();
    assert_eq!(f.check_launches().len(), 2, "checked once the hold ended");
}

#[test]
fn a_ticket_with_a_worktree_or_a_pr_or_from_another_tracker_isnt_checked() {
    type Case = fn(&Fixture);
    let cases: [(Case, CheckState); 3] = [
        (
            |f| f.edit(1, |p| p.pr_number = Some(7)),
            CheckState::Skipped,
        ),
        (
            |f| {
                insert_test_worktree(&f.conn, "w-old", "r1", "feat-1-old", "/tmp/w-old");
                f.edit(1, |p| p.worktree_id = Some("w-old".into()));
            },
            CheckState::Skipped,
        ),
        (
            |f| {
                f.conn
                    .execute("UPDATE tickets SET source_type = 'jira'", [])
                    .unwrap();
            },
            CheckState::Failed,
        ),
    ];
    for (change, want) in cases {
        let f = Fixture::checked(&["1"]);
        change(&f);
        // Nor does a usage hold of the checks keep it.
        f.fake().refuse.insert(CHECK_WORKFLOW.into(), None);
        f.settle();
        assert_eq!(f.check_state(1), Some(want));
        assert!(f.check_launches().is_empty());
        assert_eq!(f.state(1), QueueState::Running);
    }
}

#[test]
fn a_current_verdict_is_reused_after_a_readd_and_a_restart() {
    let mut f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.passes_check();
    f.queue_again(1);
    f.settle();
    assert_eq!(f.check_launches().len(), 1, "the verdict still matches");
    assert_eq!(f.check_state(1), Some(CheckState::Passed));

    // A held verdict is reused too, and holds the ticket without a run.
    let mut f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    f.queue_again(1);
    f.settle();
    assert_eq!(f.check_launches().len(), 1);
    assert_eq!(f.item(1).shown_state(), "not-ready");
    assert_eq!(f.reason(1), "not ready: Which API?");
}

#[test]
fn a_verdict_of_an_older_text_is_not_reused() {
    let mut f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.passes_check();
    f.edit_ticket("1");
    f.fake().refuse.clear();
    f.queue_again(1);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
}

/// Such a check lets the ticket go on, but its end isn't kept as an answer.
#[test]
fn a_check_that_ended_without_a_verdict_is_made_again_when_readded() {
    let mut f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.finish_check(&[], "Hmm.");
    assert_eq!(f.check_state(1), Some(CheckState::Failed));
    f.queue_again(1);
    f.settle();
    assert_eq!(f.check_launches().len(), 2);
    assert_eq!(f.check_state(1), Some(CheckState::Checking));
}

// ---------------------------------------------------------------------------------------
// `queue recheck` (#4303)
// ---------------------------------------------------------------------------------------

/// `conductor queue recheck alpha#<n>`.
fn recheck(f: &Fixture, n: usize) -> Result<RecheckOutcome> {
    recheck_item(
        &f.conn,
        &f.config,
        &format!("alpha#{n}"),
        crate::queue::Actor::Person,
    )
}

fn stored_verdict(f: &Fixture, n: usize) -> Option<check::StoredVerdict> {
    check::get_verdict(&f.conn, &f.item(n).ticket_id).unwrap()
}

/// The labels of what item `n` waits on, as `queue status` shows them.
fn waits_on(f: &Fixture, n: usize) -> Vec<String> {
    let id = f.item(n).id;
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let entry = entries.into_iter().find(|e| e.item.id == id).unwrap();
    entry.waiting_on.iter().map(|w| w.label()).collect()
}

/// alpha#1, `ready` with a passed check: usage holds its run.
fn passed_and_ready() -> Fixture {
    let f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.passes_check();
    assert_eq!(f.state(1), QueueState::Ready);
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    f
}

/// Assert that a recheck of alpha#1 makes its check due and forgets the verdict, and that one
/// more check runs before the ticket starts.
#[track_caller]
fn assert_checked_again(f: &Fixture, case: &str) {
    let checks = f.check_launches().len();
    let outcome = recheck(f, 1).unwrap();
    assert_eq!(outcome.status, RecheckStatus::Due, "{case}");
    assert_eq!(outcome.item.state, QueueState::Pending, "{case}");
    assert_eq!(f.check_state(1), Some(CheckState::Due), "{case}");
    assert_eq!(f.check_note(1), None, "{case}");
    assert_eq!(stored_verdict(f, 1), None, "{case}");

    f.end_usage_hold();
    f.settle();
    assert_eq!(f.check_launches().len(), checks + 1, "{case}");
    assert_eq!(f.check_state(1), Some(CheckState::Checking), "{case}");
    assert_eq!(f.runs(), 0, "{case}: started before its check ended");
}

/// The usage hold that kept the passed ticket is over by then: only the check keeps it.
#[test]
fn a_recheck_of_a_ready_ticket_that_passed_checks_it_before_it_starts() {
    let f = passed_and_ready();
    assert!(stored_verdict(&f, 1).is_some());
    let position = f.item(1).position;
    assert_checked_again(&f, "passed");
    assert_eq!(f.item(1).position, position);
    f.passes_check();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.runs(), 1);
}

#[test]
fn a_recheck_of_a_pending_ticket_that_passed_keeps_its_place_and_blockers() {
    let f = Fixture::checked(&["1", "2", "3"]);
    f.block("alpha#1", "alpha#2");
    f.settle();
    for _ in 0..3 {
        f.passes_check();
    }
    assert_eq!(f.state(1), QueueState::Running);
    let before = f.item(2);
    assert_eq!(before.state, QueueState::Ready);
    assert_eq!(before.check_state(), Some(CheckState::Passed));
    assert_eq!(waits_on(&f, 2), ["alpha#1"]);

    assert_eq!(recheck(&f, 2).unwrap().status, RecheckStatus::Due);
    let positions = [1, 2, 3].map(|n| f.item(n).position);
    assert!(positions.is_sorted(), "{positions:?}");
    assert_eq!(f.item(2).position, before.position);
    assert_eq!(f.check_state(2), Some(CheckState::Due));
    assert_eq!(waits_on(&f, 2), ["alpha#1"]);

    f.settle();
    assert_eq!(f.check_launches().len(), 4);
    assert_eq!(f.newest_check().item, before.id);
    f.passes_check();
    assert_eq!(f.state(2), QueueState::Ready);
    assert_eq!(waits_on(&f, 2), ["alpha#1"]);
    assert_eq!(f.runs(), 1);
}

/// One parked behind a parked blocker stays parked behind it.
#[test]
fn a_recheck_keeps_a_ticket_waiting_behind_a_parked_one() {
    let f = Fixture::checked(&["1", "2"]);
    f.block("alpha#1", "alpha#2");
    f.settle();
    f.fails_check("Which API?");
    f.passes_check();
    assert_eq!(park_kind(&f.item(2)), Some(ParkKind::Waiting));

    let outcome = recheck(&f, 2).unwrap();
    assert_eq!(outcome.status, RecheckStatus::Due);
    assert_eq!(park_kind(&outcome.item), Some(ParkKind::Waiting));
    f.settle();
    assert_eq!(f.check_state(2), Some(CheckState::Checking));
    assert_eq!(park_kind(&f.item(2)), Some(ParkKind::Waiting));
}

#[test]
fn a_recheck_that_finds_a_passed_ticket_not_ready_holds_it() {
    let f = passed_and_ready();
    assert_checked_again(&f, "passed");
    f.fails_check("Which API?");
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::NotReady));
    assert_eq!(f.reason(1), "not ready: Which API?");
    assert_eq!(f.notices(NOT_READY), 1);
    f.settle();
    assert_eq!(f.runs(), 0);
}

#[test]
fn a_recheck_works_on_a_held_a_settling_a_failed_and_an_overridden_check() {
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.fails_check("Which API?");
    assert_checked_again(&f, "held");

    // It doesn't wait for the edits to settle.
    let f = Fixture::checked(&["1"]);
    f.settle();
    f.edit_ticket("1");
    f.passes_check();
    assert_eq!(park_kind(&f.item(1)), Some(ParkKind::Settling));
    assert_checked_again(&f, "settling");

    let f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.finish_check(&[], "Hmm.");
    assert_eq!(f.check_state(1), Some(CheckState::Failed));
    assert_checked_again(&f, "failed");

    let f = Fixture::checked(&["1"]);
    f.hold_runs();
    f.settle();
    f.fails_check("Which API?");
    approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &StoredLookup,
        crate::queue::Actor::Person,
    )
    .unwrap();
    f.settle();
    assert_eq!(f.check_state(1), Some(CheckState::Overridden));
    assert_checked_again(&f, "overridden");
}

/// Assert that a recheck of alpha#1 under `config` is refused with `code` and leaves the item and
/// its ticket's verdict as they were.
#[track_caller]
fn assert_recheck_refused(f: &Fixture, config: &Config, code: &str) -> String {
    let before = (f.raw(1), stored_verdict(f, 1));
    let refused = match recheck_item(&f.conn, config, "alpha#1", crate::queue::Actor::Person) {
        Err(ConductorError::QueueRecheckRefused(refused)) => refused,
        other => panic!("not a recheck refusal: {other:?}"),
    };
    assert_eq!(refused.reason.code(), code);
    assert!(refused.message.contains("alpha#1"), "{}", refused.message);
    assert_eq!((f.raw(1), stored_verdict(f, 1)), before, "{code}");
    refused.message
}

#[test]
fn a_recheck_is_refused_with_its_reason_and_changes_nothing() {
    let running = || {
        let f = Fixture::checked(&["1"]);
        f.settle();
        f.passes_check();
        assert_eq!(f.state(1), QueueState::Running);
        f
    };
    let f = running();
    let why = assert_recheck_refused(&f, &f.config, "queue_item_started");
    assert!(why.contains("running"), "{why}");

    f.run_fails(1, "boom");
    let why = assert_recheck_refused(&f, &f.config, "queue_item_started");
    assert!(why.contains("conductor queue retry alpha#1"), "{why}");

    let f = passed_and_ready();
    set_state(&f.conn, &f.item(1).id, QueueState::Merged, None).unwrap();
    let why = assert_recheck_refused(&f, &f.config, "queue_item_finished");
    assert!(why.contains("merged"), "{why}");

    // Pending again after a start-over, with the worktree of its last run.
    let f = passed_and_ready();
    insert_test_worktree(&f.conn, "w-old", "r1", "feat-1-old", "/tmp/w-old");
    f.edit(1, |p| p.worktree_id = Some("w-old".into()));
    let why = assert_recheck_refused(&f, &f.config, "queue_item_started");
    assert!(why.contains("worktree"), "{why}");

    let f = Fixture::new(1);
    let why = assert_recheck_refused(&f, &f.config, "queue_item_not_checked");
    assert!(why.contains("--no-check"), "{why}");

    let f = passed_and_ready();
    let mut off = f.config.clone();
    off.repos.entry("alpha".into()).or_default().queue_check = Some(false);
    let why = assert_recheck_refused(&f, &off, "queue_check_off");
    assert!(why.contains("queue_check = false"), "{why}");

    let f = passed_and_ready();
    edit_item(&f.conn, &f.item(1).id, |item| {
        item.check.as_mut().unwrap().state = CheckState::Skipped;
    })
    .unwrap();
    let why = assert_recheck_refused(&f, &f.config, "queue_check_skipped");
    assert!(why.contains("skipped"), "{why}");
}

#[test]
fn a_recheck_by_an_unknown_id_is_refused_as_not_found() {
    let f = passed_and_ready();
    let id = f.item(1).id;
    f.remove(1);
    match recheck_item_by_id(&f.conn, &f.config, &id, crate::queue::Actor::Person) {
        Err(ConductorError::QueueRecheckRefused(refused)) => {
            assert_eq!(refused.reason, RecheckRefusalReason::NotFound)
        }
        other => panic!("not a recheck refusal: {other:?}"),
    }
}

#[test]
fn a_recheck_of_a_due_or_a_running_check_says_so_and_changes_nothing() {
    let f = Fixture::checked(&["1", "2"]);
    f.settle();
    for (n, status, says) in [
        (1, RecheckStatus::Checking, "being checked now"),
        (2, RecheckStatus::AlreadyDue, "already due"),
    ] {
        let before = f.raw(n);
        let outcome = recheck(&f, n).unwrap();
        assert_eq!(outcome.status, status);
        let message = outcome.message(true);
        assert!(message.contains(says), "{message}");
        assert_eq!(f.raw(n), before);
    }
    f.settle();
    assert_eq!(f.check_launches().len(), 1);
}

#[test]
fn a_recheck_wakes_the_runner() {
    use crate::test_helpers::wake_count;
    let f = passed_and_ready();
    let before = wake_count(&f.conn);
    recheck(&f, 1).unwrap();
    assert!(wake_count(&f.conn) > before);
    // One that changes nothing wakes no one.
    let before = wake_count(&f.conn);
    recheck(&f, 1).unwrap();
    assert_eq!(wake_count(&f.conn), before);
}

/// A recheck that comes while the runner makes the ticket's worktree is too late.
#[test]
fn a_recheck_of_a_ticket_being_started_is_refused() {
    let f = passed_and_ready();
    let answer = Arc::new(Mutex::new(None));
    let (told, config) = (answer.clone(), f.config.clone());
    f.on_worktree(move |conn| {
        let answer = recheck_item_at(
            conn,
            &config,
            "alpha#1",
            crate::test_helpers::t0(),
            crate::queue::Actor::Person,
        );
        *told.lock().unwrap() = Some(answer.map(|o| o.status));
    });
    f.end_usage_hold();
    f.settle();
    match answer.lock().unwrap().take() {
        Some(Err(ConductorError::QueueRecheckRefused(refused))) => {
            assert_eq!(refused.reason, RecheckRefusalReason::Started)
        }
        other => panic!("not a recheck refusal: {other:?}"),
    }
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
}

/// The runner claimed the ticket for its run just before the recheck was written.
#[test]
fn a_ticket_sent_back_to_its_check_doesnt_start_on_an_older_claim() {
    let f = passed_and_ready();
    f.end_usage_hold();
    recheck(&f, 1).unwrap();
    let run = f.host.phases().get(&RUN_PHASE.into()).unwrap();
    let answer = f.host.prepare(&f.raw(1), run);
    assert!(
        matches!(answer, Err(QueueError::Transient { .. })),
        "{answer:?}"
    );
    assert_eq!(f.item(1).worktree_id, None);
}

//! The mapping, on the fixture database of the queue's golden tests (#4017) and on rows it doesn't
//! have.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, SubsecRound, Utc};
use runkon_queue::{
    after_status, wait_for, Blocker, ItemRef, NewItem, PersonRequest, PhaseState, QueueStore,
    SqliteQueueStore, StoredItem, Wait, WaitFacts,
};
use rusqlite::types::Value;
use rusqlite::Connection;

use super::item::PREPARE_PHASE;
use super::item::{AGENT_POOL, CHECK_PHASE, MERGE_PHASE, RUN_PHASE, TICKET_BLOCKERS};
use super::mapping::{
    drop_prepare, has_prepare, retry_actions, to_runkon, upgrade_sent_back_park, RunkonItem,
};
use super::*;
use crate::config::{Config, QueueConfig};
use crate::queue::check::{upsert_verdict, StoredVerdict};
use crate::queue::readiness::{evaluate, item_facts, GateLookup, StoredLookup};
use crate::queue::store::after_label;
use crate::queue::{
    self, AlreadyFixed, BeingFixed, CheckState, ItemBaseConflict, ItemCheck, ItemHold, ParkedFrom,
    QueueItem, QueueState, RetryAction, RetryAfter, SignOff, Verdict,
};
use crate::repo::RepoManager;
use crate::test_helpers::{
    self, database_of_0_35, database_of_0_36, insert_test_repo, make_ticket, open_test_db_file,
    queue_fixture as fx,
};
use crate::tickets::TicketSyncer;

/// A database file, and the connection the test writes it with.
struct Db {
    _dir: tempfile::TempDir,
    path: PathBuf,
    conn: Connection,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        // The rows name runs and worktrees that don't exist.
        conn.pragma_update(None, "foreign_keys", "off").unwrap();
        Db {
            _dir: dir,
            path,
            conn,
        }
    }

    /// The fixture's items, each copied again now that all of them are there.
    fn with_fixture() -> (Self, fx::QueueFixture) {
        let db = Db::new();
        let fixture = fx::seed_items(&db.conn);
        // The answered run, as an engine leaves it while its pool is full.
        let answered = queue::get_item(&db.conn, fixture.item(fx::ANSWERED)).unwrap();
        let run = answered.workflow_run_id.unwrap();
        let pool = runkon_queue::PoolKey::new(AGENT_POOL);
        queue::suspend_for_place(&db.conn, &run, &pool, "implement");
        for row in &fixture.rows {
            db.copy(row);
        }
        (db, fixture)
    }

    /// Store `row` as the mapping puts it into runkon: enqueued, then moved to where it is.
    fn copy(&self, row: &QueueItem) {
        let facts = item_facts(&self.conn, row, GateLookup::Strict, test_helpers::t0()).unwrap();
        let item = to_runkon(row, &facts).unwrap();
        let new = NewItem::new(item.payload.clone(), item.phases.clone())
            .with_id(item.id)
            .at_position(item.position)
            .depending_on(item.depends_on.clone())
            .with_max_attempts(item.max_attempts)
            .with_unique_key(&item.payload.ticket_id)
            .encode()
            .unwrap();
        let store = self.store();
        let mut full = item.encode().unwrap();
        full.revision = store.enqueue(new, item.created_at).unwrap().revision;
        let stored = store.update(&full, item.updated_at).unwrap();
        assert!(stored.is_applied(), "{}", row.label());
    }

    fn store(&self) -> SqliteQueueStore {
        SqliteQueueStore::open(&self.path).unwrap()
    }

    fn stored(&self, id: &str) -> StoredItem {
        let id = id.parse().unwrap();
        self.store()
            .get(&id)
            .unwrap()
            .unwrap_or_else(|| panic!("{id} wasn't copied"))
    }

    fn copied(&self, id: &str) -> RunkonItem {
        self.stored(id).decode().unwrap()
    }

    /// Store `item`, changed from its copy, over it.
    fn store_again(&self, item: &RunkonItem) {
        let mut full = item.encode().unwrap();
        full.revision = self.stored(&item.id.to_string()).revision;
        let stored = self.store().update(&full, item.updated_at).unwrap();
        assert!(stored.is_applied(), "{}", item.id);
    }

    /// The copied item of `row`, mapped back with what a host reads outside runkon's store.
    fn back(&self, row: &QueueItem, blocked: bool) -> QueueItem {
        let item = self.copied(&row.id);
        let answer = self
            .store()
            .remembered(&row.ticket_id, &CHECK_PHASE.into())
            .unwrap()
            .map(|r| from_remembered(&r).unwrap());
        let facts = RowFacts {
            names: TicketNames::read(&self.conn, &item.payload).unwrap(),
            blocked,
            after_label: after_label(&self.conn, &item).unwrap(),
            answer,
        };
        from_runkon(&item, facts).unwrap()
    }

    /// Whether a blocker of `row` is open, from the reference its copied item depends on.
    fn blocked(&self, row: &QueueItem) -> bool {
        let refs = self.copied(&row.id).depends_on;
        assert_eq!(
            refs,
            [ItemRef::external(TICKET_BLOCKERS, row.ticket_id.clone())]
        );
        !evaluate(&self.conn, &Config::default(), row, &StoredLookup)
            .unwrap()
            .ready
    }

    /// The item of a new ticket `n`, in place `n` of the queue: `pending`, then changed by
    /// `change`. Not stored yet.
    fn row(&self, n: &str, change: impl Fn(&mut QueueItem)) -> QueueItem {
        let repo = RepoManager::new(&self.conn, &Config::default())
            .get_by_slug("matrix")
            .unwrap();
        let syncer = TicketSyncer::new(&self.conn);
        syncer
            .upsert_tickets(&repo.id, &[make_ticket(n, &format!("ticket {n}"))])
            .unwrap();
        let ticket = syncer.get_by_source_id(&repo.id, n).unwrap();
        let now = test_helpers::t0().to_rfc3339();
        let mut row = QueueItem {
            id: crate::new_id(),
            repo_id: repo.id,
            repo_slug: repo.slug,
            ticket_id: ticket.id,
            ticket_source_id: ticket.source_id,
            ticket_title: ticket.title,
            ticket_url: ticket.url,
            base_branch: "main".into(),
            workflow: queue::DEFAULT_WORKFLOW.into(),
            position: n.parse().unwrap(),
            state: QueueState::Pending,
            workflow_run_id: None,
            worktree_id: None,
            pr_number: None,
            parked_reason: None,
            created_at: now.clone(),
            updated_at: now,
            merge_run_id: None,
            prepare_run_id: None,
            sign_off: None,
            parked_from: None,
            parked_on: None,
            resume_from_step: None,
            already_fixed: None,
            after: None,
            being_fixed: None,
            check: None,
            hold: None,
            hold_ended: None,
            transient_retry_at: None,
            fix_from_note: None,
            base_conflict: None,
            send_backs: Vec::new(),
            done_blockers: Vec::new(),
            handed_off: None,
            after_release: None,
            milestone_mismatch: None,
            finished_run: None,
            start_holds: Vec::new(),
        };
        change(&mut row);
        row
    }

    /// [`Self::row`], stored.
    fn copied_row(&self, n: &str, change: impl Fn(&mut QueueItem)) -> QueueItem {
        let row = self.row(n, change);
        self.copy(&row);
        row
    }

    fn with_matrix_repo() -> Self {
        let db = Db::new();
        insert_test_repo(&db.conn, &crate::new_id(), "matrix", "/nonexistent/matrix");
        db
    }
}

/// `text` as runkon keeps it: whole microseconds.
fn micros(text: &str) -> String {
    text.parse::<DateTime<Utc>>()
        .unwrap_or_else(|e| panic!("{text:?}: {e}"))
        .trunc_subsecs(6)
        .to_rfc3339()
}

/// Every field of `item`, by name. Destructured without `..`, so a new field doesn't compile
/// until the mapping carries it.
fn fields(item: &QueueItem) -> BTreeMap<&'static str, String> {
    let QueueItem {
        id,
        repo_id,
        repo_slug,
        ticket_id,
        ticket_source_id,
        ticket_title,
        ticket_url,
        base_branch,
        workflow,
        position,
        state,
        workflow_run_id,
        worktree_id,
        pr_number,
        parked_reason,
        created_at,
        updated_at,
        merge_run_id,
        prepare_run_id,
        sign_off,
        parked_from,
        parked_on,
        resume_from_step,
        already_fixed,
        after,
        being_fixed,
        check,
        hold,
        hold_ended,
        transient_retry_at,
        fix_from_note,
        base_conflict,
        send_backs,
        done_blockers,
        handed_off,
        after_release,
        milestone_mismatch,
        finished_run,
        start_holds,
    } = item;
    let mut out = BTreeMap::from([
        ("id", id.clone()),
        ("repo_id", repo_id.clone()),
        ("repo_slug", repo_slug.clone()),
        ("ticket_id", ticket_id.clone()),
        ("ticket_source_id", ticket_source_id.clone()),
        ("ticket_title", ticket_title.clone()),
        ("ticket_url", ticket_url.clone()),
        ("base_branch", base_branch.clone()),
        ("workflow", workflow.clone()),
        ("position", position.to_string()),
        ("state", state.to_string()),
        ("workflow_run_id", format!("{workflow_run_id:?}")),
        ("worktree_id", format!("{worktree_id:?}")),
        ("pr_number", format!("{pr_number:?}")),
        ("parked_reason", format!("{parked_reason:?}")),
        ("created_at", micros(created_at)),
        ("updated_at", micros(updated_at)),
        ("merge_run_id", format!("{merge_run_id:?}")),
        ("prepare_run_id", format!("{prepare_run_id:?}")),
        ("sign_off", format!("{sign_off:?}")),
        ("parked_from", format!("{parked_from:?}")),
        ("parked_on", format!("{parked_on:?}")),
        ("resume_from_step", format!("{resume_from_step:?}")),
        ("already_fixed", format!("{already_fixed:?}")),
        ("hold_ended", format!("{hold_ended:?}")),
        ("transient_retry_at", format!("{transient_retry_at:?}")),
        ("fix_from_note", format!("{fix_from_note:?}")),
        ("send_backs", format!("{send_backs:?}")),
        ("done_blockers", format!("{done_blockers:?}")),
        ("handed_off", format!("{handed_off:?}")),
        ("after_release", format!("{after_release:?}")),
        ("milestone_mismatch", format!("{milestone_mismatch:?}")),
        ("finished_run", format!("{finished_run:?}")),
        ("start_holds", format!("{start_holds:?}")),
    ]);
    if let Some(ItemBaseConflict { files, since }) = base_conflict {
        out.insert(
            "base_conflict",
            format!("{} {}", files.join(","), micros(since)),
        );
    }
    if let Some(AlreadyFixed {
        run_id,
        base,
        fixed_by,
        comment_url,
    }) = already_fixed
    {
        out.insert(
            "already_fixed",
            format!("{run_id} {base} {fixed_by:?} {comment_url:?}"),
        );
    }
    if let Some(RetryAfter {
        item_id,
        ticket_id,
        action,
    }) = after
    {
        out.insert("after", format!("{item_id} {ticket_id} {action:?}"));
    }
    if let Some(BeingFixed { note, since, until }) = being_fixed {
        out.insert(
            "being_fixed",
            format!("{note} {} {}", micros(since), micros(until)),
        );
    }
    if let Some(ItemHold { item_id, ticket_id }) = hold {
        out.insert("hold", format!("{item_id} {ticket_id}"));
    }
    if let Some(ItemCheck {
        state,
        note,
        run_id,
        fingerprint,
        verdict,
        questions,
        checked_at,
        settling_until,
    }) = check
    {
        out.insert("check.state", state.to_string());
        out.insert("check.note", format!("{note:?}"));
        out.insert("check.run_id", format!("{run_id:?}"));
        out.insert("check.fingerprint", format!("{fingerprint:?}"));
        out.insert("check.verdict", format!("{verdict:?}"));
        out.insert("check.questions", format!("{questions:?}"));
        out.insert(
            "check.checked_at",
            format!("{:?}", checked_at.as_deref().map(micros)),
        );
        out.insert("check.settling_until", format!("{settling_until:?}"));
    }
    out
}

/// Every row of `table`, every column.
fn dump(conn: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut stmt = conn
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let columns = stmt.column_count();
    let rows = stmt
        .query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
        .unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

// ---------------------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------------------

#[test]
fn every_fixture_item_round_trips_with_every_field() {
    let (db, fixture) = Db::with_fixture();
    for row in &fixture.rows {
        let back = db.back(row, db.blocked(row));
        assert_eq!(fields(&back), fields(row), "{}", row.label());
    }
}

#[test]
fn the_copy_keeps_the_queue_order() {
    let (db, fixture) = Db::with_fixture();
    let copied: Vec<String> = db
        .store()
        .list()
        .unwrap()
        .iter()
        .map(|i| i.id.to_string())
        .collect();
    let rows: Vec<String> = fixture.rows.into_iter().map(|i| i.id).collect();
    assert_eq!(copied, rows);
}

/// What `wait_for` says of a copied item, without the parts that differ per run.
fn wait_name(wait: Option<&Wait>) -> &'static str {
    match wait {
        None => "nothing",
        Some(Wait::Person(PersonRequest::Parked { .. })) => "person: parked",
        Some(Wait::Person(PersonRequest::Gate { .. })) => "person: gate",
        Some(Wait::BeingFixed(_)) => "being fixed",
        Some(Wait::Blocker { .. }) => "blocker",
        Some(Wait::After { .. }) => "after",
        Some(Wait::Host { .. }) => "host",
        Some(_) => "something the facts don't give",
    }
}

/// `wait_for` gets the blockers, the `after` status and the host's hold. The pool, the runner
/// and the usage limit are left out: they aren't the item's state.
#[test]
fn copied_items_wait_for_what_the_queue_status_shows() {
    let expected = [
        (fx::CHECK_DUE, "nothing"),
        (fx::BLOCKED, "blocker"),
        (fx::READY, "nothing"),
        (fx::READY_HELD_BY_USAGE, "nothing"),
        (fx::RUNNING, "nothing"),
        (fx::GATED, "person: gate"),
        // Its wait for a slot is its run's own.
        (fx::ANSWERED, "nothing"),
        (fx::APPROVED, "nothing"),
        // The mapping reports the hold (#4019, Decided 3).
        (fx::MERGE_HELD_AFTER, "nothing"),
        (fx::MERGING, "nothing"),
        (fx::MERGE_GATED, "person: gate"),
        (fx::FAILED, "person: parked"),
        (fx::MERGE_FAILED, "person: parked"),
        (fx::SIGN_OFF, "person: parked"),
        (fx::DEPENDENT, "blocker"),
        (fx::ALREADY_FIXED, "person: parked"),
        (fx::NOT_READY, "person: parked"),
        (fx::HELD_FOR_PERSON, "host"),
        (fx::BEING_FIXED, "being fixed"),
        (fx::RETRY_AFTER, "after"),
        (fx::BETA_FAILED, "person: parked"),
        (fx::GAMMA_RUNNING, "nothing"),
        (fx::GAMMA_RETRY_AFTER, "after"),
        (fx::DELTA_DEPENDENT, "blocker"),
        (fx::EPSILON_SLOW, "nothing"),
    ];
    let (db, fixture) = Db::with_fixture();
    let entries = queue::snapshot_at(&db.conn, &Config::default(), test_helpers::t0()).unwrap();
    assert_eq!(entries.len(), expected.len());
    let store = db.store();
    let now = test_helpers::t0();
    for label in [fx::MERGED, fx::CLOSED] {
        let item = db.copied(fixture.item(label));
        assert_eq!(wait_for(&item, &WaitFacts::default(), now), None, "{label}");
    }
    for (label, want) in expected {
        let entry = entries
            .iter()
            .find(|e| e.item.id == fixture.item(label))
            .unwrap();
        let item = db.copied(&entry.item.id);
        let blocked = db.blocked(&entry.item);
        let facts = WaitFacts {
            blockers: blocked
                .then(|| Blocker {
                    item: item.depends_on[0].clone(),
                    label: "a blocker".into(),
                })
                .into_iter()
                .collect(),
            after: item.after.as_ref().map(|after| {
                let other = store.get(&after.item).unwrap();
                after_status(after, other.as_ref(), now)
            }),
            host_hold: item.payload.hold_merge.clone(),
            ..WaitFacts::default()
        };
        let wait = wait_for(&item, &facts, now);
        assert_eq!(wait_name(wait.as_ref()), want, "{label}");
        assert_eq!(
            matches!(wait, Some(Wait::Person(_))),
            entry.needs_person_at(now),
            "{label}: whether it needs a person"
        );

        let back = db.back(&entry.item, blocked);
        assert_eq!(back.state, entry.item.state, "{label}");
        assert_eq!(back.shown_state(), entry.item.shown_state(), "{label}");
        assert_eq!(back.hold, entry.item.hold, "{label}");
        let options: Vec<_> = entry
            .retry
            .iter()
            .flat_map(|plan| &plan.options)
            .map(|o| (o.action, o.from_step.clone()))
            .collect();
        assert_eq!(retry_actions(&item), options, "{label}");
    }
}

#[test]
fn a_copied_gate_is_the_one_the_run_waits_at() {
    let (db, fixture) = Db::with_fixture();
    for label in [fx::GATED, fx::MERGE_GATED] {
        let row = queue::get_item(&db.conn, fixture.item(label)).unwrap();
        let open = item_facts(&db.conn, &row, GateLookup::Strict, test_helpers::t0())
            .unwrap()
            .waiting_gate
            .unwrap();
        let item = db.copied(&row.id);
        match wait_for(&item, &WaitFacts::default(), test_helpers::t0()) {
            Some(Wait::Person(PersonRequest::Gate {
                gate: Some(gate), ..
            })) => {
                assert_eq!(gate.run_id, open.run_id, "{label}");
                assert_eq!(gate.gate_name, open.step_name, "{label}");
                assert_eq!(gate.kind.as_str(), open.gate_type, "{label}");
                assert_eq!(gate.prompt, open.prompt, "{label}");
            }
            other => panic!("{label} waits for {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Rows the fixture doesn't have
// ---------------------------------------------------------------------------------------

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

/// `item` is parked by the lane `from` for `reason`.
/// The phase `item` is in, by name.
fn phase_of(item: &RunkonItem) -> Option<&str> {
    match &item.phase {
        PhaseState::InPhase { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

fn park(item: &mut QueueItem, from: ParkedFrom, reason: &str) {
    item.state = QueueState::Parked;
    item.parked_from = Some(from);
    item.parked_reason = some(reason);
}

#[test]
fn every_state_and_check_state_round_trips() {
    let db = Db::with_matrix_repo();
    let other = db.copied_row("1", |_| {});
    let now = test_helpers::t0().to_rfc3339();
    let found = AlreadyFixed {
        run_id: "run-x".into(),
        base: "main".into(),
        fixed_by: None,
        comment_url: None,
    };
    let held_for = format!("{}QA merges it", queue::MERGE_HOLD_PREFIX);
    let hold = ItemHold {
        item_id: other.id.clone(),
        ticket_id: other.ticket_id.clone(),
    };
    let after = |action| {
        Some(RetryAfter {
            item_id: other.id.clone(),
            ticket_id: other.ticket_id.clone(),
            action,
        })
    };
    let states: &[&dyn Fn(&mut QueueItem)] = &[
        &|_: &mut QueueItem| {},
        &|item: &mut QueueItem| item.state = QueueState::Ready,
        // A retry that resumes the run.
        &|item: &mut QueueItem| {
            item.state = QueueState::Ready;
            item.workflow_run_id = some("run-a");
            item.resume_from_step = some("verify");
        },
        // A retry that goes on where the run paused, with no step (#4561).
        &|item: &mut QueueItem| {
            item.state = QueueState::Ready;
            item.workflow_run_id = some("run-x");
        },
        // A step without a run to resume.
        &|item: &mut QueueItem| {
            item.state = QueueState::Ready;
            item.resume_from_step = some("verify");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Running;
            item.workflow_run_id = some("run-b");
        },
        // Resuming: the step stays until the run goes on.
        &|item: &mut QueueItem| {
            item.state = QueueState::Running;
            item.workflow_run_id = some("run-c");
            item.resume_from_step = some("verify");
            item.merge_run_id = some("old-merge");
        },
        // At a gate no person answers.
        &|item: &mut QueueItem| {
            item.state = QueueState::Gated;
            item.workflow_run_id = some("run-d");
        },
        // Approved by a person after an earlier merge run asked for the sign-off.
        &|item: &mut QueueItem| {
            item.state = QueueState::Approved;
            item.workflow_run_id = some("run-e");
            item.merge_run_id = some("merge-e");
            item.sign_off = Some(SignOff::Given);
            item.hold_ended = some("matrix#9 failed");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Merging;
            item.workflow_run_id = some("run-f");
            item.merge_run_id = some("merge-f");
        },
        // Preparing its PR off the merge lane, at a gate there, prepared, and merging after it.
        &|item: &mut QueueItem| {
            item.state = QueueState::Preparing;
            item.workflow_run_id = some("run-f2");
            item.prepare_run_id = some("prepare-f2");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Gated;
            item.workflow_run_id = some("run-f3");
            item.prepare_run_id = some("prepare-f3");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Prepared;
            item.workflow_run_id = some("run-f4");
            item.prepare_run_id = some("prepare-f4");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Merging;
            item.workflow_run_id = some("run-f5");
            item.prepare_run_id = some("prepare-f5");
            item.merge_run_id = some("merge-f5");
        },
        // Its `prepare-merge` run failed.
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Merge, "prepare-merge failed");
            item.workflow_run_id = some("run-f6");
            item.prepare_run_id = some("prepare-f6");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Merged;
            item.workflow_run_id = some("run-g");
            item.merge_run_id = some("merge-g");
        },
        &|item: &mut QueueItem| {
            item.state = QueueState::Closed;
            item.workflow_run_id = some("run-h");
            item.already_fixed = Some(found.clone());
        },
        // Handed off to a person to merge its PR (#4076).
        &|item: &mut QueueItem| {
            item.state = QueueState::HandedOff;
            item.workflow_run_id = some("run-h2");
            item.pr_number = Some(12);
            item.handed_off = some("QA merges it");
        },
        // Failed before it had a run.
        &|item: &mut QueueItem| park(item, ParkedFrom::Run, "couldn't start"),
        // Its merge hold stays while it is parked.
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Run, "failed");
            item.workflow_run_id = some("run-i");
            item.hold = Some(hold.clone());
        },
        // A mark that ran out before the runner cleared it.
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Merge, "not merged");
            item.workflow_run_id = some("run-j");
            item.merge_run_id = some("merge-j");
            item.being_fixed = Some(BeingFixed {
                note: "on it".into(),
                since: "2026-01-01T00:00:00+00:00".into(),
                until: "2026-01-01T04:00:00+00:00".into(),
            });
        },
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Merge, "the review was a comment");
            item.merge_run_id = some("merge-k");
            item.sign_off = Some(SignOff::Needed);
        },
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Merge, &held_for);
            item.workflow_run_id = some("run-l");
        },
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Run, "already fixed");
            item.workflow_run_id = some("run-m");
            item.already_fixed = Some(found.clone());
        },
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Dependency, "waiting on matrix#1");
            item.parked_on = some(&other.id);
        },
        // The item it was behind left the queue.
        &|item: &mut QueueItem| {
            park(item, ParkedFrom::Dependency, "waiting on matrix#7");
            item.workflow_run_id = some("run-n");
            item.resume_from_step = some("verify");
        },
        &|item: &mut QueueItem| {
            item.workflow_run_id = some("run-o");
            item.merge_run_id = some("merge-o");
            item.after = after(RetryAction::MergeAgain);
            item.hold = Some(hold.clone());
        },
        &|item: &mut QueueItem| {
            item.workflow_run_id = some("run-p");
            item.resume_from_step = some("verify");
            item.after = after(RetryAction::Resume);
        },
        // A step from an earlier resume doesn't turn it into one.
        &|item: &mut QueueItem| {
            item.workflow_run_id = some("run-q");
            item.resume_from_step = some("verify");
            item.after = after(RetryAction::StartOver);
        },
    ];
    let mut n = 1;
    let mut rows = Vec::new();
    for state in states {
        for check in std::iter::once(None).chain(CheckState::ALL.map(Some)) {
            n += 1;
            let verdict = StoredVerdict {
                fingerprint: "f1".into(),
                verdict: if check == Some(CheckState::Held) {
                    Verdict::NotReady
                } else {
                    Verdict::Ready
                },
                // Answers with and without text.
                questions: (n % 2 == 0).then(|| format!("read the body of #{n}\nand more")),
                run_id: some("check-run"),
                checked_at: now.clone(),
            };
            let row = db.copied_row(&n.to_string(), |item| {
                state(item);
                item.check = check.map(|state| ItemCheck {
                    note: matches!(state, CheckState::Failed | CheckState::Held)
                        .then(|| "n".to_string()),
                    ..fx::check_of(state, &verdict)
                });
            });
            if check.is_some() {
                upsert_verdict(&db.conn, &row.ticket_id, &verdict).unwrap();
            }
            rows.push(row);
        }
    }
    for row in &rows {
        // `pending` or `ready` is the blockers' answer, not the item's.
        let back = db.back(row, row.state == QueueState::Pending);
        let mut want = fields(row);
        if queue::check::awaits_check(row) && row.state == QueueState::Ready {
            // Not a row the queue writes: an item isn't ready before its check passed.
            want.insert("state", QueueState::Pending.to_string());
        }
        assert_eq!(fields(&back), want, "{row:?}");
    }
}

#[test]
fn a_run_going_without_a_recorded_run_starts_its_phase_again() {
    let db = Db::with_matrix_repo();
    let in_state = |n: &str, state| db.copied_row(n, |item| item.state = state);
    let checking = db.copied_row("4", |item| {
        item.check = Some(fx::check(CheckState::Checking));
    });
    let cases = [
        (
            in_state("1", QueueState::Running),
            RUN_PHASE,
            QueueState::Ready,
        ),
        (
            in_state("2", QueueState::Gated),
            RUN_PHASE,
            QueueState::Ready,
        ),
        (
            in_state("3", QueueState::Merging),
            MERGE_PHASE,
            // A plan with the prepare phase (#4217): a merge starting again waits as prepared.
            QueueState::Prepared,
        ),
        (checking, CHECK_PHASE, QueueState::Pending),
    ];
    for (row, phase, state) in &cases {
        let item = db.copied(&row.id);
        assert_eq!(
            item.phase,
            PhaseState::in_phase(*phase, runkon_queue::PhaseStep::Waiting)
        );
        let back = db.back(row, false);
        assert_eq!(back.state, *state);
        if *phase == CHECK_PHASE {
            assert_eq!(back.check_state(), Some(CheckState::Due));
        }
    }
}

/// A retry of a paused run keeps its run and no step (#4561): runkon resumes it where it paused,
/// instead of starting the ticket over. A start over has no run, and starts fresh.
#[test]
fn a_ready_item_with_a_run_and_no_step_resumes_the_run_where_it_paused() {
    let db = Db::with_matrix_repo();
    let paused = db.copied_row("1", |item| {
        item.state = QueueState::Ready;
        item.workflow_run_id = some("run-x");
    });
    let fresh = db.copied_row("2", |item| item.state = QueueState::Ready);

    let PhaseState::InPhase { name, resume, .. } = db.copied(&paused.id).phase else {
        panic!("not in a phase");
    };
    assert_eq!(name.as_str(), RUN_PHASE);
    assert_eq!(
        resume,
        Some(runkon_queue::ResumeFrom {
            run_id: "run-x".into(),
            step: None,
        })
    );
    let back = db.back(&paused, false);
    assert_eq!(back.workflow_run_id.as_deref(), Some("run-x"));
    assert_eq!(back.resume_from_step, None);

    let phase = db.copied(&fresh.id).phase;
    assert!(
        matches!(
            phase,
            PhaseState::Pending | PhaseState::InPhase { resume: None, .. }
        ),
        "{phase:?}"
    );
}

#[test]
fn a_failed_row_becomes_a_failed_park() {
    let db = Db::with_matrix_repo();
    let with_reason = db.copied_row("1", |item| {
        item.state = QueueState::Failed;
        item.parked_reason = some("boom");
    });
    let without = db.copied_row("2", |item| item.state = QueueState::Failed);

    for (row, reason) in [(&with_reason, "boom"), (&without, "failed before the move")] {
        let back = db.back(row, false);
        assert_eq!(back.state, QueueState::Parked);
        assert_eq!(back.shown_state(), "failed");
        assert_eq!(back.parked_from, Some(ParkedFrom::Run));
        assert_eq!(back.parked_reason.as_deref(), Some(reason));
    }
}

// ---------------------------------------------------------------------------------------
// The ready check's answers
// ---------------------------------------------------------------------------------------

#[test]
fn every_ticket_check_reads_back_the_same() {
    let (db, fixture) = Db::with_fixture();
    let now = test_helpers::t0().to_rfc3339();
    let verdict = |verdict, questions: Option<&str>, run: Option<&str>| StoredVerdict {
        fingerprint: "ab".repeat(32),
        verdict,
        questions: questions.map(str::to_string),
        run_id: run.map(str::to_string),
        checked_at: now.clone(),
    };
    let repo = RepoManager::new(&db.conn, &Config::default())
        .get_by_slug("alpha")
        .unwrap();
    let syncer = TicketSyncer::new(&db.conn);
    let ticket = |n: &str| {
        syncer
            .upsert_tickets(&repo.id, &[make_ticket(n, n)])
            .unwrap();
        syncer.get_by_source_id(&repo.id, n).unwrap().id
    };
    // Tickets with no queue item, with and without text and run.
    let mut verdicts: Vec<(String, StoredVerdict)> = [
        (
            "201",
            verdict(
                Verdict::Ready,
                Some("Read the body.\nNo questions."),
                Some("r1"),
            ),
        ),
        ("202", verdict(Verdict::Ready, None, None)),
        (
            "203",
            verdict(Verdict::NotReady, Some("Which page?"), Some("r3")),
        ),
        ("204", verdict(Verdict::NotReady, None, None)),
    ]
    .map(|(n, v)| (ticket(n), v))
    .into();
    for (id, v) in &verdicts {
        upsert_verdict(&db.conn, id, v).unwrap();
    }
    // And the fixture's own.
    let id = fixture.item(fx::NOT_READY);
    let row = fixture.rows.iter().find(|row| row.id == id).unwrap();
    let check = row.check.clone().unwrap();
    verdicts.push((row.ticket_id.clone(), fx::verdict_of(&check)));

    let store = db.store();
    for (id, mut old) in verdicts {
        old.checked_at = micros(&old.checked_at);
        let result = store.remembered(&id, &CHECK_PHASE.into()).unwrap().unwrap();
        assert_eq!(from_remembered(&result).unwrap(), old);
    }
}

#[test]
fn a_held_item_is_parked_on_its_remembered_answer() {
    let (db, fixture) = Db::with_fixture();
    let item = db.copied(fixture.item(fx::NOT_READY));
    let PhaseState::InPhase { name, memo, .. } = &item.phase else {
        panic!("in phase");
    };
    let answer = db
        .store()
        .remembered(&item.payload.ticket_id, name)
        .unwrap()
        .unwrap();
    // So that runkon's runner checks the ticket again when its fingerprint changes.
    assert!(memo.parked);
    assert_eq!(
        memo.fingerprint.as_deref(),
        Some(answer.fingerprint.as_str())
    );
}

// ---------------------------------------------------------------------------------------
// A database of an earlier release on runkon
// ---------------------------------------------------------------------------------------

/// Opening it brings runkon's own tables up to date and changes nothing that is in them.
#[test]
fn a_database_of_0_35_opens_with_its_queue_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let made = database_of_0_35(&path);
    let versions = |conn: &Connection| {
        ["queue", "pool"].map(|store| {
            let sql = format!("SELECT MAX(version) FROM runkon_{store}_schema_versions");
            conn.query_row(&sql, [], |r| r.get::<_, i64>(0)).unwrap()
        })
    };
    assert_eq!(versions(&made), [7, 2]);
    let kept = [
        "runkon_queue_items",
        "runkon_queue_parks",
        "runkon_queue_results",
    ];
    let before = kept.map(|table| dump(&made, table));
    drop(made);

    let conn = crate::db::open_database(&path).unwrap();

    assert_eq!(
        versions(&conn),
        [
            runkon_queue::QUEUE_SCHEMA_VERSION,
            runkon_pool::POOL_SCHEMA_VERSION
        ]
    );
    assert_eq!(kept.map(|table| dump(&conn, table)), before);

    let items = queue::list_items(&conn).unwrap();
    let shown: Vec<_> = items
        .iter()
        .map(|i| (i.label(), i.state, i.check_state()))
        .collect();
    let due = Some(CheckState::Due);
    assert_eq!(
        shown,
        [
            ("alpha#5".to_string(), QueueState::Pending, due),
            ("alpha#1".to_string(), QueueState::Parked, None),
            ("alpha#2".to_string(), QueueState::Pending, due),
            (
                "alpha#3".to_string(),
                QueueState::Parked,
                Some(CheckState::Held)
            ),
            ("alpha#4".to_string(), QueueState::Pending, due),
        ]
    );
    assert!(items
        .iter()
        .all(|i| i.base_branch == "main" && i.workflow == "ticket-to-pr"));
    assert_eq!(items[1].parked_from, Some(ParkedFrom::Run));
    let reason = items[1].parked_reason.as_deref().unwrap();
    assert!(reason.starts_with("couldn't start: admission check"));
    assert_eq!(
        items[3].parked_reason.as_deref(),
        Some("not ready: Which repos does this cover?")
    );
    let check = items[3].check.as_ref().unwrap();
    assert_eq!(check.verdict, Some(Verdict::NotReady));
    assert_eq!(
        check.questions.as_deref(),
        Some("Which repos does this cover?\nIs a migration allowed?")
    );
    let check = items[4].check.as_ref().unwrap();
    assert_eq!(check.verdict, Some(Verdict::Ready));
    assert_eq!(check.questions.as_deref(), Some("looked at the ticket"));

    use runkon_pool::PoolStore as _;
    let pools = queue::store::Stores::on(&conn).unwrap().pools().unwrap();
    let sizes = pools.sizes(test_helpers::t0()).unwrap();
    let sizes: Vec<_> = sizes
        .iter()
        .map(|s| {
            let live = s.size.live();
            let (live, until) = (live.map(|l| l.places), live.and_then(|l| l.until));
            (s.key.as_str(), s.size.default(), live, until)
        })
        .collect();
    assert_eq!(
        sizes,
        [
            ("agent", Some(1), Some(3), None),
            ("check", Some(1), None, None),
            ("merge:*", Some(1), None, None),
            ("merge:alpha/main", None, Some(0), None),
            ("simulator", Some(1), Some(2), None),
        ]
    );

    // And its failed item can be retried.
    let request = queue::RetryRequest::StartOver;
    queue::retry_item(
        &conn,
        "alpha#1",
        &request,
        &queue::GhIssueCloser,
        crate::queue::Actor::Person,
    )
    .unwrap();
    let retried = queue::get_item(&conn, &items[1].id).unwrap();
    assert_eq!(retried.state, QueueState::Pending);
    assert_eq!(retried.parked_reason, None);
}

/// The tables of a database of 0.36 whose rows must come through an upgrade as they were.
const KEPT_OF_0_36: [&str; 9] = [
    "runkon_queue_items",
    "runkon_queue_parks",
    "runkon_queue_results",
    "runkon_queue_after",
    "runkon_pool_specs",
    "tickets",
    "agent_runs",
    "workflow_runs",
    "workflow_run_steps",
];

/// Opening it migrates conductor's tables (to 110) and runkon's queue and pool tables, and changes no
/// row: the queue, the pools, the ticket checks and the runs read as 0.36.0 showed them.
#[test]
fn a_database_of_0_36_opens_with_its_queue_pools_and_runs_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let made = database_of_0_36(&path);
    let before = KEPT_OF_0_36.map(|table| dump(&made, table));
    let step_columns = before[8][0].len();
    let run_columns = before[7][0].len();
    drop(made);

    let conn = crate::db::open_database(&path).unwrap();

    let versions = ["queue", "pool"].map(|store| {
        let sql = format!("SELECT MAX(version) FROM runkon_{store}_schema_versions");
        conn.query_row(&sql, [], |r| r.get::<_, i64>(0)).unwrap()
    });
    assert_eq!(
        versions,
        [
            runkon_queue::QUEUE_SCHEMA_VERSION,
            runkon_pool::POOL_SCHEMA_VERSION
        ]
    );
    let mut after = KEPT_OF_0_36.map(|table| dump(&conn, table));
    // Migration 108 adds four step columns at the end and runkon-flow's schemas 11 to 13
    // one each (`failure_cause`, `script_wait`, `progress_at`), NULL on every row of 0.36.
    for row in &mut after[8] {
        let added = row.split_off(step_columns);
        assert_eq!(added, vec![Value::Null; 7]);
    }
    // Migration 115 adds three run columns at the end, NULL on every row of 0.36.
    for row in &mut after[7] {
        let added = row.split_off(run_columns);
        assert_eq!(added, vec![Value::Null; 3]);
    }
    // Migration 125 adds `filed_at`, `closed_at` and `closed_as` to tickets, NULL on every row of 0.36.
    let ticket_columns = before[5][0].len();
    for row in &mut after[5] {
        let added = row.split_off(ticket_columns);
        assert_eq!(added, vec![Value::Null; 3]);
    }
    // The pool tables of runkon's schema gained `unlimited` and `external`, 0 on every row of 0.36.
    let spec_columns = before[4][0].len();
    for row in &mut after[4] {
        let added = row.split_off(spec_columns);
        assert_eq!(added, vec![Value::Integer(0); 2]);
    }
    for ((table, before), after) in KEPT_OF_0_36.iter().zip(&before).zip(&after) {
        assert_eq!(after, before, "{table}");
    }

    // The queue as `conductor queue status --all --json` of 0.36.0 showed it.
    let items = queue::list_items(&conn).unwrap();
    let shown: Vec<_> = items
        .iter()
        .map(|i| (i.label(), i.state, i.parked_from, i.check_state()))
        .collect();
    let due = Some(CheckState::Due);
    assert_eq!(
        shown,
        [
            ("alpha#5".to_string(), QueueState::Ready, None, None),
            (
                "alpha#1".to_string(),
                QueueState::Parked,
                Some(ParkedFrom::Run),
                None
            ),
            ("alpha#2".to_string(), QueueState::Pending, None, due),
            (
                "alpha#3".to_string(),
                QueueState::Parked,
                Some(ParkedFrom::Run),
                due
            ),
            ("alpha#4".to_string(), QueueState::Pending, None, due),
        ]
    );
    let reason = items[1].parked_reason.as_deref().unwrap();
    assert!(reason.starts_with("couldn't start: admission check"));
    let fixing = items[1].being_fixed.as_ref().unwrap();
    assert_eq!(fixing.note, "looking at it");
    assert_eq!(
        items[3].parked_reason.as_deref(),
        Some("Which repos does this cover?\nIs a migration allowed?")
    );
    let check = items[3].check.as_ref().unwrap();
    assert_eq!(check.verdict, Some(Verdict::NotReady));
    let check = items[4].check.as_ref().unwrap();
    assert_eq!(check.verdict, Some(Verdict::Ready));
    assert_eq!(check.questions.as_deref(), Some("looked at the ticket"));
    let hold = items[4].hold.as_ref().unwrap();
    assert_eq!(hold.item_id, items[2].id);

    use runkon_pool::PoolStore as _;
    let pools = queue::store::Stores::on(&conn).unwrap().pools().unwrap();
    let sizes = pools.sizes(test_helpers::t0()).unwrap();
    let sizes: Vec<_> = sizes
        .iter()
        .map(|s| {
            let live = s.size.live();
            let (live, until) = (live.map(|l| l.places), live.and_then(|l| l.until));
            (s.key.as_str(), s.size.default(), live, until)
        })
        .collect();
    assert_eq!(
        sizes,
        [
            ("agent", Some(1), Some(3), None),
            ("check", Some(1), None, None),
            ("merge:*", Some(1), None, None),
        ]
    );

    // The runs read through conductor's own queries, and their steps through runkon's columns.
    let gate = crate::workflow::get_workflow_run(&conn, "01MAB5Z8WQQEBH3D2A29SDHQRF")
        .unwrap()
        .unwrap();
    assert_eq!(gate.run.status, crate::workflow::WorkflowRunStatus::Waiting);
    let steps = crate::workflow::get_workflow_steps(&conn, &gate.run.id).unwrap();
    let names: Vec<_> = steps.iter().map(|s| s.step_name.as_str()).collect();
    assert_eq!(names, ["before", "human_approval"]);
    assert!(steps
        .iter()
        .all(|s| s.progress.is_none() && s.script_file.is_none()));
}

// ---------------------------------------------------------------------------------------
// Phases and pools
// ---------------------------------------------------------------------------------------

#[test]
fn only_an_item_whose_check_counts_has_the_check_phase() {
    for (check, checked) in [
        (None, false),
        (Some(CheckState::Due), true),
        (Some(CheckState::Checking), true),
        (Some(CheckState::Passed), true),
        (Some(CheckState::Held), true),
        (Some(CheckState::Failed), false),
        (Some(CheckState::Skipped), false),
        // So no retry sends it back to its remembered `not_ready`.
        (Some(CheckState::Overridden), false),
    ] {
        let plan = plan(check);
        phases().check_plan(&plan).unwrap();
        assert_eq!(plan.contains(&CHECK_PHASE.into()), checked, "{check:?}");
    }
}

#[test]
fn each_repo_and_base_merges_in_a_pool_of_its_own() {
    let (db, fixture) = Db::with_fixture();
    let pool = |label: &str| {
        let item = db.copied(fixture.item(label));
        item_merge_pool(&db.conn, &item.payload).unwrap()
    };
    assert_eq!(pool(fx::READY).as_str(), "merge:alpha/main");
    assert_eq!(
        pool(fx::READY_HELD_BY_USAGE).as_str(),
        "merge:alpha/release/9.9"
    );
    assert_eq!(pool(fx::BETA_FAILED), merge_pool("beta", "main"));

    let specs = pool_specs(&QueueConfig {
        max_concurrent: 0,
        ..Default::default()
    });
    let sizes = |key: &runkon_queue::PoolKey| -> Vec<u32> {
        specs
            .iter()
            .filter(|s| s.key.covers(key))
            // An unlimited spec, as its JSON says, has 0.
            .map(|s| s.size.places().unwrap_or(0))
            .collect()
    };
    assert_eq!(sizes(&pool(fx::READY)), [1]);
    for phase in phases().as_slice() {
        // The merge phase's own pool has no size: the host always gives the item's.
        let want: &[u32] = if phase.name.as_str() == MERGE_PHASE {
            &[]
        } else {
            &[1]
        };
        assert_eq!(sizes(&phase.pool), want, "{}", phase.name);
    }
}

/// An item stored without the `prepare` phase (before it, or in a repo without `merge-prepared`)
/// waits to merge as `approved`, and a command's edit doesn't put the phase back (#4217).
#[test]
fn a_base_conflict_round_trips_as_runkons_mark() {
    let db = Db::with_matrix_repo();
    let since = "2026-12-20T10:00:00+00:00";
    let row = db.copied_row("1", |item| {
        item.state = QueueState::Approved;
        item.workflow_run_id = some("run-a");
        item.base_conflict = Some(ItemBaseConflict {
            files: vec!["a.rs".into(), "b.rs".into()],
            since: since.into(),
        });
    });
    let mark = db
        .copied(&row.id)
        .base_conflict
        .expect("the mark is stored");
    assert_eq!(mark.files, vec!["a.rs".to_string(), "b.rs".to_string()]);
    assert_eq!(mark.since.to_rfc3339(), micros(since));
    assert_eq!(fields(&db.back(&row, false)), fields(&row));
}

#[test]
fn an_item_without_the_prepare_phase_waits_to_merge_as_approved() {
    let db = Db::with_matrix_repo();
    let row = db.copied_row("1", |item| {
        item.state = QueueState::Approved;
        item.workflow_run_id = some("run-a");
    });
    let mut item = db.copied(&row.id);
    assert!(has_prepare(&item));
    assert_eq!(phase_of(&item), Some(PREPARE_PHASE));
    drop_prepare(&mut item);
    assert!(!has_prepare(&item));
    assert_eq!(phase_of(&item), Some(MERGE_PHASE));
    db.store_again(&item);

    assert_eq!(fields(&db.back(&row, false)), fields(&row));

    // A sign-off given by a person keeps it in the plan it has.
    queue::store::Stores::on(&db.conn)
        .unwrap()
        .update_view(&db.conn, &row.id, test_helpers::t0(), |view| {
            view.sign_off = Some(SignOff::Given);
            Ok(())
        })
        .unwrap();
    let item = db.copied(&row.id);
    assert!(!has_prepare(&item));
    assert_eq!(phase_of(&item), Some(MERGE_PHASE));
}

/// An item that a runner before 0.45.0 parked for a moment to send its PR back to `prepare-merge`,
/// and stopped before it moved it on, is `approved` after the upgrade: it waits to prepare again
/// with no run, no park and no sign-off (#4217), and keeps why (#4351).
#[test]
fn a_sent_back_item_waits_to_prepare_again() {
    const SENT_BACK: &str =
        "merge-prepared sent it back to prepare-merge: conflict (files: src/a.rs)";
    let db = Db::with_matrix_repo();
    let row = db.copied_row("1", |item| {
        item.state = QueueState::Merging;
        item.workflow_run_id = some("run-a");
        item.prepare_run_id = some("prepare-a");
        item.merge_run_id = some("merge-a");
        item.sign_off = Some(SignOff::Given);
    });
    let mut item = db.copied(&row.id);
    assert!(
        !upgrade_sent_back_park(&mut item),
        "only a sent-back item moves"
    );
    item.park = Some(runkon_queue::Park {
        reason: runkon_queue::ParkReason::NeedsPerson {
            phase: Some(MERGE_PHASE.into()),
            run_id: Some("merge-a".into()),
            kind: "prepare_again".into(),
            message: SENT_BACK.into(),
        },
        options: vec![runkon_queue::RetryOption::RunPhaseAgain],
        since: item.updated_at,
        being_fixed: None,
    });
    // As the older conductor stored it, and this one reads it.
    db.store_again(&item);
    let mut item = db.copied(&row.id);
    assert!(upgrade_sent_back_park(&mut item));
    assert!(!upgrade_sent_back_park(&mut item), "it moves once");
    assert_eq!(item.send_backs[0].reason.kind, "conflict");
    assert_eq!(phase_of(&item), Some(PREPARE_PHASE));
    assert!(item.payload.base_to_prepare);
    db.store_again(&item);

    let back = db.back(&row, false);
    assert_eq!(back.state, QueueState::Approved);
    assert_eq!(back.workflow_run_id.as_deref(), Some("run-a"));
    assert_eq!(back.prepare_run_id, None);
    assert_eq!(back.merge_run_id, None);
    assert_eq!(back.sign_off, None);
    assert_eq!(back.parked_reason, None);
    let [record] = back.send_backs.as_slice() else {
        panic!("{:?}", back.send_backs);
    };
    assert_eq!(record.from, "merge");
    assert_eq!(record.to, "prepare");
    assert_eq!(record.run_id.as_deref(), Some("merge-a"));
    assert_eq!(record.kind, "conflict");
    assert_eq!(record.text, SENT_BACK);
}

#[test]
fn a_payload_leaves_out_what_is_not_set() {
    let db = Db::with_matrix_repo();
    let row = db.copied_row("1", |_| {});
    assert_eq!(
        db.stored(&row.id).payload,
        serde_json::json!({
            "repo_id": row.repo_id,
            "ticket_id": row.ticket_id,
            "base_branch": "main",
            "workflow": "ticket-to-pr",
        })
    );
    assert_eq!(test_helpers::count_rows(&db.conn, "runkon_queue_items"), 1);
}

#[test]
fn after_release_waits_only_while_unshipped_and_unfinished() {
    use super::item::AfterRelease;
    let mut wait = AfterRelease {
        version: "0.30.0".into(),
        shipped: false,
        open_at_ship: Vec::new(),
        shipped_at: None,
    };
    assert!(wait.waiting(false));
    assert!(!wait.waiting(true), "a finished item no longer waits");
    wait.shipped = true;
    assert!(!wait.waiting(false), "a shipped release is no wait");
}

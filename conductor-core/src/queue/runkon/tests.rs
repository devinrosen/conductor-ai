//! The mapping and the copy, on the fixture database of the queue's golden tests (#4017) and on
//! rows it doesn't have.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SubsecRound, Utc};
use runkon_queue::{
    after_status, wait_for, Blocker, ItemRef, PersonRequest, PhaseState, QueueStore,
    SchemaStore as _, SqliteQueueStore, StoredItem, Wait, WaitFacts,
};
use rusqlite::types::Value;
use rusqlite::{Connection, ToSql};

use super::copy::new_item;
use super::item::{AGENT_POOL, CHECK_PHASE, MERGE_PHASE, RUN_PHASE, TICKET_BLOCKERS};
use super::mapping::{retry_actions, to_runkon, RunkonItem};
use super::*;
use crate::config::{Config, QueueConfig};
use crate::error::ConductorError;
use crate::queue::check::StoredVerdict;
use crate::queue::readiness::{evaluate, item_facts, GateLookup, StoredLookup};
use crate::queue::store::after_label;
use crate::queue::{
    self, old_tables, AlreadyFixed, BeingFixed, CheckState, ItemCheck, ItemHold, ParkedFrom,
    QueueItem, QueuePause, QueueState, RetryAfter, Verdict,
};
use crate::repo::RepoManager;
use crate::test_helpers::{
    self, create_test_conn, insert_test_repo, make_ticket, old_queue, open_test_db_file,
    queue_fixture as fx,
};
use crate::tickets::TicketSyncer;

/// A database file that 0.34 last used, and the connection the test writes it with.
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
        old_queue::not_copied_yet(&conn);
        Db {
            _dir: dir,
            path,
            conn,
        }
    }

    fn with_fixture() -> (Self, fx::QueueFixture) {
        let db = Db::new();
        let fixture = fx::seed_old(&db.conn);
        // The answered run, as an engine of this version leaves it while its pool is full.
        let answered = db.old(fixture.item(fx::ANSWERED));
        let run = answered.workflow_run_id.unwrap();
        let pool = runkon_queue::PoolKey::new(AGENT_POOL);
        queue::suspend_for_place(&db.conn, &run, &pool, "implement");
        (db, fixture)
    }

    /// Every item as 0.34 stored it, in queue order.
    fn rows(&self) -> Vec<QueueItem> {
        old_tables::list_items(&self.conn).unwrap()
    }

    /// The item `id` as 0.34 stored it.
    fn old(&self, id: &str) -> QueueItem {
        let mut rows = self.rows().into_iter();
        rows.find(|row| row.id == id).unwrap()
    }

    fn copy(&self) -> QueueCopyReport {
        migrate_queue_to_runkon(&self.conn).unwrap()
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

    /// The copied item of `row`, mapped back with what a host reads outside runkon's store.
    fn back(&self, row: &QueueItem, blocked: bool) -> QueueItem {
        let item = self.copied(&row.id);
        let facts = item_facts(&self.conn, row, GateLookup::Strict, Utc::now()).unwrap();
        let answer = self
            .store()
            .remembered(&row.ticket_id, &CHECK_PHASE.into())
            .unwrap()
            .map(|r| from_remembered(&r).unwrap());
        let facts = RowFacts {
            names: TicketNames::read(&self.conn, &item.payload).unwrap(),
            blocked,
            waiting_for_slot: facts.waiting_for_slot.is_some(),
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

    /// Queue ticket `n` of `repo` and set `columns` on its row.
    fn row(&self, n: &str, columns: &[(&str, &dyn ToSql)]) -> QueueItem {
        let repo = RepoManager::new(&self.conn, &Config::default())
            .get_by_slug("matrix")
            .unwrap();
        let syncer = TicketSyncer::new(&self.conn);
        syncer
            .upsert_tickets(&repo.id, &[make_ticket(n, &format!("ticket {n}"))])
            .unwrap();
        let ticket = syncer.get_by_source_id(&repo.id, n).unwrap();
        let id = old_queue::insert(&self.conn, &repo.id, &ticket.id, "main", columns);
        self.old(&id)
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
        ("sign_off", format!("{sign_off:?}")),
        ("parked_from", format!("{parked_from:?}")),
        ("parked_on", format!("{parked_on:?}")),
        ("resume_from_step", format!("{resume_from_step:?}")),
        ("already_fixed", format!("{already_fixed:?}")),
        ("hold_ended", format!("{hold_ended:?}")),
    ]);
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

fn dump_old_tables(conn: &Connection) -> Vec<Vec<Vec<Value>>> {
    ["queue_items", "queue_runner", "ticket_checks"]
        .map(|t| dump(conn, t))
        .into()
}

/// Every table of runkon-queue and runkon-pool, by name.
fn runkon_tables(conn: &Connection) -> BTreeMap<String, Vec<Vec<Value>>> {
    let names: Vec<String> = crate::db::query_collect(
        conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' \
         AND (name LIKE 'runkon_queue_%' OR name LIKE 'runkon_pool_%')",
        [],
        |r| r.get(0),
    )
    .unwrap();
    assert!(names.iter().any(|n| n == "runkon_queue_items"));
    assert!(names.iter().any(|n| n.starts_with("runkon_pool_")));
    names
        .into_iter()
        .map(|name| {
            let rows = dump(conn, &name);
            (name, rows)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------------------

#[test]
fn every_fixture_item_round_trips_with_every_field() {
    let (db, _) = Db::with_fixture();
    let rows = db.rows();
    let report = db.copy();
    assert_eq!(report.items_copied, rows.len());
    assert_eq!(report.items_restarted, 0);
    assert_eq!(report.cancelled_left, 0);
    for row in &rows {
        let back = db.back(row, db.blocked(row));
        assert_eq!(fields(&back), fields(row), "{}", row.label());
    }
}

#[test]
fn the_copy_keeps_the_queue_order() {
    let (db, _) = Db::with_fixture();
    db.copy();
    let copied: Vec<String> = db
        .store()
        .list()
        .unwrap()
        .iter()
        .map(|i| i.id.to_string())
        .collect();
    let rows: Vec<String> = db.rows().into_iter().map(|i| i.id).collect();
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
    db.copy();
    let entries = queue::snapshot(&db.conn, &Config::default()).unwrap();
    assert_eq!(entries.len(), expected.len());
    let store = db.store();
    let now = Utc::now();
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
            entry.needs_person(),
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
    db.copy();
    for label in [fx::GATED, fx::MERGE_GATED] {
        let row = queue::get_item(&db.conn, fixture.item(label)).unwrap();
        let open = item_facts(&db.conn, &row, GateLookup::Strict, Utc::now())
            .unwrap()
            .waiting_gate
            .unwrap();
        let item = db.copied(&row.id);
        match wait_for(&item, &WaitFacts::default(), Utc::now()) {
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

#[test]
fn every_state_and_check_state_round_trips() {
    let db = Db::with_matrix_repo();
    let other = db.row("1", &[]);
    let now = Utc::now().to_rfc3339();
    let passed_mark = "2026-01-01T04:00:00+00:00";
    let found = r#"{"run_id":"run-x","base":"main"}"#;
    let held_for = format!("{}QA merges it", queue::MERGE_HOLD_PREFIX);
    let states: &[&[(&str, &dyn ToSql)]] = &[
        &[("state", &"pending")],
        &[("state", &"ready")],
        // A retry that resumes the run.
        &[
            ("state", &"ready"),
            ("workflow_run_id", &"run-a"),
            ("resume_from_step", &"verify"),
        ],
        // A step without a run to resume.
        &[("state", &"ready"), ("resume_from_step", &"verify")],
        &[("state", &"running"), ("workflow_run_id", &"run-b")],
        // Resuming: the step stays until the run goes on.
        &[
            ("state", &"running"),
            ("workflow_run_id", &"run-c"),
            ("resume_from_step", &"verify"),
            ("merge_run_id", &"old-merge"),
        ],
        // At a gate no person answers.
        &[("state", &"gated"), ("workflow_run_id", &"run-d")],
        // Approved by a person after an earlier merge run asked for the sign-off.
        &[
            ("state", &"approved"),
            ("workflow_run_id", &"run-e"),
            ("merge_run_id", &"merge-e"),
            ("sign_off", &"given"),
            ("hold_ended", &"matrix#9 failed"),
        ],
        &[
            ("state", &"merging"),
            ("workflow_run_id", &"run-f"),
            ("merge_run_id", &"merge-f"),
        ],
        &[
            ("state", &"merged"),
            ("workflow_run_id", &"run-g"),
            ("merge_run_id", &"merge-g"),
        ],
        &[
            ("state", &"closed"),
            ("workflow_run_id", &"run-h"),
            ("already_fixed", &found),
        ],
        // Failed before it had a run.
        &[
            ("state", &"parked"),
            ("parked_from", &"run"),
            ("parked_reason", &"couldn't start"),
        ],
        // Its merge hold stays while it is parked.
        &[
            ("state", &"parked"),
            ("parked_from", &"run"),
            ("parked_reason", &"failed"),
            ("workflow_run_id", &"run-i"),
            ("hold_item_id", &other.id),
            ("hold_ticket_id", &other.ticket_id),
        ],
        // A mark that ran out before the runner cleared it.
        &[
            ("state", &"parked"),
            ("parked_from", &"merge"),
            ("parked_reason", &"not merged"),
            ("workflow_run_id", &"run-j"),
            ("merge_run_id", &"merge-j"),
            ("fixing_note", &"on it"),
            ("fixing_since", &"2026-01-01T00:00:00+00:00"),
            ("fixing_until", &passed_mark),
        ],
        &[
            ("state", &"parked"),
            ("parked_from", &"merge"),
            ("parked_reason", &"the review was a comment"),
            ("merge_run_id", &"merge-k"),
            ("sign_off", &"needed"),
        ],
        &[
            ("state", &"parked"),
            ("parked_from", &"merge"),
            ("parked_reason", &held_for),
            ("workflow_run_id", &"run-l"),
        ],
        &[
            ("state", &"parked"),
            ("parked_from", &"run"),
            ("parked_reason", &"already fixed"),
            ("workflow_run_id", &"run-m"),
            ("already_fixed", &found),
        ],
        &[
            ("state", &"parked"),
            ("parked_from", &"dependency"),
            ("parked_reason", &"waiting on matrix#1"),
            ("parked_on", &other.id),
        ],
        // The item it was behind left the queue.
        &[
            ("state", &"parked"),
            ("parked_from", &"dependency"),
            ("parked_reason", &"waiting on matrix#7"),
            ("workflow_run_id", &"run-n"),
            ("resume_from_step", &"verify"),
        ],
        &[
            ("state", &"pending"),
            ("workflow_run_id", &"run-o"),
            ("merge_run_id", &"merge-o"),
            ("after_item_id", &other.id),
            ("after_ticket_id", &other.ticket_id),
            ("after_action", &"merge_again"),
            ("hold_item_id", &other.id),
            ("hold_ticket_id", &other.ticket_id),
        ],
        &[
            ("state", &"pending"),
            ("workflow_run_id", &"run-p"),
            ("resume_from_step", &"verify"),
            ("after_item_id", &other.id),
            ("after_ticket_id", &other.ticket_id),
            ("after_action", &"resume"),
        ],
        // A step from an earlier resume doesn't turn it into one.
        &[
            ("state", &"pending"),
            ("workflow_run_id", &"run-q"),
            ("resume_from_step", &"verify"),
            ("after_item_id", &other.id),
            ("after_ticket_id", &other.ticket_id),
            ("after_action", &"start_over"),
        ],
    ];
    let mut n = 1;
    let mut rows = Vec::new();
    for columns in states {
        for check in std::iter::once(None).chain(CheckState::ALL.map(Some)) {
            n += 1;
            let mut columns = columns.to_vec();
            let note = matches!(check, Some(CheckState::Failed | CheckState::Held)).then_some("n");
            if check.is_some() {
                columns.push(("check_state", &check));
                columns.push(("check_run_id", &"check-run"));
                columns.push(("check_fingerprint", &"f1"));
                columns.push(("check_note", &note));
            }
            let row = db.row(&n.to_string(), &columns);
            // Answers with and without text.
            let questions = (n % 2 == 0).then(|| format!("read the body of #{n}\nand more"));
            if check.is_some() {
                let verdict = StoredVerdict {
                    fingerprint: "f1".into(),
                    verdict: if check == Some(CheckState::Held) {
                        Verdict::NotReady
                    } else {
                        Verdict::Ready
                    },
                    questions,
                    run_id: Some("check-run".into()),
                    checked_at: now.clone(),
                };
                old_queue::store_verdict(&db.conn, &row.ticket_id, &verdict);
            }
            rows.push(db.old(&row.id));
        }
    }
    let report = db.copy();
    assert_eq!(report.items_copied, rows.len() + 1);
    assert_eq!(report.items_restarted, 0);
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

/// The columns to set on a row, the phase it restarts and the state it reads back as.
type RestartCase<'a> = (&'a [(&'a str, &'a dyn ToSql)], &'a str, QueueState);

#[test]
fn a_run_going_without_a_recorded_run_starts_its_phase_again() {
    let db = Db::with_matrix_repo();
    let cases: [RestartCase; 4] = [
        (&[("state", &"running")], RUN_PHASE, QueueState::Ready),
        (&[("state", &"gated")], RUN_PHASE, QueueState::Ready),
        (&[("state", &"merging")], MERGE_PHASE, QueueState::Approved),
        (
            &[("check_state", &"checking")],
            CHECK_PHASE,
            QueueState::Pending,
        ),
    ];
    let rows: Vec<QueueItem> = (1..)
        .zip(&cases)
        .map(|(n, (columns, ..))| db.row(&n.to_string(), columns))
        .collect();
    assert_eq!(db.copy().items_restarted, cases.len());
    for (row, (_, phase, state)) in rows.iter().zip(cases) {
        let item = db.copied(&row.id);
        assert_eq!(
            item.phase,
            PhaseState::in_phase(phase, runkon_queue::PhaseStep::Waiting)
        );
        let back = db.back(row, false);
        assert_eq!(back.state, state);
        if phase == CHECK_PHASE {
            assert_eq!(back.check_state(), Some(CheckState::Due));
        }
    }
}

#[test]
fn a_failed_row_becomes_a_failed_park_and_a_cancelled_one_stays_behind() {
    let db = Db::with_matrix_repo();
    let with_reason = db.row("1", &[("state", &"failed"), ("parked_reason", &"boom")]);
    let without = db.row("2", &[("state", &"failed")]);
    let cancelled = db.row("3", &[("state", &"cancelled")]);

    let report = db.copy();
    assert_eq!((report.items_copied, report.cancelled_left), (2, 1));
    assert!(db
        .store()
        .get(&cancelled.id.parse().unwrap())
        .unwrap()
        .is_none());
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
    let (db, _) = Db::with_fixture();
    let now = Utc::now().to_rfc3339();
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
    for (n, v) in [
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
    ] {
        old_queue::store_verdict(&db.conn, &ticket(n), &v);
    }

    let verdicts = old_tables::list_verdicts(&db.conn).unwrap();
    assert_eq!(verdicts.len(), 5);
    assert_eq!(db.copy().answers_copied, verdicts.len());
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
    db.copy();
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
// Running the copy
// ---------------------------------------------------------------------------------------

#[test]
fn a_second_run_changes_nothing_and_the_old_tables_stay() {
    let (db, _) = Db::with_fixture();
    let before = dump_old_tables(&db.conn);
    let first = db.copy();
    assert!(!first.already_ran);
    let copied = runkon_tables(&db.conn);

    assert_eq!(
        db.copy(),
        QueueCopyReport {
            already_ran: true,
            ..Default::default()
        }
    );
    assert_eq!(runkon_tables(&db.conn), copied);
    assert_eq!(dump_old_tables(&db.conn), before);
}

#[test]
fn a_copy_that_stopped_before_its_marker_finishes() {
    let (db, _) = Db::with_fixture();
    let first = db.copy();
    let copied = runkon_tables(&db.conn);
    old_queue::not_copied_yet(&db.conn);

    let second = db.copy();
    assert_eq!(
        second,
        QueueCopyReport {
            items_already_there: first.items_copied,
            answers_already_there: first.answers_copied,
            ..Default::default()
        }
    );
    assert_eq!(runkon_tables(&db.conn), copied);
    assert!(db.copy().already_ran);
}

#[test]
fn a_copy_that_stopped_between_an_items_two_writes_finishes_it() {
    let (db, fixture) = Db::with_fixture();
    let row = db.old(fixture.item(fx::FAILED));
    let facts = item_facts(&db.conn, &row, GateLookup::Strict, Utc::now()).unwrap();
    let mapped = to_runkon(&row, &facts).unwrap().item;
    let store = db.store();
    store.migrate().unwrap();
    store
        .enqueue(new_item(&mapped).unwrap(), mapped.created_at)
        .unwrap();
    assert_eq!(db.copied(&row.id).phase, PhaseState::Pending);

    let report = db.copy();
    assert_eq!(report.items_copied, db.rows().len());
    assert_eq!(report.items_already_there, 0);
    assert_eq!(
        fields(&db.back(&row, false)),
        fields(&row),
        "the half-copied item"
    );
}

#[test]
fn a_copy_inside_a_transaction_is_refused() {
    let (db, _) = Db::with_fixture();
    let tx = db.conn.unchecked_transaction().unwrap();
    let err = migrate_queue_to_runkon(&tx).unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    drop(tx);
    assert!(!db.copy().already_ran);
}

/// The copy works on the caller's connection, so it needs no file.
#[test]
fn an_in_memory_queue_is_copied() {
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "matrix", "/nonexistent/matrix");
    let syncer = TicketSyncer::new(&conn);
    syncer
        .upsert_tickets("r1", &[make_ticket("1", "One")])
        .unwrap();
    let ticket = syncer.get_by_source_id("r1", "1").unwrap();
    let id = old_queue::insert(&conn, "r1", &ticket.id, "main", &[("state", &"approved")]);

    assert_eq!(old_queue::copy(&conn).items_copied, 1);
    let items = queue::list_items(&conn).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        (items[0].id.as_str(), items[0].state),
        (id.as_str(), QueueState::Approved)
    );
}

/// After the copy the old rows are only a record: an item that left the queue stays out of it,
/// and one that was added stays in.
#[test]
fn opening_the_database_again_copies_nothing_again() {
    let db = Db::with_matrix_repo();
    let removed = db.row("1", &[]);
    let kept = db.row("2", &[]);
    db.copy();
    queue::remove_item(&db.conn, &removed.id).unwrap();

    let conn = crate::db::open_database(&db.path).unwrap();
    let ids: Vec<String> = queue::list_items(&conn)
        .unwrap()
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(ids, [kept.id]);
    assert_eq!(db.rows().len(), 2);
}

fn old_pause(until: Option<&str>, let_merges_finish: bool) -> QueuePause {
    QueuePause {
        reason: Some("release day".into()),
        since: "2026-12-18T10:00:00+00:00".into(),
        until: until.map(str::to_string),
        let_merges_finish,
    }
}

#[test]
fn a_pause_in_force_is_carried_over() {
    let no_reason = QueuePause {
        reason: None,
        ..old_pause(None, false)
    };
    for pause in [
        old_pause(None, false),
        old_pause(Some("2099-01-01T00:00:00+00:00"), true),
        no_reason,
    ] {
        let db = Db::new();
        old_queue::set_pause(&db.conn, &pause);
        assert!(db.copy().pause_copied);
        assert_eq!(queue::read_pause(&db.conn).unwrap(), Some(pause));
    }
}

#[test]
fn a_pause_that_ended_is_not_carried_over() {
    let db = Db::new();
    old_queue::set_pause(
        &db.conn,
        &old_pause(Some("2026-12-18T12:00:00+00:00"), false),
    );
    assert!(!db.copy().pause_copied);
    assert_eq!(queue::read_pause(&db.conn).unwrap(), None);
}

/// `queue resume` ends a pause that came from the old queue for good.
#[test]
fn a_pause_resumed_after_the_copy_does_not_come_back() {
    let db = Db::new();
    old_queue::set_pause(&db.conn, &old_pause(None, false));
    db.copy();
    queue::resume_queue(&db.conn, Utc::now()).unwrap();

    let conn = crate::db::open_database(&db.path).unwrap();
    assert_eq!(queue::read_pause(&conn).unwrap(), None);
}

#[test]
fn a_newer_runkon_schema_stops_the_copy() {
    let db = Db::new();
    newer_queue_schema(&db.path);
    let err = migrate_queue_to_runkon(&db.conn).unwrap_err();
    assert!(matches!(err, ConductorError::Schema(_)), "{err}");
}

fn newer_queue_schema(path: &Path) {
    SqliteQueueStore::open(path).unwrap().migrate().unwrap();
    Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO runkon_queue_schema_versions (version, description, applied_at) \
             VALUES (?1, 'newer', '2031-01-01T00:00:00.000000Z')",
            [runkon_queue::QUEUE_SCHEMA_VERSION + 1],
        )
        .unwrap();
}

// ---------------------------------------------------------------------------------------
// A database of an earlier release on runkon
// ---------------------------------------------------------------------------------------

/// Opening it brings runkon's own tables up to date and changes nothing that is in them.
#[test]
fn a_database_of_0_35_opens_with_its_queue_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("conductor.db");
    let made = Connection::open(&path).unwrap();
    made.execute_batch(include_str!("fixtures/v0_35_0.sql"))
        .unwrap();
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
    let sizes = pools.sizes(Utc::now()).unwrap();
    let sizes: Vec<_> = sizes
        .iter()
        .map(|s| {
            let (default, live) = (s.default_capacity, s.override_capacity);
            (s.key.as_str(), default, live, s.override_until)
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
    db.copy();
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
            .map(|s| s.capacity)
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

#[test]
fn a_payload_leaves_out_what_is_not_set() {
    let db = Db::with_matrix_repo();
    let row = db.row("1", &[]);
    db.copy();
    assert_eq!(
        db.stored(&row.id).payload,
        serde_json::json!({
            "repo_id": row.repo_id,
            "ticket_id": row.ticket_id,
            "base_branch": "main",
            "workflow": "ticket-to-pr",
        })
    );
    assert_eq!(test_helpers::count_rows(&db.conn, "queue_items"), 1);
}

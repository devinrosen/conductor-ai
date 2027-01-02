use serde_json::json;

use super::*;
use crate::queue::pool_commands::forget_gone_commands;
use crate::queue::pools::{add_item_ids, pool_overview_json};
use crate::queue::priority::RankKey;
use crate::queue::runkon::item::{MERGE_PHASE, RUN_PHASE};
use crate::queue::test_setters::{
    edit_item, fill_pool, insert_item, pool_store, seed_runner, stop_seeded_runner,
};
use crate::queue::QueueState;
use crate::test_helpers::{insert_test_wf_run, open_test_db_file, t0};

const POOL: &str = "simulator";

struct Db {
    _dir: tempfile::TempDir,
    conn: Connection,
    config: Config,
}

fn db() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&dir.path().join("conductor.db"));
    Db {
        _dir: dir,
        conn,
        config: Config::default(),
    }
}

impl Db {
    fn run(&self, id: &str, parent: Option<&str>) {
        insert_test_wf_run(&self.conn, id, "ticket-to-pr", "running", None);
        self.conn
            .execute(
                "UPDATE workflow_runs SET parent_workflow_run_id = ?2 WHERE id = ?1",
                rusqlite::params![id, parent],
            )
            .unwrap();
    }

    /// An item for ticket `label` in the state `state`, whose run in that phase is `run`.
    fn item(&self, label: &str, state: QueueState, run: &str) -> String {
        self.run(run, None);
        let item = insert_item(&self.conn, "r1", label);
        edit_item(&self.conn, &item, |item| {
            item.state = state;
            match state {
                QueueState::Merging => item.merge_run_id = Some(run.to_string()),
                _ => item.workflow_run_id = Some(run.to_string()),
            }
        })
        .unwrap();
        item
    }

    fn line_of(&self, caller: &Caller) -> PoolLine<'_> {
        let command = ["./ui-test.sh".to_string(), "--fast".to_string()];
        let pool = PoolKey::new(POOL);
        PoolLine::new(&self.conn, &self.config, pool, caller, &command).unwrap()
    }

    /// How the pool list names `./ui-test.sh --fast`, started by `caller`.
    fn label_of(&self, caller: &Caller) -> String {
        label_in(&self.line_of(caller))
    }

    /// The run `ticket-run` of the queue item for `repo-r1#41`, linked to its ticket.
    fn ticket_run(&self) {
        self.item("41", QueueState::Running, "ticket-run");
        self.conn
            .execute(
                "UPDATE workflow_runs SET repo_id = 'r1', ticket_id = \
                 (SELECT id FROM tickets WHERE source_id = '41') WHERE id = 'ticket-run'",
                [],
            )
            .unwrap();
    }

    fn line(&self, run: Option<&str>) -> PoolLine<'_> {
        self.line_of(&caller(run))
    }

    fn places(&self, now: DateTime<Utc>) -> Vec<Holder> {
        let statuses = pool_store(&self.conn, &[]).status(now).unwrap();
        let places = statuses.into_iter().filter(|s| s.pool.as_str() == POOL);
        places.flat_map(|s| s.places).map(|p| p.holder).collect()
    }

    fn waiters(&self, now: DateTime<Utc>) -> usize {
        let statuses = pool_store(&self.conn, &[]).status(now).unwrap();
        let waiters = statuses.into_iter().filter(|s| s.pool.as_str() == POOL);
        waiters.flat_map(|s| s.waiters).count()
    }
}

fn caller(run: Option<&str>) -> Caller {
    Caller {
        run_id: run.map(str::to_string),
        step: run.map(|_| "implement".to_string()),
        under: Vec::new(),
        pid: 4242,
        label: None,
        worktree: None,
    }
}

fn label_in(line: &PoolLine<'_>) -> String {
    match &line.holder {
        Holder::Process { label, .. } => label.clone(),
        other => panic!("{other:?}"),
    }
}

fn after(start: DateTime<Utc>, secs: i64) -> DateTime<Utc> {
    start + Duration::seconds(secs)
}

/// Ask for the place on a machine that has been awake for long.
fn start(line: &mut PoolLine<'_>, now: DateTime<Utc>) -> Turn {
    line.try_start_when(now, true).unwrap()
}

#[test]
fn a_command_runs_under_the_place_of_its_run_tree() {
    let db = db();
    let now = t0();
    db.run("root", None);
    db.run("child", Some("root"));
    db.run("other", None);
    fill_pool(&db.conn, &PoolKey::new(POOL), &Holder::run("root", "suite"));

    for own in ["root", "child"] {
        let mut line = db.line(Some(own));
        assert_eq!(start(&mut line, now), Turn::RunsUnder, "{own}");
        // It has no place of its own to renew or to give back.
        assert_eq!(line.keep_when(now, true).unwrap(), Kept::Kept);
        assert_eq!(line.holder_env(), "");
    }
    assert_eq!(db.waiters(now), 0);
    assert_eq!(db.places(now), [Holder::run("root", "suite")]);

    for stranger in [Some("other"), Some("no-such-run"), None] {
        let mut line = db.line(stranger);
        assert_eq!(start(&mut line, now), Turn::Waits, "{stranger:?}");
    }
    assert_eq!(db.waiters(now), 0, "a dropped line leaves");
}

#[test]
fn a_command_runs_under_the_place_of_its_queue_item() {
    for (state, phase) in [
        (QueueState::Running, RUN_PHASE),
        (QueueState::Merging, MERGE_PHASE),
    ] {
        let db = db();
        let now = t0();
        let item = db.item("41", state, "item-run");
        db.run("suites", Some("item-run"));
        db.item("42", QueueState::Running, "other-run");
        fill_pool(
            &db.conn,
            &PoolKey::new(POOL),
            &Holder::queue_item(&item, phase),
        );
        for own in ["item-run", "suites"] {
            let mut line = db.line(Some(own));
            assert_eq!(start(&mut line, now), Turn::RunsUnder, "{phase}: {own}");
        }
        let mut line = db.line(Some("other-run"));
        assert_eq!(start(&mut line, now), Turn::Waits, "{phase}");
    }
}

#[test]
fn a_command_runs_under_the_place_of_the_command_around_it() {
    let db = db();
    let now = t0();
    let mut outer = db.line(None);
    assert_eq!(start(&mut outer, now), Turn::HasPlace);

    let nested = Caller {
        under: vec![outer.holder_env()],
        ..caller(None)
    };
    let mut inner = db.line_of(&nested);
    assert_eq!(start(&mut inner, now), Turn::RunsUnder);
    // A third one inside still knows the outer place.
    assert_eq!(inner.holder_env(), outer.holder_env());

    // The outer command lost its place to another one: the nested one waits, and starts once the
    // outer one has a place again.
    outer.leave().unwrap();
    let mut other = db.line(None);
    assert_eq!(start(&mut other, now), Turn::HasPlace);
    assert_eq!(start(&mut inner, now), Turn::Waits);
    other.leave().unwrap();
    inner.leave().unwrap();
    assert_eq!(start(&mut outer, now), Turn::HasPlace);
    assert_eq!(start(&mut inner, now), Turn::RunsUnder);
}

#[test]
fn two_commands_take_turns() {
    let db = db();
    let now = t0();
    let mut first = db.line(None);
    let mut second = db.line(None);
    assert_eq!(start(&mut first, now), Turn::HasPlace);
    assert_eq!(start(&mut second, now), Turn::Waits);
    assert_eq!(start(&mut second, after(now, 5)), Turn::Waits);
    assert_eq!(db.waiters(now), 1);

    let who = second.who_has_it(after(now, 5)).unwrap();
    assert!(who.contains("ui-test.sh (pid 4242)"), "{who}");
    assert!(!who.contains("ahead in line"), "{who}");

    first.leave().unwrap();
    assert_eq!(start(&mut second, after(now, 10)), Turn::HasPlace);
    assert_eq!(db.places(now).len(), 1);
    second.leave().unwrap();
    assert!(db.places(now).is_empty());
}

/// A run that stands in line behind a command isn't next, though nothing but the command itself
/// can take the command's place.
#[test]
fn a_run_behind_a_waiting_command_is_not_served_first() {
    let db = db();
    let now = t0();
    let pool = PoolKey::new(POOL);
    let mut first = db.line(None);
    let mut second = db.line(None);
    assert_eq!(start(&mut first, now), Turn::HasPlace);
    assert_eq!(start(&mut second, now), Turn::Waits);
    let run = Holder::run("queued", "suite");
    let store = pool_store(&db.conn, &[]);
    assert!(store.join(&pool, &run, 5, None, now).unwrap());

    first.leave().unwrap();
    let lease = Duration::minutes(5);
    let place = store.acquire(&pool, &run, 5, lease, now).unwrap();
    assert!(place.is_none(), "the run overtook the command");
    assert_eq!(start(&mut second, after(now, 5)), Turn::HasPlace);
}

#[test]
fn a_place_that_ran_out_goes_to_the_next_and_is_never_taken_back() {
    let db = db();
    let now = t0();
    let mut slept = db.line(None);
    let mut next = db.line(None);
    assert_eq!(start(&mut slept, now), Turn::HasPlace);
    let renewed = after(now, 20);
    assert_eq!(slept.keep_when(renewed, true).unwrap(), Kept::Kept);

    // Just past the first lease the renewal still counts.
    assert_eq!(start(&mut next, after(now, 61)), Turn::Waits);
    let late = after(renewed, 61);
    assert_eq!(start(&mut next, late), Turn::HasPlace);

    assert_eq!(slept.keep_when(late, true).unwrap(), Kept::Lost);
    assert_eq!(slept.keep_when(late, true).unwrap(), Kept::StillLost);
    assert_eq!(db.places(late).len(), 1, "the pool has one place");

    next.leave().unwrap();
    let later = after(late, 20);
    assert_eq!(slept.keep_when(later, true).unwrap(), Kept::Regained);
    assert_eq!(slept.keep_when(later, true).unwrap(), Kept::Kept);
    slept.leave().unwrap();
    assert!(db.places(later).is_empty());
    assert_eq!(db.waiters(later), 0);
}

#[test]
fn nothing_is_reaped_before_the_machine_settled_or_while_a_runner_is_there() {
    let db = db();
    let now = t0();
    let mut killed = db.line(None);
    assert_eq!(start(&mut killed, now), Turn::HasPlace);
    let late = after(now, 61);

    let mut next = db.line(None);
    assert_eq!(next.try_start_when(late, false).unwrap(), Turn::Waits);
    // The runner reaps itself.
    seed_runner(
        &db.conn,
        std::process::id(),
        "test-build",
        Duration::hours(1),
    );
    assert_eq!(start(&mut next, late), Turn::Waits);
    stop_seeded_runner(&db.conn);
    assert_eq!(start(&mut next, late), Turn::HasPlace);
}

#[test]
fn reaping_keeps_the_place_of_a_run_that_goes_on() {
    let db = db();
    let now = t0();
    let pool = PoolKey::new(POOL);
    db.run("live", None);
    let owned_until = |until: DateTime<Utc>| {
        db.conn
            .execute(
                "UPDATE workflow_runs SET owner_token = 'me', lease_until = ?1 WHERE id = 'live'",
                [until.to_rfc3339()],
            )
            .unwrap();
    };
    owned_until(after(now, 3600));
    let store = pool_store(&db.conn, &[(POOL, 1)]);
    let suite = Holder::run("live", "suite");
    let lease = Duration::seconds(30);
    assert!(store
        .acquire(&pool, &suite, 0, lease, now)
        .unwrap()
        .is_some());

    let late = after(now, 61);
    let mut line = db.line(None);
    assert_eq!(start(&mut line, late), Turn::Waits);
    assert_eq!(db.places(late), [suite]);

    // Its engine is gone, and so is the lease that the reaping gave it.
    owned_until(now);
    let much_later = after(now, 24 * 3600);
    assert_eq!(start(&mut line, much_later), Turn::HasPlace);
}

#[test]
fn a_command_stands_in_line_with_its_ticket() {
    let db = db();
    let merging = db.item("41", QueueState::Merging, "merge-run");
    let running = db.item("42", QueueState::Running, "ticket-run");
    db.run("nested", Some("ticket-run"));
    db.run("by-hand", None);
    let place = |item: &str, key: RankKey| {
        let row = Stores::on(&db.conn).unwrap().row(&db.conn, item).unwrap();
        let rank = TableRanking::from_config(&db.config).rank_of(Some("repo-r1"), key);
        combine(rank, row.unwrap().item.position)
    };

    let merge = db.line(Some("merge-run")).priority;
    let ticket = db.line(Some("ticket-run")).priority;
    assert_eq!(merge, place(&merging, RankKey::Merge));
    assert_eq!(ticket, place(&running, RankKey::Implement));
    assert_eq!(db.line(Some("nested")).priority, ticket);
    assert!(merge < ticket, "the lower one goes first");
    for outside in [None, Some("by-hand"), Some("no-such-run")] {
        assert_eq!(db.line(outside).priority, OUTSIDE_PRIORITY, "{outside:?}");
    }
}

#[test]
fn the_label_says_what_runs_and_for_whom() {
    let db = db();
    db.run("by-hand", None);
    let label = |caller: &Caller| db.label_of(caller);
    assert_eq!(label(&caller(None)), "ui-test.sh (pid 4242)");
    assert_eq!(label(&caller(Some("no-such-run"))), "ui-test.sh (pid 4242)");
    assert_eq!(
        label(&caller(Some("by-hand"))),
        "ui-test.sh (ticket-to-pr at implement)"
    );

    // One linked to its ticket names it.
    db.ticket_run();
    assert_eq!(
        label(&caller(Some("ticket-run"))),
        "ui-test.sh (repo-r1#41, ticket-to-pr at implement)"
    );
}

#[test]
fn a_label_or_the_worktree_goes_in_front_of_the_program() {
    let db = db();
    db.ticket_run();
    let shown = |run: Option<&str>, worktree: Option<&str>, label: Option<&str>| {
        db.label_of(&Caller {
            label: label.map(str::to_string),
            worktree: worktree.map(str::to_string),
            ..caller(run)
        })
    };
    let worktree = Some("my-repo/fix-12-parser");
    let label = Some("Test the parser");

    // Outside a run, in a registered worktree.
    assert_eq!(
        shown(None, worktree, None),
        "my-repo/fix-12-parser (ui-test.sh, pid 4242)"
    );
    assert_eq!(
        shown(None, worktree, label),
        "Test the parser (ui-test.sh, pid 4242)"
    );
    // Outside a run, anywhere else.
    assert_eq!(shown(None, None, None), "ui-test.sh (pid 4242)");
    assert_eq!(
        shown(None, None, label),
        "Test the parser (ui-test.sh, pid 4242)"
    );
    // Inside a run, whose worktree doesn't count.
    for worktree in [None, worktree] {
        assert_eq!(
            shown(Some("ticket-run"), worktree, None),
            "ui-test.sh (repo-r1#41, ticket-to-pr at implement)"
        );
        assert_eq!(
            shown(Some("ticket-run"), worktree, label),
            "Test the parser (ui-test.sh, repo-r1#41, ticket-to-pr at implement)"
        );
    }
    // A run that doesn't exist is none.
    assert_eq!(
        shown(Some("no-such-run"), worktree, None),
        "my-repo/fix-12-parser (ui-test.sh, pid 4242)"
    );
}

#[test]
fn a_given_label_is_cleaned_and_cut_and_not_empty() {
    assert_eq!(parse_label("Test the parser").unwrap(), "Test the parser");
    assert_eq!(parse_label("a\nb\tc\u{1b}d").unwrap(), "a b c d");
    assert_eq!(parse_label("  the parser\n").unwrap(), "the parser");
    let exact = "é".repeat(80);
    assert_eq!(parse_label(&exact).unwrap(), exact);
    assert_eq!(
        parse_label(&format!("{exact}x")).unwrap(),
        format!("{exact}…")
    );
    for empty in ["", "   ", "\n\t"] {
        let refused = parse_label(empty).unwrap_err().to_string();
        assert!(refused.contains("--label"), "{empty:?}: {refused}");
    }
}

#[test]
fn no_argument_shows_with_a_label_or_a_worktree() {
    let db = db();
    db.ticket_run();
    let command = ["/bin/bash", "-c", "TOKEN=hunter2 ./test.sh", "--key=abc12"];
    let command = command.map(str::to_string);
    for run in [None, Some("ticket-run")] {
        for label in [None, Some("Test the parser")] {
            for worktree in [None, Some("my-repo/fix-12-parser")] {
                let caller = Caller {
                    label: label.map(str::to_string),
                    worktree: worktree.map(str::to_string),
                    ..caller(run)
                };
                let pool = PoolKey::new(POOL);
                let line = PoolLine::new(&db.conn, &db.config, pool, &caller, &command).unwrap();
                let shown = label_in(&line);
                assert!(shown.contains("bash"), "{shown}");
                for hidden in ["-c", "TOKEN", "hunter2", "test.sh", "--key", "abc12"] {
                    assert!(!shown.contains(hidden), "{hidden} in {shown}");
                }
            }
        }
    }
}

#[test]
fn a_label_shows_the_program_and_no_arguments() {
    let words = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    assert_eq!(
        shown_command(&words(&[
            "./test.sh",
            "--token",
            "abc123",
            "PASSWORD=hunter2"
        ])),
        "test.sh"
    );
    assert_eq!(
        shown_command(&words(&["/opt/bin/sh", "-c", "echo secret"])),
        "sh"
    );
    assert_eq!(
        shown_command(&words(&["a
b	c"])),
        "a b c"
    );
    let exact = "é".repeat(LABEL_COMMAND_CHARS);
    assert_eq!(shown_command(&words(&[&exact])), exact);
    let long = shown_command(&words(&[&format!("{exact}x")]));
    assert_eq!(long, format!("{exact}…"));
}

#[test]
fn the_queues_own_pools_are_refused() {
    for name in [
        "agent",
        "check",
        "merge",
        "merge:alpha/main",
        "",
        "none",
        "merge:*",
        "sim*",
        "two words",
        "{{pool}}",
    ] {
        assert!(check_pool_name(name).is_err(), "{name:?}");
    }
    for name in ["simulator", "compute"] {
        assert_eq!(check_pool_name(name).unwrap().as_str(), name);
    }
}

#[test]
fn a_max_wait_is_read_as_a_length() {
    assert_eq!(parse_max_wait("30s").unwrap(), Duration::seconds(30));
    assert_eq!(parse_max_wait("10m").unwrap(), Duration::minutes(10));
    assert_eq!(parse_max_wait("1d").unwrap(), Duration::days(1));
    for wrong in ["", "soon", "0s", "31d"] {
        let error = parse_max_wait(wrong).unwrap_err().to_string();
        assert!(error.contains("--max-wait"), "{wrong:?}: {error}");
    }
}

// ── What the pool list says of a command (#4808) ─────────────────────────────────────────────

impl Db {
    /// The pool list as `queue pool list --json` gives it, with the `item_id`s that
    /// `GET /api/pools` adds.
    fn listed(&self, now: DateTime<Utc>) -> serde_json::Value {
        let mut list = pool_overview_json(&self.conn, &self.config.queue, now).unwrap();
        add_item_ids(&self.conn, &mut list).unwrap();
        list
    }

    /// The entry of the holder `id` (a process's, a run's or an item's) in the simulator pool at
    /// `now`, and whether it has a place.
    fn entry_of(&self, id: &str, now: DateTime<Utc>) -> (serde_json::Value, bool) {
        let list = self.listed(now);
        let pool = list["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pool| pool["key"] == POOL)
            .unwrap_or_else(|| panic!("no pool {POOL}: {list}"))
            .clone();
        for (side, has_place) in [("holders", true), ("waiters", false)] {
            let entries = pool[side].as_array().cloned().unwrap_or_default();
            let is_it = |e: &serde_json::Value| {
                ["id", "run_id", "item_id"]
                    .iter()
                    .any(|k| e["holder"][*k] == id)
            };
            if let Some(entry) = entries.into_iter().find(is_it) {
                return (entry, has_place);
            }
        }
        panic!("no holder {id} in {pool}");
    }

    /// The row kept for the holder `id`.
    fn row_of(&self, id: &str) -> Option<PoolCommand> {
        pool_commands::commands_of(&self.conn, &[id])
            .unwrap()
            .remove(id)
    }
}

fn holder_id(line: &PoolLine<'_>) -> String {
    line.holder.id().to_string()
}

fn labelled(run: Option<&str>, label: &str) -> Caller {
    Caller {
        label: Some(label.to_string()),
        ..caller(run)
    }
}

#[test]
fn a_command_in_a_queue_items_run_has_its_item_and_command_waiting_and_holding() {
    let db = db();
    let now = t0();
    db.ticket_run();
    let item = queue_items_of_runs(&db.conn).unwrap()["ticket-run"].clone();
    let mut first = db.line(None);
    assert_eq!(start(&mut first, now), Turn::HasPlace);
    let mut ticket = db.line(Some("ticket-run"));
    assert_eq!(start(&mut ticket, now), Turn::Waits);
    let id = holder_id(&ticket);
    let want = json!({
        "program": "ui-test.sh",
        "purpose": null,
        "run_id": "ticket-run",
        "step": "implement",
    });

    let (waiting, has_place) = db.entry_of(&id, now);
    assert!(!has_place);
    assert_eq!(waiting["item_id"], item.as_str(), "{waiting}");
    assert_eq!(waiting["command"], want, "{waiting}");
    assert_eq!(waiting["holder"]["kind"], "process");
    assert_eq!(
        waiting["label"],
        "ui-test.sh (repo-r1#41, ticket-to-pr at implement)"
    );

    first.leave().unwrap();
    let later = after(now, 5);
    assert_eq!(start(&mut ticket, later), Turn::HasPlace);
    let (holding, has_place) = db.entry_of(&id, later);
    assert!(has_place);
    assert_eq!(holding["item_id"], item.as_str(), "{holding}");
    assert_eq!(holding["command"], want, "{holding}");
    // Renewing the place keeps them.
    assert_eq!(
        ticket.keep_when(after(later, 20), true).unwrap(),
        Kept::Kept
    );
    let (renewed, _) = db.entry_of(&id, after(later, 20));
    assert_eq!(renewed["command"], want);
    assert_eq!(renewed["item_id"], item.as_str());
}

#[test]
fn a_command_in_a_child_run_has_the_childs_run_and_the_roots_item() {
    let db = db();
    let now = t0();
    let item = db.item("41", QueueState::Running, "ticket-run");
    db.run("suites", Some("ticket-run"));
    let mut line = db.line(Some("suites"));
    assert_eq!(start(&mut line, now), Turn::HasPlace);
    let (entry, _) = db.entry_of(&holder_id(&line), now);
    assert_eq!(entry["item_id"], item.as_str(), "{entry}");
    assert_eq!(entry["command"]["run_id"], "suites", "{entry}");
    assert_eq!(entry["command"]["step"], "implement", "{entry}");
}

#[test]
fn a_command_in_a_run_without_a_queue_item_has_its_run_and_no_item() {
    let db = db();
    let now = t0();
    db.run("by-hand", None);
    let mut line = db.line(Some("by-hand"));
    assert_eq!(start(&mut line, now), Turn::HasPlace);
    let (entry, _) = db.entry_of(&holder_id(&line), now);
    assert!(entry.get("item_id").is_none(), "{entry}");
    assert_eq!(
        entry["command"],
        json!({
            "program": "ui-test.sh",
            "purpose": null,
            "run_id": "by-hand",
            "step": "implement",
        })
    );
}

#[test]
fn a_command_outside_a_run_has_its_program_and_purpose_and_no_run_or_item() {
    let db = db();
    let now = t0();
    // A run that doesn't exist is none, as for the label.
    for run in [None, Some("no-such-run")] {
        let mut line = db.line_of(&labelled(run, "Test the parser"));
        assert_eq!(start(&mut line, now), Turn::HasPlace, "{run:?}");
        let (entry, _) = db.entry_of(&holder_id(&line), now);
        assert!(entry.get("item_id").is_none(), "{entry}");
        assert_eq!(
            entry["command"],
            json!({
                "program": "ui-test.sh",
                "purpose": "Test the parser",
                "run_id": null,
                "step": null,
            }),
            "{run:?}"
        );
        line.leave().unwrap();
    }
    let mut line = db.line(None);
    assert_eq!(start(&mut line, now), Turn::HasPlace);
    let (entry, _) = db.entry_of(&holder_id(&line), now);
    assert_eq!(entry["command"]["purpose"], serde_json::Value::Null);
}

#[test]
fn runs_and_queue_items_have_no_command_and_a_command_without_a_row_has_null() {
    let db = db();
    let now = t0();
    let item = db.item("41", QueueState::Running, "ticket-run");
    let pool = PoolKey::new(POOL);
    let store = pool_store(&db.conn, &[(POOL, 3)]);
    let lease = Duration::minutes(5);
    let older = Holder::process("01OLDER", "ui-test.sh (pid 7)");
    for holder in [
        Holder::run("ticket-run", "suite"),
        Holder::queue_item(&item, RUN_PHASE),
        older.clone(),
    ] {
        let place = store.acquire(&pool, &holder, 0, lease, now).unwrap();
        assert!(place.is_some(), "{holder:?}");
    }
    let (run, _) = db.entry_of("ticket-run", now);
    let (queued, _) = db.entry_of(&item, now);
    for entry in [&run, &queued] {
        assert!(entry.get("command").is_none(), "{entry}");
        assert_eq!(entry["item_id"], item.as_str(), "{entry}");
    }
    // A command an older conductor started: nothing is known about it.
    let (older, _) = db.entry_of(older.id(), now);
    assert_eq!(
        older.get("command"),
        Some(&serde_json::Value::Null),
        "{older}"
    );
    assert!(older.get("item_id").is_none(), "{older}");
}

#[test]
fn the_row_goes_when_the_command_ends() {
    let db = db();
    let now = t0();
    let mut first = db.line(None);
    let mut second = db.line(None);
    assert_eq!(start(&mut first, now), Turn::HasPlace);
    assert_eq!(start(&mut second, now), Turn::Waits);
    let (first_id, second_id) = (holder_id(&first), holder_id(&second));
    assert!(db.row_of(&first_id).is_some());
    assert!(db.row_of(&second_id).is_some());

    first.leave().unwrap();
    assert_eq!(db.row_of(&first_id), None, "left with a place");
    drop(second);
    assert_eq!(db.row_of(&second_id), None, "left the line");
}

#[test]
fn a_killed_commands_row_goes_once_its_lease_ran_out_and_the_cleanup_ran() {
    let db = db();
    let now = t0();
    // Killed: it never leaves.
    let mut killed = db.line(None);
    assert_eq!(start(&mut killed, now), Turn::HasPlace);
    let killed_id = holder_id(&killed);
    std::mem::forget(killed);
    let mut killed_waiting = db.line(None);
    assert_eq!(start(&mut killed_waiting, now), Turn::Waits);
    let waiting_id = holder_id(&killed_waiting);
    std::mem::forget(killed_waiting);

    // While its lease lasts, the cleanup keeps it.
    assert_eq!(forget_gone_commands(&db.conn, after(now, 30)).unwrap(), 0);
    assert!(db.row_of(&killed_id).is_some());

    // The runner's pass, once the places ran out and were reaped.
    let late = after(now, 61);
    pool_store(&db.conn, &[]).reap_expired(late).unwrap();
    assert!(db.places(late).is_empty());
    assert_eq!(forget_gone_commands(&db.conn, late).unwrap(), 2);
    assert_eq!(db.row_of(&killed_id), None);
    assert_eq!(db.row_of(&waiting_id), None);

    // A row just written, of a command that hasn't asked yet, stays; an old one goes when another
    // command polls, which reaps the place of the killed one first.
    let command = PoolCommand {
        program: "ui-test.sh".to_string(),
        purpose: None,
        run_id: None,
        step: None,
    };
    pool_commands::record(&db.conn, "01ABOUTTOASK", &command, after(late, -10)).unwrap();
    let mut killed = db.line(None);
    assert_eq!(start(&mut killed, late), Turn::HasPlace);
    let killed_id = holder_id(&killed);
    std::mem::forget(killed);
    let later = after(late, 61);
    let mut next = db.line(None);
    assert_eq!(start(&mut next, later), Turn::HasPlace);
    assert_eq!(db.row_of(&killed_id), None, "the poll forgot it");
    assert!(db.row_of(&holder_id(&next)).is_some());
    assert_eq!(
        db.row_of("01ABOUTTOASK"),
        None,
        "older than the lease by then"
    );

    pool_commands::record(&db.conn, "01ABOUTTOASK", &command, later).unwrap();
    assert_eq!(forget_gone_commands(&db.conn, after(later, 30)).unwrap(), 0);
    assert!(db.row_of("01ABOUTTOASK").is_some(), "a fresh row stays");
}

#[test]
fn no_argument_of_the_command_is_in_its_entry() {
    let db = db();
    let now = t0();
    db.ticket_run();
    let command = ["/x/ui-test.sh", "--token", "s3cret"].map(str::to_string);
    for run in [None, Some("ticket-run")] {
        let pool = PoolKey::new(POOL);
        let caller = labelled(run, "Test the parser");
        let mut line = PoolLine::new(&db.conn, &db.config, pool, &caller, &command).unwrap();
        assert_eq!(start(&mut line, now), Turn::HasPlace);
        let (entry, _) = db.entry_of(&holder_id(&line), now);
        assert_eq!(entry["command"]["program"], "ui-test.sh", "{entry}");
        let shown = entry.to_string();
        for hidden in ["--token", "s3cret", "/x/"] {
            assert!(!shown.contains(hidden), "{hidden} in {shown}");
        }
        line.leave().unwrap();
    }
}

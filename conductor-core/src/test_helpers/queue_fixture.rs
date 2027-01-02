//! One queue database with an item in every state the queue shows (#4017), for the golden tests
//! of its outward shapes in `conductor-core`, `conductor-cli` and `conductor-server`.
//!
//! [`seed_items`] queues the items and puts each in its state, and [`seed`] adds a live runner. A
//! change of how the queue stores its items changes those two, never the golden files.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use runkon_pool::{Holder, PoolKey, PoolStore as _};
use rusqlite::Connection;
use serde_json::Value;

use super::golden::IdNames;
use super::{
    insert_blocks_edge, insert_test_pushback_gate, insert_test_repo, insert_test_step_output,
    insert_test_wf_run, insert_test_wf_step, insert_test_worktree, make_ticket,
};
use crate::config::{Config, HookConfig};
use crate::queue::check::{upsert_verdict, StoredVerdict, Verdict};
use crate::queue::release_wait::QueueRelease;
use crate::queue::runkon::item::{AGENT_POOL, MERGE_PHASE};
use crate::queue::runner::{ParkedBuckets, QueueEmptySummary};
use crate::queue::{
    self, AlreadyFixed, BeingFixed, CheckState, ItemCheck, ItemHold, ParkedFrom, QueueItem,
    QueueState, RetryAction, RetryAfter, SignOff, MERGE_HOLD_PREFIX,
};
use crate::repo::{Repo, RepoManager};
use crate::tickets::{Ticket, TicketSyncer};
use crate::waits::PersonRequestKind;

/// `pending`, its ticket check due.
pub const CHECK_DUE: &str = "alpha#1";
/// `pending`, blocked by the Jira ticket `PROJ-7`, which isn't queued.
pub const BLOCKED: &str = "alpha#2";
/// `ready`, waiting for the merge of [`MERGING`] into the same base.
pub const READY: &str = "alpha#3";
/// `ready` on another base, held by the usage limit only.
pub const READY_HELD_BY_USAGE: &str = "alpha#4";
/// `running`; its merge hold ended, so it parks once it is approved.
pub const RUNNING: &str = "alpha#5";
/// `gated` at an open gate of its ticket run.
pub const GATED: &str = "alpha#6";
/// `gated`, its gate answered: the run waits for a slot.
pub const ANSWERED: &str = "alpha#7";
/// `approved`, its merge held by the runner until [`MERGING`] is done.
pub const APPROVED: &str = "alpha#8";
/// `approved`, its merge held after [`APPROVED`] (`queue hold --after`).
pub const MERGE_HELD_AFTER: &str = "alpha#9";
/// `merging`, its run going.
pub const MERGING: &str = "alpha#10";
/// `merging`, its run at an open gate.
pub const MERGE_GATED: &str = "alpha#11";
pub const MERGED: &str = "alpha#12";
/// `closed` as already fixed.
pub const CLOSED: &str = "alpha#13";
/// Failed in its ticket run, which can be resumed. [`DEPENDENT`] and `delta#1` wait on it.
pub const FAILED: &str = "alpha#14";
/// Failed in its merge.
pub const MERGE_FAILED: &str = "alpha#15";
/// Parked for a sign-off.
pub const SIGN_OFF: &str = "alpha#16";
/// Parked behind [`FAILED`].
pub const DEPENDENT: &str = "alpha#17";
/// Parked as already fixed.
pub const ALREADY_FIXED: &str = "alpha#18";
/// Parked as not ready by its check.
pub const NOT_READY: &str = "alpha#19";
/// Parked for a person to merge (`hold_merge`).
pub const HELD_FOR_PERSON: &str = "alpha#20";
/// Failed and marked as being fixed.
pub const BEING_FIXED: &str = "alpha#21";
/// `pending`, retrying after [`MERGING`] merges (`queue retry --after`).
pub const RETRY_AFTER: &str = "alpha#22";
/// The only item of `beta`: failed.
pub const BETA_FAILED: &str = "beta#1";
/// `gamma`'s items: one running, one retrying after it.
pub const GAMMA_RUNNING: &str = "gamma#1";
pub const GAMMA_RETRY_AFTER: &str = "gamma#2";
/// The only item of `delta`: parked behind alpha's [`FAILED`].
pub const DELTA_DEPENDENT: &str = "delta#1";
/// The only item of `epsilon`: `running`, its script step far past the default limit (#4003).
pub const EPSILON_SLOW: &str = "epsilon#1";

/// Tickets of `alpha` that aren't queued, for `queue add`. The merged-PR check of the second
/// fails without asking GitHub, because its number isn't one.
pub const UNQUEUED: [&str; 2] = ["101", "draft-1"];

/// How far ahead the fixture's holds and marks end.
const AHEAD_HOURS: i64 = 4;

/// The fields of a queue status that are null in every golden, for
/// [`assert_every_field_seen`](super::golden::assert_every_field_seen). Nobody can set them:
/// `queue fixing` doesn't record who set the mark, and the seeded queue has no item settling
/// (#4220; [`mark_settling`] seeds one for the tests of that hold). Its running step reports no
/// progress (#4123), which would make it a stalled one. [`UNSET_IN_DELAY`] is the rest.
pub const UNSET_IN_STATUS: &[&str] = &[
    // Set only while the runner holds new starts for disk space (#4449): no golden has a hold, the
    // host tests of the runner and `queue_wait_exit_codes_and_json` cover it.
    "runner.disk_hold",
    "items[].agent_handling.until",
    "items[].blocker_warnings",
    // Empty unless a ticket needs triage or its author isn't trusted (#4600); the host tests of
    // the start holds cover it.
    "items[].start_holds",
    "items[].check.settling_until",
    "items[].person_request.claim.by.name",
    "items[].running_step.last_output_at",
    "items[].running_step.progress",
    "items[].running_step.script_wait",
    "items[].wait.person.claim.by.name",
    UNSET_IN_DELAY[0],
    UNSET_IN_DELAY[1],
    UNSET_IN_DELAY[2],
    // The seeded home has no watch mode set: `off`, which ends never and has no gates or cap
    // (#3999). The watch tests cover a set mode. In `off` no item is in an agent's hands, so none
    // has a time when it stops being (#4473).
    "watch_mode.until",
    "watch_mode.limits.answer_gates",
    "watch_mode.limits.cost_cap_usd",
    // `off` lets an agent mark no item as being fixed: `fixes` is null (#4629).
    "watch_mode.limits.fixes",
    // The seeded release isn't queued itself, and the pause isn't conductor's install pause
    // (#4454); the host tests of queued releases and the pause tests cover them.
    "runner.releases[].queued",
    "runner.pause.until_conductor",
];

/// [`UNSET_IN_STATUS`] for `GET /api/queue`, whose items have those fields in their `detail`
/// (#4147), and the fields of runkon's own that no seeded item or runner has.
pub const UNSET_IN_QUEUE_VIEW: &[&str] = &[
    "items[].detail.blocker_warnings",
    "items[].detail.start_holds",
    "items[].attempts",
    "items[].base_conflict",
    "items[].claim",
    "items[].detail.check.settling_until",
    "items[].detail.delayed_step.last_change_at",
    "items[].detail.delayed_step.last_change_secs",
    "items[].detail.delayed_step.p95_secs",
    "items[].detail.person_request.claim.by.name",
    "items[].detail.running_step.last_output_at",
    "items[].detail.running_step.progress",
    "items[].detail.running_step.script_wait",
    "items[].detail.wait.person.claim.by.name",
    "items[].park.being_fixed.by",
    "items[].phase.resume",
    "items[].phase.step.gate.approvals_needed",
    "items[].phase.step.gate.options",
    "items[].send_backs",
    "items[].wait.by",
    "items[].wait.gate.approvals_needed",
    "items[].wait.gate.options",
    "items[].wait.place_in_line",
    // Conductor keeps its usage hold in its own notes: `runner_status.admission_hold_until`.
    "runner.holds",
    "runner.stopped_at",
    // As in [`UNSET_IN_STATUS`]: set only during a disk space hold (#4449).
    "runner_status.disk_hold",
    // The seeded home has no watch mode set: `off`, which ends never and has no gates or cap
    // (#3999). The watch tests cover a set mode.
    "watch_mode.until",
    "watch_mode.limits.answer_gates",
    "watch_mode.limits.cost_cap_usd",
    // `off` lets an agent mark no item as being fixed: `fixes` is null (#4629).
    "watch_mode.limits.fixes",
    // As in [`UNSET_IN_STATUS`] (#4454); `get_queue_shows_each_form_of_a_queued_release` in the
    // server's tests covers them.
    "runner_status.releases[].queued",
    "runner_status.pause.until_conductor",
];

/// The fields that the delayed step of [`EPSILON_SLOW`] doesn't have: it is a script, which shows
/// no progress, and has no history to give a p95.
pub const UNSET_IN_DELAY: [&str; 3] = [
    "items[].delayed_step.last_change_at",
    "items[].delayed_step.last_change_secs",
    "items[].delayed_step.p95_secs",
];

/// The runner fields that only [`pause`] sets, for the same check of outputs
/// taken without one.
pub const UNSET_WITHOUT_PAUSE: &[&str] = &[
    "runner.outside_runner",
    "runner.pause",
    "runner.pool_processes",
    "runner.pools_set_live",
    "runner.queue_stopped_at",
    "runner.stop_requested_at",
];

/// A seeded queue.
pub struct QueueFixture {
    /// What each ID shows as in a golden file.
    pub names: IdNames,
    /// Every item as it was seeded, in queue order.
    pub rows: Vec<QueueItem>,
    items: BTreeMap<String, String>,
}

impl QueueFixture {
    /// The ID of the item `label` (`alpha#3`).
    pub fn item(&self, label: &str) -> &str {
        self.items
            .get(label)
            .unwrap_or_else(|| panic!("the fixture has no queue item {label}"))
    }
}

struct Seeder<'a> {
    conn: &'a Connection,
    /// The time the fixture is seeded at.
    now: DateTime<Utc>,
    names: IdNames,
    rows: Vec<QueueItem>,
    items: BTreeMap<String, String>,
}

impl Seeder<'_> {
    /// A new ULID that shows as `<{name}>`.
    fn id(&mut self, name: &str) -> String {
        let id = crate::new_id();
        self.names.insert(id.clone(), format!("<{name}>"));
        id
    }

    fn repo(&mut self, slug: &str) -> Repo {
        let id = self.id(&format!("repo {slug}"));
        // Never created: nothing the golden tests call needs the checkout.
        let path = format!("/nonexistent/queue-contract/{slug}");
        insert_test_repo(self.conn, &id, slug, &path);
        RepoManager::new(self.conn, &Config::default())
            .get_by_id(&id)
            .unwrap()
    }

    fn ticket(&mut self, repo: &Repo, source_type: &str, n: &str) -> Ticket {
        let mut input = make_ticket(n, &format!("{} ticket {n}", repo.slug));
        input.source_type = source_type.to_string();
        input.url = format!("https://example.test/{}/issues/{n}", repo.slug);
        let syncer = TicketSyncer::new(self.conn);
        syncer.upsert_tickets(&repo.id, &[input]).unwrap();
        let ticket = syncer.get_by_source_id(&repo.id, n).unwrap();
        self.names
            .insert(ticket.id.clone(), format!("<ticket {}#{n}>", repo.slug));
        ticket
    }

    /// Queue a new ticket `n` of `repo` onto `base`, then make its `pending` item what `change`
    /// says. Items keep the order they are added in. What the item's state depends on (its runs,
    /// their steps and gates, its worktree) has to be there already.
    fn item(
        &mut self,
        repo: &Repo,
        n: &str,
        base: &str,
        change: impl Fn(&mut QueueItem),
    ) -> String {
        let ticket = self.ticket(repo, "github", n);
        let label = format!("{}#{n}", repo.slug);
        let id = crate::new_id();
        queue::insert_item_in_state_at(
            self.conn, &id, &repo.id, &ticket.id, base, self.now, change,
        )
        .unwrap();
        self.rows.push(queue::get_item(self.conn, &id).unwrap());
        self.names.insert(id.clone(), format!("<item {label}>"));
        self.items.insert(label, id.clone());
        id
    }

    /// A run of `workflow`, shown as `<{what} {label}>`. A live one holds its lease for hours, so
    /// nothing reaps it.
    fn run(&mut self, what: &str, label: &str, workflow: &str, status: &str) -> String {
        let id = self.id(&format!("{what} {label}"));
        let error = (status == "failed").then_some("the run failed");
        insert_test_wf_run(self.conn, &id, workflow, status, error);
        if matches!(status, "running" | "waiting") {
            let lease_until = self.now + chrono::Duration::hours(AHEAD_HOURS);
            self.conn
                .execute(
                    "UPDATE workflow_runs SET lease_until = ?2 WHERE id = ?1",
                    rusqlite::params![id, lease_until.format("%Y-%m-%d %H:%M:%S").to_string()],
                )
                .unwrap();
        }
        id
    }

    /// A step `name` at which run `run_id` of `label` failed.
    fn failed_step(&mut self, label: &str, run_id: &str, name: &str) {
        let id = self.id(&format!("failed step {label}"));
        insert_test_wf_step(
            self.conn,
            &id,
            run_id,
            name,
            "script",
            "failed",
            1,
            "2026-01-01T00:00:00Z",
            None,
            Some("boom"),
        );
    }

    /// A `human_review` gate with a prompt in run `run_id` of `label`: open, or with `answered`
    /// approved while the run still waits.
    fn gate(&mut self, label: &str, run_id: &str, answered: bool) {
        let id = self.id(&format!("gate {label}"));
        let at = "2026-01-01T01:00:00Z";
        insert_test_pushback_gate(
            self.conn,
            &id,
            run_id,
            2,
            "2026-01-01T00:30:00Z",
            if answered { "completed" } else { "waiting" },
            answered.then_some("alice"),
            answered.then_some(at),
            None,
        );
        self.conn
            .execute(
                "UPDATE workflow_run_steps SET gate_prompt = 'Check it, then approve.', \
                 ended_at = ?2 WHERE id = ?1",
                rusqlite::params![id, answered.then_some(at)],
            )
            .unwrap();
    }

    fn worktree(&mut self, repo: &Repo, n: &str) -> String {
        let id = self.id(&format!("worktree {}#{n}", repo.slug));
        let slug = format!("feat-{n}");
        let path = format!("/nonexistent/queue-contract/{}-{slug}", repo.slug);
        insert_test_worktree(self.conn, &id, &repo.id, &slug, &path);
        id
    }

    /// The ticket ID of the item `item_id`.
    fn ticket_of(&self, item_id: &str) -> String {
        queue::get_item(self.conn, item_id).unwrap().ticket_id
    }
}

/// Fill the empty database `conn` with the fixture, seeded at [`t0`](super::t0). Like
/// [`insert_test_wf_run`], it leaves foreign keys off on `conn`.
pub fn seed(conn: &Connection) -> QueueFixture {
    seed_at(conn, super::t0())
}

/// [`seed`] at `now`. A test whose code under test reads the real clock seeds at that clock: the
/// fixture's leases, holds and marks end [`AHEAD_HOURS`] later, so a slow test or a clock set back
/// by seconds doesn't change what it shows.
pub fn seed_at(conn: &Connection, now: DateTime<Utc>) -> QueueFixture {
    let fixture = seed_items_at(conn, now);

    let answered = queue::get_item(conn, fixture.item(ANSWERED)).unwrap();
    let run = answered.workflow_run_id.unwrap();
    queue::suspend_for_place_at(conn, &run, &PoolKey::new(AGENT_POOL), "implement", now);

    // PID 1 is always alive, and the lease outlasts a slow test.
    let ahead = chrono::Duration::hours(AHEAD_HOURS);
    queue::seed_runner_at(conn, 1, "test-build", ahead, now);
    queue::seed_usage_hold(conn, now + ahead, "the 5-hour window is at 93%");
    queue::seed_runner_error(conn, "could not list merged PRs");
    queue::seed_releases(conn, vec![release()]);
    let held = format!("{MERGING} is merging");
    queue::seed_start_hold_at(conn, fixture.item(APPROVED), MERGE_PHASE, &held, now);
    fixture
}

/// The release of [`READY_HELD_BY_USAGE`]'s base, as the runner found it (#3819).
fn release() -> QueueRelease {
    QueueRelease {
        repo: "alpha".into(),
        version: "9.9".into(),
        state: "release PR #99 is open".into(),
        shipped: false,
        ready: false,
        open_issues: vec!["#4 Ticket 4".into(), "#98 Not queued yet".into()],
        not_queued: vec!["#98 Not queued yet".into()],
        waiting: vec![BLOCKED.into()],
        queued: None,
    }
}

/// The items of [`seed`], at [`t0`](super::t0). No runner is live.
pub fn seed_items(conn: &Connection) -> QueueFixture {
    seed_items_at(conn, super::t0())
}

/// [`seed_items`] at `now`.
pub fn seed_items_at(conn: &Connection, now: DateTime<Utc>) -> QueueFixture {
    let mut s = Seeder {
        conn,
        now,
        names: IdNames::new(),
        rows: Vec::new(),
        items: BTreeMap::new(),
    };
    let failed = seed_alpha(&mut s);
    seed_others(&mut s, &failed);

    QueueFixture {
        names: s.names,
        rows: s.rows,
        items: s.items,
    }
}

/// `alpha`: one item in every state. Returns the ID of [`FAILED`].
fn seed_alpha(s: &mut Seeder<'_>) -> String {
    let conn = s.conn;
    let now = s.now;
    let now_text = now.to_rfc3339();
    let ahead = (now + chrono::Duration::hours(AHEAD_HOURS)).to_rfc3339();
    let alpha = s.repo("alpha");
    let main = "main";

    s.item(&alpha, "1", main, |item| {
        item.check = Some(check(CheckState::Due));
    });

    let check_run = s.run("check run", BLOCKED, queue::CHECK_WORKFLOW, "completed");
    let blocked = s.item(&alpha, "2", main, |item| {
        item.check = Some(ItemCheck {
            run_id: some(&check_run),
            ..check(CheckState::Passed)
        });
    });
    let blocker = s.ticket(&alpha, "jira", "PROJ-7");
    insert_blocks_edge(conn, &blocker.id, &s.ticket_of(&blocked));

    s.item(&alpha, "3", main, |item| {
        item.state = QueueState::Ready;
    });
    s.item(&alpha, "4", "release/9.9", |item| {
        item.state = QueueState::Ready;
    });

    let run = s.run("run", RUNNING, "ticket-to-pr", "running");
    let worktree = s.worktree(&alpha, "5");
    s.item(&alpha, "5", main, |item| {
        item.state = QueueState::Running;
        item.workflow_run_id = some(&run);
        item.worktree_id = some(&worktree);
        item.hold_ended = some("alpha#14 failed");
    });

    for (n, label, answered) in [("6", GATED, false), ("7", ANSWERED, true)] {
        let run = s.run("run", label, "ticket-to-pr", "waiting");
        s.gate(label, &run, answered);
        let worktree = s.worktree(&alpha, n);
        s.item(&alpha, n, main, |item| {
            // An answered gate leaves the item `running` at the runner's next poll.
            item.state = if answered {
                QueueState::Running
            } else {
                QueueState::Gated
            };
            item.workflow_run_id = some(&run);
            item.worktree_id = some(&worktree);
        });
    }

    let approved = s.item(&alpha, "8", main, |item| {
        item.state = QueueState::Approved;
        item.pr_number = Some(108);
    });
    let approved_ticket = s.ticket_of(&approved);
    s.item(&alpha, "9", main, |item| {
        item.state = QueueState::Approved;
        item.pr_number = Some(109);
        item.sign_off = Some(SignOff::Given);
        item.hold = Some(ItemHold {
            item_id: approved.clone(),
            ticket_id: approved_ticket.clone(),
        });
    });

    let merge_run = s.run("merge run", MERGING, "verify-and-merge", "running");
    // Its `prepare-merge` run is kept while it merges (#4217).
    let prepare_run = s.run("prepare run", MERGING, "prepare-merge", "completed");
    let merging = s.item(&alpha, "10", main, |item| {
        item.state = QueueState::Merging;
        item.pr_number = Some(110);
        item.merge_run_id = some(&merge_run);
        item.prepare_run_id = some(&prepare_run);
    });

    let merge_run = s.run("merge run", MERGE_GATED, "verify-and-merge", "waiting");
    // Only a run whose definition can take a moved base gives the merge lane up at its gate.
    let template = crate::workflow_template::get_embedded_template("verify-and-merge").unwrap();
    let def = crate::workflow::parse_workflow_str(&template.body, "<test>").unwrap();
    conn.execute(
        "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
        [&merge_run, &serde_json::to_string(&def).unwrap()],
    )
    .unwrap();
    let step = s.id(&format!("merge-gate step {MERGE_GATED}"));
    insert_test_step_output(
        conn,
        &step,
        &merge_run,
        "merge-gate",
        "script",
        1,
        "2026-01-01T00:00:00Z",
        "[]",
        r#"{"asked_sign_off": "true", "shown_criteria": "[\"one\", \"two\"]"}"#,
    );
    s.gate(MERGE_GATED, &merge_run, false);
    s.item(&alpha, "11", main, |item| {
        item.state = QueueState::Merging;
        item.pr_number = Some(111);
        item.merge_run_id = some(&merge_run);
    });

    s.item(&alpha, "12", main, |item| {
        item.state = QueueState::Merged;
        item.pr_number = Some(112);
    });
    let run = s.run("run", CLOSED, "ticket-to-pr", "completed");
    s.item(&alpha, "13", main, |item| {
        item.state = QueueState::Closed;
        item.workflow_run_id = some(&run);
        item.already_fixed = Some(already_fixed(&run));
    });

    let run = s.run("run", FAILED, "ticket-to-pr", "failed");
    s.failed_step(FAILED, &run, "verify");
    let worktree = s.worktree(&alpha, "14");
    let failed = s.item(&alpha, "14", main, |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Run);
        item.parked_reason = some("failed at verify: boom");
        item.workflow_run_id = some(&run);
        item.worktree_id = some(&worktree);
        item.pr_number = Some(114);
    });

    for (n, label, reason, sign_off) in [
        ("15", MERGE_FAILED, "not merged: a check failed", None),
        (
            "16",
            SIGN_OFF,
            "not merged: the review was a comment",
            Some(SignOff::Needed),
        ),
    ] {
        let run = s.run("merge run", label, "verify-and-merge", "failed");
        let worktree = s.worktree(&alpha, n);
        let prepare = s.run("prepare run", label, "prepare-merge", "completed");
        let pr = 100 + n.parse::<i64>().unwrap();
        s.item(&alpha, n, main, |item| {
            item.state = QueueState::Parked;
            item.parked_from = Some(ParkedFrom::Merge);
            item.parked_reason = some(reason);
            item.sign_off = sign_off;
            item.merge_run_id = some(&run);
            item.prepare_run_id = some(&prepare);
            item.worktree_id = some(&worktree);
            item.pr_number = Some(pr);
        });
    }

    let dependent = s.item(&alpha, "17", main, |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Dependency);
        item.parked_reason = Some(format!("waiting on {FAILED}"));
        item.parked_on = some(&failed);
    });
    insert_blocks_edge(conn, &s.ticket_of(&failed), &s.ticket_of(&dependent));

    let run = s.run("run", ALREADY_FIXED, "ticket-to-pr", "completed");
    s.item(&alpha, "18", main, |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Run);
        item.parked_reason = some("already fixed on main by abc1234");
        item.workflow_run_id = some(&run);
        item.already_fixed = Some(already_fixed(&run));
    });

    let check_run = s.run("check run", NOT_READY, queue::CHECK_WORKFLOW, "completed");
    let questions = "Which repos does this cover?\nIs a migration allowed?";
    let verdict = StoredVerdict {
        fingerprint: "f1".repeat(32),
        verdict: Verdict::NotReady,
        questions: some(questions),
        run_id: some(&check_run),
        checked_at: now_text.clone(),
    };
    let ticket = s.ticket(&alpha, "github", "19");
    upsert_verdict(conn, &ticket.id, &verdict).unwrap();
    s.item(&alpha, "19", main, |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Run);
        item.parked_reason = some("not ready: Which repos does this cover?");
        item.check = Some(ItemCheck {
            note: some("the ticket couldn't be read again"),
            ..check_of(CheckState::Held, &verdict)
        });
    });

    s.item(&alpha, "20", main, |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Merge);
        item.parked_reason = Some(format!("{MERGE_HOLD_PREFIX}QA merges this PR"));
        item.pr_number = Some(120);
    });

    let run = s.run("run", BEING_FIXED, "ticket-to-pr", "failed");
    s.item(&alpha, "21", main, |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Run);
        item.parked_reason = some("failed at build: boom");
        item.workflow_run_id = some(&run);
        item.being_fixed = Some(BeingFixed {
            note: "fixing the build by hand".to_string(),
            since: now_text.clone(),
            until: ahead.clone(),
        });
    });

    let run = s.run("run", RETRY_AFTER, "ticket-to-pr", "failed");
    s.failed_step(RETRY_AFTER, &run, "verify");
    let worktree = s.worktree(&alpha, "22");
    let merging_ticket = s.ticket_of(&merging);
    s.item(&alpha, "22", main, |item| {
        item.workflow_run_id = some(&run);
        item.worktree_id = some(&worktree);
        item.resume_from_step = some("verify");
        item.after = Some(RetryAfter {
            item_id: merging.clone(),
            ticket_id: merging_ticket.clone(),
            action: RetryAction::Resume,
        });
    });

    for n in UNQUEUED {
        s.ticket(&alpha, "github", n);
    }
    failed
}

/// `beta`, `gamma`, `delta` and `epsilon`: the repos whose items give the other outcomes of
/// `queue wait`.
fn seed_others(s: &mut Seeder<'_>, failed: &str) {
    let beta = s.repo("beta");
    let run = s.run("run", BETA_FAILED, "ticket-to-pr", "failed");
    s.item(&beta, "1", "main", |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Run);
        item.parked_reason = some("failed at plan: boom");
        item.workflow_run_id = some(&run);
    });

    let gamma = s.repo("gamma");
    let run = s.run("run", GAMMA_RUNNING, "ticket-to-pr", "running");
    let running = s.item(&gamma, "1", "main", |item| {
        item.state = QueueState::Running;
        item.workflow_run_id = some(&run);
    });
    let running_ticket = s.ticket_of(&running);
    s.item(&gamma, "2", "main", |item| {
        item.after = Some(RetryAfter {
            item_id: running.clone(),
            ticket_id: running_ticket.clone(),
            action: RetryAction::StartOver,
        });
    });

    let delta = s.repo("delta");
    let dependent = s.item(&delta, "1", "main", |item| {
        item.state = QueueState::Parked;
        item.parked_from = Some(ParkedFrom::Dependency);
        item.parked_reason = Some(format!("waiting on {FAILED}"));
        item.parked_on = some(failed);
    });
    insert_blocks_edge(s.conn, &s.ticket_of(failed), &s.ticket_of(&dependent));

    let epsilon = s.repo("epsilon");
    let run = s.run("run", EPSILON_SLOW, "ticket-to-pr", "running");
    let step = s.id(&format!("slow step {EPSILON_SLOW}"));
    insert_test_wf_step(
        s.conn,
        &step,
        &run,
        "verify",
        "script",
        "running",
        1,
        // A day before `t0()`, so it is slow then too.
        "2025-12-31T00:00:00Z",
        None,
        None,
    );
    s.item(&epsilon, "1", "main", |item| {
        item.state = QueueState::Running;
        item.workflow_run_id = some(&run);
    });
}

/// `value` with the parts of each `delayed_step` in it that grow with time replaced (#4003), for
/// the golden files.
pub fn mask_delays(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(mask_delays).collect(),
        Value::Object(fields) => {
            let mut masked = serde_json::Map::new();
            for (key, value) in fields {
                let mut value = mask_delays(value);
                if key == "delayed_step" && value.is_object() {
                    value["elapsed_secs"] = 0.into();
                    let text = value["description"].as_str().unwrap_or_default();
                    let masked = mask_minutes_so_far(text)
                        .unwrap_or_else(|| panic!("no time so far in {text:?}"));
                    value["description"] = masked.into();
                }
                // `display.detail` repeats a delayed step's line (#4264), with the same time so far.
                if key == "display" && value.is_object() {
                    if let Some(masked) = value["detail"].as_str().and_then(mask_minutes_so_far) {
                        value["detail"] = masked.into();
                    }
                }
                masked.insert(key.clone(), value);
            }
            Value::Object(masked)
        }
        other => other.clone(),
    }
}

/// `"verify 512211.4 min, limit 45 min …"` → `"verify <n> min, limit 45 min …"`: the minutes a
/// step has run so far depend on the clock. `None` when the text has no such time.
fn mask_minutes_so_far(text: &str) -> Option<String> {
    let (so_far, why) = text.split_once(" min, ")?;
    let (step, minutes) = so_far.rsplit_once(' ')?;
    if minutes == "<n>" {
        // Already masked.
        return Some(text.to_string());
    }
    minutes.parse::<f64>().ok()?;
    Some(format!("{step} <n> min, {why}"))
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

/// A check in `state` that says nothing else.
pub fn check(state: CheckState) -> ItemCheck {
    ItemCheck {
        state,
        note: None,
        run_id: None,
        fingerprint: None,
        verdict: None,
        questions: None,
        checked_at: None,
        settling_until: None,
    }
}

/// A check in `state` that shows the answer `verdict`, with no note.
pub fn check_of(state: CheckState, verdict: &StoredVerdict) -> ItemCheck {
    ItemCheck {
        run_id: verdict.run_id.clone(),
        fingerprint: Some(verdict.fingerprint.clone()),
        verdict: Some(verdict.verdict),
        questions: verdict.questions.clone(),
        checked_at: Some(verdict.checked_at.clone()),
        ..check(state)
    }
}

/// The answer that `check` shows: the inverse of [`check_of`]. Panics when it shows none.
pub fn verdict_of(check: &ItemCheck) -> StoredVerdict {
    StoredVerdict {
        fingerprint: check.fingerprint.clone().unwrap(),
        verdict: check.verdict.unwrap(),
        questions: check.questions.clone(),
        run_id: check.run_id.clone(),
        checked_at: check.checked_at.clone().unwrap(),
    }
}

/// What run `run_id` found.
fn already_fixed(run_id: &str) -> AlreadyFixed {
    AlreadyFixed {
        run_id: run_id.to_string(),
        base: "main".to_string(),
        fixed_by: some("abc1234"),
        comment_url: some("https://example.test/alpha/issues/13#comment-1"),
    }
}

/// Hold item `item_id` as the runner holds a ticket found ready but edited during its check
/// (#4220): parked by its check, settling until `until` (RFC 3339).
pub fn mark_settling(conn: &Connection, item_id: &str, until: &str) {
    mark_settling_at(conn, item_id, until, super::t0());
}

/// [`mark_settling`], as the runner holds it at `now`.
pub fn mark_settling_at(conn: &Connection, item_id: &str, until: &str, now: DateTime<Utc>) {
    queue::park_item(
        conn,
        item_id,
        "changed while it was being checked",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    queue::edit_item_at(conn, item_id, now, |item| {
        item.check = Some(check(CheckState::Held));
    })
    .unwrap();
    crate::queue::store::Stores::on(conn)
        .unwrap()
        .update(item_id, now, |item| {
            let mut record = item.payload.check.take().unwrap_or_default();
            record.edited_during_check = true;
            record.settling_until = Some(until.to_string());
            item.payload.check = Some(record);
            Ok(())
        })
        .unwrap();
}

/// Put [`RUNNING`] at an open gate of a run that its ticket run called, as no golden shows
/// (#4147). Returns the called run's ID and the gate's step ID.
pub fn child_gate(conn: &Connection, fixture: &QueueFixture) -> (String, String) {
    let item = queue::get_item(conn, fixture.item(RUNNING)).unwrap();
    let (run, step) = (crate::new_id(), crate::new_id());
    insert_test_wf_run(conn, &run, "iterate-pr", "waiting", None);
    conn.execute(
        "UPDATE workflow_runs SET parent_workflow_run_id = ?2 WHERE id = ?1",
        [&run, &item.workflow_run_id.unwrap()],
    )
    .unwrap();
    insert_test_pushback_gate(
        conn,
        &step,
        &run,
        1,
        "2026-01-01T00:30:00Z",
        "waiting",
        None,
        None,
        None,
    );
    queue::set_state(conn, &item.id, QueueState::Gated, None).unwrap();
    (run, step)
}

/// The run ID and step ID of every `waiting_gate` in `value`, at any depth. Panics when one lacks
/// either: they are what answers a gate.
pub fn waiting_gates(value: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    match value {
        Value::Array(items) => found.extend(items.iter().flat_map(waiting_gates)),
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "waiting_gate" && !value.is_null() {
                    let id = |name: &str| match value[name].as_str() {
                        Some(id) if !id.is_empty() => id.to_string(),
                        _ => panic!("a waiting gate has no {name}: {value}"),
                    };
                    found.push((id("run_id"), id("step_id")));
                }
                found.extend(waiting_gates(value));
            }
        }
        _ => {}
    }
    found
}

/// Assert that `value`, a queue seeded with [`seed`] and [`child_gate`], has its three waiting
/// gates with the IDs that answer them: [`GATED`]'s, [`MERGE_GATED`]'s and `in_child`.
pub fn assert_gates_can_be_answered(
    surface: &str,
    value: &Value,
    fixture: &QueueFixture,
    in_child: &(String, String),
) {
    let gates = waiting_gates(value);
    assert_eq!(gates.len(), 3, "{surface}: {gates:?}");
    assert!(gates.contains(in_child), "{surface}: {gates:?}");
    for label in [GATED, MERGE_GATED] {
        let step = format!("<gate {label}>");
        assert!(
            gates
                .iter()
                .any(|(_, id)| fixture.names.get(id) == Some(&step)),
            "{surface} has no gate of {label}: {gates:?}"
        );
    }
}

/// Leave the runner record as a runner that exited does: no process holds the claim.
pub fn stop_runner(conn: &Connection) {
    stop_runner_at(conn, super::t0());
}

/// [`stop_runner`], with the runner exiting at `now`.
pub fn stop_runner_at(conn: &Connection, now: DateTime<Utc>) {
    queue::stop_seeded_runner_at(conn, now);
}

/// The merge lane [`MERGING`] holds.
const MERGE_LANE: &str = "merge:alpha/main";

/// The sizes a runner with two agent slots records, and that of the agents set live to one for
/// two hours.
fn size_pools(conn: &Connection, now: DateTime<Utc>) {
    let sizes = [(AGENT_POOL, 2), ("check", 1), ("merge:*", 1)];
    let until = now + chrono::Duration::hours(2);
    queue::pool_store(conn, &sizes)
        .set_capacity(&PoolKey::new(AGENT_POOL), 1, Some(until), now)
        .unwrap();
}

/// The fixture's variant for `queue pool` (#4038): the agents' pool has a live size, a holder
/// ([`RUNNING`]'s run) and a waiter ([`ANSWERED`]'s), and [`MERGING`] holds its merge lane.
pub fn pools(conn: &Connection, fixture: &QueueFixture) {
    pools_at(conn, fixture, super::t0());
}

/// [`pools`] at `now`.
pub fn pools_at(conn: &Connection, fixture: &QueueFixture, now: DateTime<Utc>) {
    size_pools(conn, now);
    let store = queue::pool_store(conn, &[]);
    let lease = chrono::Duration::hours(AHEAD_HOURS);
    // A run names its ticket only when it is linked to one, as the queue's runs are.
    let run = |label: &str| {
        let item = queue::get_item(conn, fixture.item(label)).unwrap();
        let run = item.workflow_run_id.unwrap();
        conn.execute(
            "UPDATE workflow_runs SET ticket_id = ?2 WHERE id = ?1",
            [&run, &item.ticket_id],
        )
        .unwrap();
        Holder::run(run, "implement")
    };
    let agent = PoolKey::new(AGENT_POOL);
    let merging = Holder::queue_item(fixture.item(MERGING), MERGE_PHASE);
    for (pool, holder) in [(&agent, run(RUNNING)), (&PoolKey::new(MERGE_LANE), merging)] {
        let place = store.acquire(pool, &holder, 0, lease, now).unwrap();
        assert!(place.is_some(), "the pool {pool} is full");
    }
    assert!(store.join(&agent, &run(ANSWERED), 0, None, now).unwrap());
}

/// [`APPROVED`] prepares its PR (#4217), and its `prepare-merge` run waits in the agents' line,
/// as no golden shows (#4264). Returns the item's id and the run's.
///
/// It joins the line at `now`.
pub fn prepare_waiter_at(
    conn: &Connection,
    fixture: &QueueFixture,
    now: DateTime<Utc>,
) -> (String, String) {
    let item = fixture.item(APPROVED).to_string();
    let run = "01PREPAREWAITER".to_string();
    insert_test_wf_run(conn, &run, "prepare-merge", "waiting", None);
    queue::set_state(conn, &item, QueueState::Preparing, None).unwrap();
    queue::set_prepare_run(conn, &item, Some(&run)).unwrap();
    let agent = PoolKey::new(AGENT_POOL);
    let waiter = Holder::run(&run, "rebase");
    let joined = queue::pool_store(conn, &[]).join(&agent, &waiter, 0, None, now);
    assert!(
        joined.unwrap(),
        "the prepare run didn't join the agents' line"
    );
    (item, run)
}

/// The fixture's paused variant: a queue pause with a reason and an end, a pool size set live,
/// a command with a pool place (`queue pool run`), a runner asked to stop, and a process that
/// serves the runs started outside the queue.
pub fn pause(conn: &Connection) {
    pause_at(conn, super::t0());
}

/// [`pause`] at `now`.
pub fn pause_at(conn: &Connection, now: DateTime<Utc>) {
    let request = queue::PauseRequest {
        reason: Some("cutting a release".into()),
        for_: Some("2h".into()),
        let_merges_finish: false,
        ..Default::default()
    };
    queue::pause_queue(conn, &request, now).unwrap();
    size_pools(conn, now);
    let simulator = PoolKey::new("simulator");
    let process = Holder::process("01PROCESS", "ui-test.sh (pid 4242)");
    queue::fill_pool_at(conn, &simulator, &process, now);
    queue::runner::request_stop_at(conn, now).unwrap();
    let lease = chrono::Duration::hours(AHEAD_HOURS);
    queue::seed_outside_server_at(conn, 1, "test-build", lease, now);
}

/// A pause with both of conductor's options (#3911): it leaves out a ticket and pauses the runs
/// under way. It replaces the one of [`pause`].
/// It pauses at `now`.
pub fn pause_except_at(conn: &Connection, now: DateTime<Utc>) {
    let request = queue::PauseRequest {
        reason: Some("one ticket first".into()),
        in_flight: true,
        except: vec![READY.into()],
        ..Default::default()
    };
    queue::pause_queue(conn, &request, now).unwrap();
}

/// Assignments set live (#4086): `review-pr` runs started outside the queue use the agents' pool
/// for two hours, and those in `alpha` none.
pub fn assignments(conn: &Connection) {
    assignments_at(conn, super::t0());
}

/// [`assignments`] at `now`.
pub fn assignments_at(conn: &Connection, now: DateTime<Utc>) {
    use queue::assignments::{assign, AssignRequest, RunsChoice};
    for (pool, repo, for_) in [("agent", None, Some("2h")), ("none", Some("alpha"), None)] {
        let request = AssignRequest {
            workflow: "review-pr".to_string(),
            pool: pool.to_string(),
            repo: repo.map(str::to_string),
            runs: Some(RunsChoice::Outside),
            capacity: None,
            for_: for_.map(str::to_string),
        };
        assign(conn, &crate::config::QueueConfig::default(), &request, now).unwrap();
    }
}

/// One `queue.item_parked` notification, as the runner asks its host for it.
pub struct ParkScenario {
    /// The golden file's name.
    pub golden: &'static str,
    pub item: QueueItem,
    pub kind: PersonRequestKind,
    pub run_id: Option<String>,
    pub failed_step: Option<&'static str>,
    pub dependents: Vec<String>,
    /// The PR URL the notification has to name.
    pub pr_url: Option<String>,
}

impl ParkScenario {
    pub fn reason(&self) -> &str {
        self.item.parked_reason.as_deref().unwrap()
    }
}

/// The `queue.item_parked` scenarios: a failure with a PR, a failed step and dependents, a
/// sign-off, and an already-fixed ticket.
pub fn park_scenarios(conn: &Connection, fixture: &QueueFixture) -> Vec<ParkScenario> {
    let item = |label: &str| queue::get_item(conn, fixture.item(label)).unwrap();
    let pr_url = |n: i64| Some(format!("https://github.com/test/repo/pull/{n}"));
    let (failed, sign_off, fixed) = (item(FAILED), item(SIGN_OFF), item(ALREADY_FIXED));
    vec![
        ParkScenario {
            golden: "item-parked-failed",
            run_id: failed.workflow_run_id.clone(),
            item: failed,
            kind: PersonRequestKind::Failed,
            failed_step: Some("verify"),
            dependents: vec![DEPENDENT.into(), DELTA_DEPENDENT.into()],
            pr_url: pr_url(114),
        },
        ParkScenario {
            golden: "item-parked-sign-off",
            run_id: sign_off.merge_run_id.clone(),
            item: sign_off,
            kind: PersonRequestKind::MergeSignOff { criteria_count: 0 },
            failed_step: None,
            dependents: vec![],
            pr_url: pr_url(116),
        },
        ParkScenario {
            golden: "item-parked-already-fixed",
            run_id: fixed.workflow_run_id.clone(),
            item: fixed,
            kind: PersonRequestKind::AlreadyFixed,
            failed_step: None,
            dependents: vec![],
            pr_url: None,
        },
    ]
}

/// The `queue.empty` scenario: the queue once nothing of it is left to run.
pub fn empty_summary() -> QueueEmptySummary {
    let labels = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    QueueEmptySummary {
        merged: 2,
        closed: 1,
        parked: 5,
        cancelled: 1,
        parked_tickets: labels(&[FAILED, MERGE_FAILED, SIGN_OFF, DEPENDENT, ALREADY_FIXED]),
        buckets: ParkedBuckets {
            failed: labels(&[FAILED, MERGE_FAILED]),
            needs_sign_off: labels(&[SIGN_OFF]),
            waiting: labels(&[DEPENDENT]),
            already_fixed: labels(&[ALREADY_FIXED]),
        },
        dedup_key: "queue-contract".into(),
    }
}

/// A shell hook on every `queue.*` event that keeps what it receives.
pub struct HookCapture {
    dir: tempfile::TempDir,
    /// A config with the hook.
    pub config: Config,
}

impl HookCapture {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("event").display().to_string();
        let mut config = Config::default();
        config.notify.hooks = vec![HookConfig {
            on: "queue.*".into(),
            // Renamed into place, so a reader never sees half an event.
            run: Some(format!(
                "env | grep '^RUNKON_NOTIFY_' > '{out}.tmp' && mv '{out}.tmp' '{out}'"
            )),
            timeout_ms: Some(30_000),
            ..Default::default()
        }];
        HookCapture { dir, config }
    }

    fn out(&self) -> PathBuf {
        self.dir.path().join("event")
    }

    /// The `RUNKON_NOTIFY_*` variables of the event that just fired, as a JSON object. Every
    /// value has to be one line. Waits for the hook, and panics when it doesn't run.
    pub fn take(&self) -> Value {
        let out = self.out();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !out.exists() {
            assert!(Instant::now() < deadline, "the notification hook never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
        let text = std::fs::read_to_string(&out).unwrap();
        std::fs::remove_file(&out).unwrap();
        let fields = text
            .lines()
            .map(|line| {
                let (name, value) = line
                    .split_once('=')
                    .unwrap_or_else(|| panic!("not one line per variable: {line:?}"));
                (name.to_string(), Value::String(value.to_string()))
            })
            .collect();
        Value::Object(fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{park_kind_at, ParkKind};
    use crate::test_helpers::{create_test_conn, t0};
    use crate::waits::{ResourceWait, Wait};

    #[test]
    fn the_fixture_has_every_state_the_queue_shows() {
        let conn = create_test_conn();
        let fixture = seed(&conn);
        let items = queue::list_items(&conn).unwrap();
        assert_eq!(items.len(), fixture.items.len());

        for state in [
            QueueState::Pending,
            QueueState::Ready,
            QueueState::Running,
            QueueState::Gated,
            QueueState::Approved,
            QueueState::Merging,
            QueueState::Merged,
            QueueState::Closed,
            QueueState::Parked,
        ] {
            assert!(items.iter().any(|i| i.state == state), "no {state} item");
        }
        for (label, kind) in [
            (FAILED, ParkKind::Failed),
            (MERGE_FAILED, ParkKind::Failed),
            (SIGN_OFF, ParkKind::SignOff),
            (DEPENDENT, ParkKind::Waiting),
            (ALREADY_FIXED, ParkKind::AlreadyFixed),
            (BEING_FIXED, ParkKind::BeingFixed),
            (NOT_READY, ParkKind::NotReady),
            (HELD_FOR_PERSON, ParkKind::Held),
        ] {
            let item = items.iter().find(|i| i.label() == label).unwrap();
            assert_eq!(park_kind_at(item, t0()), Some(kind), "{label}");
        }
    }

    #[test]
    fn the_fixture_has_every_kind_of_wait_it_is_meant_to() {
        let conn = create_test_conn();
        let fixture = seed(&conn);
        let entries = queue::snapshot_at(&conn, &Config::default(), t0()).unwrap();
        let entry = |label: &str| {
            entries
                .iter()
                .find(|e| e.item.id == fixture.item(label))
                .unwrap()
        };
        let resource = |label: &str| match &entry(label).wait {
            Some(Wait::Resource(r)) => r.clone(),
            other => panic!("{label} waits on {other:?}"),
        };

        assert_eq!(entry(BLOCKED).waiting_on.len(), 1);
        assert_eq!(
            entry(READY).waiting_for_merge.as_ref().unwrap().source_id,
            "10"
        );
        assert!(matches!(
            resource(READY_HELD_BY_USAGE),
            ResourceWait::Usage { .. }
        ));
        assert_eq!(
            resource(APPROVED),
            ResourceWait::StartHeld {
                reason: "alpha#10 is merging".into()
            }
        );
        for label in [GATED, MERGE_GATED] {
            assert!(entry(label).waiting_gate.is_some(), "{label}");
        }
        assert!(entry(ANSWERED).waiting_gate.is_none());
        assert!(entry(ANSWERED).waiting_for_slot.is_some());
        assert!(entry(MERGE_HELD_AFTER).waiting_after.as_ref().unwrap().hold);
        assert!(!entry(RETRY_AFTER).waiting_after.as_ref().unwrap().hold);
        assert!(entry(BEING_FIXED).item.being_fixed_at(t0()).is_some());
        assert_eq!(entry(FAILED).retry.as_ref().unwrap().options.len(), 2);
        let delayed: Vec<String> = entries
            .iter()
            .filter(|e| e.delayed_step.is_some())
            .map(|e| e.item.label())
            .collect();
        assert_eq!(delayed, [EPSILON_SLOW]);
    }
}

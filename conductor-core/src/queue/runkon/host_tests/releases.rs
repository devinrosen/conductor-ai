//! Items that wait for a release to ship (`queue add --after-release`, #3819), the release watch
//! that starts them, its alerts, and the hold of an item whose pipeline base needs a newer
//! conductor.

use super::*;
use crate::queue::readiness::{snapshot, StatusEntry};
use crate::queue::release_wait::QueueRelease;
use crate::queue::runkon::item::AfterRelease;
use crate::queue::runner::runner_status_with;

const RELEASE_READY: &str = "queue.release_ready";
const RELEASE_STARTED: &str = "queue.release_started";
const NEEDS_CONDUCTOR: &str = "queue.needs_conductor";

fn issue(number: &str, title: &str, open: bool) -> MilestoneIssue {
    MilestoneIssue {
        number: number.into(),
        title: title.into(),
        open,
    }
}

impl Fixture {
    /// Queue ticket `n` of alpha into `base`, waiting for release `after` to ship, as `queue add
    /// --after-release <after>` stores it.
    fn add_after_release(&self, n: usize, base: &str, after: &str) {
        self.add("alpha", &n.to_string(), base, None);
        self.edit(n, |p| {
            p.after_release = Some(AfterRelease {
                version: after.into(),
                shipped: false,
                open_at_ship: Vec::new(),
            })
        });
    }

    fn set_release_pr(&self, version: &str, pr: ReleasePr) {
        self.fake().release_prs.insert(version.into(), pr);
    }

    /// Ship release `version`: its PR merged, and its tag is on the default branch.
    fn ship(&self, version: &str) {
        self.set_release_pr(version, ReleasePr::Merged(100));
        let mut fake = self.fake();
        fake.tags_on_default
            .insert(format!("v{version}"), format!("sha-{version}"));
    }

    fn set_milestone(&self, title: &str, issues: Vec<MilestoneIssue>) {
        self.fake().milestones.insert(title.into(), issues);
    }

    /// Let the release watch, which runs at most once a minute, run again, and settle.
    fn watch_again(&self) {
        self.advance(60);
        self.settle();
    }

    /// Item `label` as `queue status` shows it.
    fn entry_of(&self, label: &str) -> StatusEntry {
        snapshot(&self.conn, &self.config)
            .unwrap()
            .into_iter()
            .find(|e| e.item.label() == label)
            .unwrap()
    }

    /// The releases `queue status` shows.
    fn releases(&self) -> Vec<QueueRelease> {
        runner_status_with(&self.conn, self.now.get(), &|_| true)
            .unwrap()
            .releases
    }

    fn release(&self, version: &str) -> QueueRelease {
        self.releases()
            .into_iter()
            .find(|r| r.version == version)
            .unwrap_or_else(|| panic!("release {version} isn't watched"))
    }

    fn ensured(&self) -> Vec<String> {
        self.fake().ensured.clone()
    }

    fn has_run(&self, label: &str) -> bool {
        self.item_of(label).workflow_run_id.is_some()
    }
}

// ---------------------------------------------------------------------------------------
// Waiting, and the start once the release shipped
// ---------------------------------------------------------------------------------------

#[test]
fn items_added_after_an_unshipped_release_wait_and_queue_status_names_the_release() {
    let f = Fixture::new(0);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.set_release_pr("0.30.0", ReleasePr::Open(12));
    f.settle();
    assert_eq!(f.runs(), 0);
    assert!(f.ensured().is_empty(), "nothing is cut before it ships");
    let entry = f.entry_of("alpha#1");
    assert_eq!(entry.item.state, QueueState::Pending);
    assert!(
        crate::queue::item_left_to_run(&entry.item, chrono::Utc::now()),
        "`queue wait` counts an item that waits for a release as left to run"
    );
    assert_eq!(
        entry.waiting_for_release.as_deref(),
        Some("release/0.30.0 to ship: release PR #12 is open")
    );
    let waits = crate::queue::display::waits_on(&entry).unwrap();
    assert!(
        waits.starts_with("waiting for release/0.30.0 to ship"),
        "{waits}"
    );
    let json = crate::queue::QueueStatusItem::from(&entry);
    assert_eq!(
        json.waiting_for_release.as_deref(),
        Some("release/0.30.0 to ship: release PR #12 is open")
    );
    let release = f.release("0.30.0");
    assert!(!release.shipped);
    assert_eq!(release.waiting, ["alpha#1"]);

    // Merged without its tag: it says which tag it waits for.
    f.set_release_pr("0.30.0", ReleasePr::Merged(12));
    f.watch_again();
    assert_eq!(f.runs(), 0);
    assert_eq!(
        f.entry_of("alpha#1").waiting_for_release.as_deref(),
        Some("release/0.30.0 to ship: release PR #12 merged, waiting for tag v0.30.0 on main")
    );

    // A release PR closed without merging keeps it waiting.
    f.set_release_pr("0.30.0", ReleasePr::ClosedUnmerged(12));
    f.watch_again();
    assert_eq!(f.runs(), 0);
    assert!(f
        .entry_of("alpha#1")
        .waiting_for_release
        .unwrap()
        .contains("closed without merging; still waiting"));
}

#[test]
fn once_the_release_ships_the_branch_is_created_and_the_first_item_starts_from_it() {
    let f = Fixture::new(0);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.add_after_release(2, "release/0.30.1", "0.30.0");
    f.set_release_pr("0.30.0", ReleasePr::Open(12));
    f.settle();
    assert_eq!(f.runs(), 0);

    f.ship("0.30.0");
    f.watch_again();
    // Created once for both items, from the default branch.
    assert_eq!(f.ensured(), ["release/0.30.1"]);
    let launches = f.launches_of(DEFAULT_WORKFLOW);
    assert_eq!(launches.len(), 1, "one slot");
    assert_eq!(
        launches[0].item,
        f.item(1).id,
        "the first item starts first"
    );
    assert_eq!(f.item(1).base_branch, "release/0.30.1");
    assert!(f.item(1).after_release.unwrap().shipped);
    assert!(f.entry_of("alpha#2").waiting_for_release.is_none());
}

#[test]
fn an_existing_branch_with_the_shipped_release_is_taken_and_its_items_start() {
    let f = Fixture::new(0);
    f.fake()
        .existing_branches
        .insert("release/0.30.1".into(), BranchOutcome::Accepted);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.ship("0.30.0");
    f.settle();
    assert_eq!(f.ensured(), ["release/0.30.1"]);
    assert!(f.has_run("alpha#1"));
}

#[test]
fn an_existing_branch_that_lacks_the_shipped_release_parks_its_items_with_the_reason() {
    let f = Fixture::new(0);
    f.fake().existing_branches.insert(
        "release/0.30.1".into(),
        BranchOutcome::Lacks {
            head: "0123456789abcdef".into(),
        },
    );
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.ship("0.30.0");
    f.settle();
    assert_eq!(f.runs(), 0);
    assert_eq!(f.state(1), QueueState::Parked);
    let reason = f.reason(1);
    assert!(
        reason.contains("release/0.30.1 exists but lacks the shipped release v0.30.0")
            && reason.contains("merge origin/main into it"),
        "{reason}"
    );
}

#[test]
fn two_releases_can_be_queued_behind_a_third() {
    let f = Fixture::with_slots(2, 0);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.add_after_release(2, "release/0.30.2", "0.30.1");
    f.settle();
    assert_eq!(f.runs(), 0);

    f.ship("0.30.0");
    f.watch_again();
    assert_eq!(f.ensured(), ["release/0.30.1"]);
    assert!(f.has_run("alpha#1"));
    assert!(!f.has_run("alpha#2"), "0.30.1 hasn't shipped");
    assert!(f
        .entry_of("alpha#2")
        .waiting_for_release
        .unwrap()
        .starts_with("release/0.30.1 to ship"));

    f.ship("0.30.1");
    f.watch_again();
    assert_eq!(f.ensured(), ["release/0.30.1", "release/0.30.2"]);
    assert!(f.has_run("alpha#2"));
}

#[test]
fn items_that_wait_for_a_release_dont_hold_up_other_repos_or_bases() {
    let f = Fixture::with_slots(3, 0);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.add("alpha", "2", "main", None);
    f.add_beta();
    f.settle();
    assert!(!f.has_run("alpha#1"));
    assert!(f.has_run("alpha#2"), "another base of the same repo");
    assert!(f.has_run("beta#1"), "another repo");
}

// ---------------------------------------------------------------------------------------
// The alerts
// ---------------------------------------------------------------------------------------

#[test]
fn a_release_that_ships_with_open_issues_doesnt_hold_the_next_one_and_the_warning_names_them() {
    let f = Fixture::new(0);
    f.set_milestone(
        "0.30.0",
        vec![issue("7", "an umbrella", true), issue("8", "done", false)],
    );
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.ship("0.30.0");
    f.settle();
    assert!(f.has_run("alpha#1"), "shipping is the person's decision");
    assert_eq!(f.notices(RELEASE_STARTED), 1);
    assert_eq!(
        f.raw(1).payload.after_release.unwrap().open_at_ship,
        ["#7 an umbrella"]
    );
    let open = ["#7 an umbrella".to_string()];
    let event = crate::notify::queue::release_started_event(&crate::notify::ReleaseStartedArgs {
        repo_slug: "alpha",
        version: "0.30.0",
        branch: "release/0.30.1",
        open_issues: &open,
    });
    assert!(event.body.contains("#7 an umbrella"), "{}", event.body);
    assert_eq!(event.fields["open_issues"], "#7 an umbrella");
}

#[test]
fn a_release_shipped_with_no_open_issue_starts_its_next_items_without_a_warning() {
    let f = Fixture::new(0);
    f.set_milestone("0.30.0", vec![issue("8", "done", false)]);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.ship("0.30.0");
    f.settle();
    assert!(f.has_run("alpha#1"));
    assert_eq!(f.notices(RELEASE_STARTED), 0);
}

#[test]
fn the_ready_alert_fires_when_the_last_open_issue_closes_even_with_other_items_waiting() {
    let f = Fixture::new(0);
    // The current release's work, and the next release's, which waits for it.
    f.add("alpha", "1", "release/0.30.0", None);
    f.add_after_release(2, "release/0.30.1", "0.30.0");
    f.set_milestone("0.30.0", vec![issue("1", "ticket 1", true)]);
    f.settle();
    assert_eq!(f.notices(RELEASE_READY), 0);
    assert!(!f.release("0.30.0").ready);
    assert_eq!(f.release("0.30.0").open_issues, ["#1 ticket 1"]);

    f.set_milestone("0.30.0", vec![issue("1", "ticket 1", false)]);
    f.watch_again();
    assert_eq!(f.notices(RELEASE_READY), 1, "the queue isn't empty");
    assert!(f.release("0.30.0").ready);
    f.watch_again();
    assert_eq!(f.notices(RELEASE_READY), 1, "announced once");

    // A ticket added to the milestone afterwards: no longer ready, and named as not queued.
    f.set_milestone(
        "0.30.0",
        vec![issue("1", "ticket 1", false), issue("3", "late", true)],
    );
    f.watch_again();
    let release = f.release("0.30.0");
    assert!(!release.ready);
    assert_eq!(release.not_queued, ["#3 late"]);
    assert_eq!(f.notices(RELEASE_READY), 1);

    // Once it closes too, the release is announced again.
    f.set_milestone(
        "0.30.0",
        vec![issue("1", "ticket 1", false), issue("3", "late", false)],
    );
    f.watch_again();
    assert_eq!(f.notices(RELEASE_READY), 2);
}

#[test]
fn a_shipped_release_is_no_longer_watched_for_readiness() {
    let f = Fixture::new(0);
    f.add("alpha", "1", "release/0.30.0", None);
    f.set_milestone("0.30.0", vec![issue("1", "ticket 1", true)]);
    f.ship("0.30.0");
    f.settle();
    f.watch_again();
    assert!(f.releases().iter().all(|r| r.version != "0.30.0"));
    assert_eq!(f.notices(RELEASE_READY), 0);
}

#[test]
fn a_queued_ticket_moved_to_another_milestone_is_flagged_and_not_moved() {
    let f = Fixture::new(0);
    f.add_after_release(1, "release/0.30.1", "0.30.0");
    f.conn
        .execute(
            "UPDATE tickets SET raw_json = '{\"milestone\": {\"title\": \"0.31.0\"}}' \
             WHERE source_id = '1'",
            [],
        )
        .unwrap();
    f.set_milestone("0.30.1", vec![issue("5", "another", true)]);
    f.settle();
    let item = f.item(1);
    assert_eq!(item.milestone_mismatch.as_deref(), Some("0.31.0"));
    assert_eq!(item.base_branch, "release/0.30.1", "not moved");
    let json = crate::queue::QueueStatusItem::from(&f.entry_of("alpha#1"));
    assert_eq!(json.milestone_mismatch.as_deref(), Some("0.31.0"));

    // Back in its milestone, the flag goes.
    f.set_milestone(
        "0.30.1",
        vec![issue("5", "another", true), issue("1", "ticket 1", true)],
    );
    f.watch_again();
    assert_eq!(f.item(1).milestone_mismatch, None);
}

// ---------------------------------------------------------------------------------------
// A pipeline base that needs a newer conductor
// ---------------------------------------------------------------------------------------

#[test]
fn an_item_whose_base_needs_a_newer_conductor_waits_and_starts_after_queue_run_on_that_version() {
    let mut f = Fixture::new(1);
    f.fake().base_needs = Some(BaseNeeds {
        base_version: "999.0.0".into(),
        min_conductor: "999.0.0".into(),
    });
    f.settle();
    assert_eq!(f.runs(), 0);
    let entry = f.entry_of("alpha#1");
    let install = entry.needs_conductor.clone().unwrap();
    assert!(
        install.starts_with("install conductor 999.0.0, then `conductor queue run`"),
        "{install}"
    );
    assert!(crate::queue::display::waits_on(&entry)
        .unwrap()
        .contains("install conductor 999.0.0"));
    assert_eq!(f.notices(NEEDS_CONDUCTOR), 1);
    f.watch_again();
    assert_eq!(f.notices(NEEDS_CONDUCTOR), 1, "announced once");

    // That conductor is installed, and the runner started again with `queue run`.
    f.fake().base_needs = Some(BaseNeeds {
        base_version: "999.0.0".into(),
        min_conductor: crate::build_info::VERSION.into(),
    });
    f.restart();
    f.settle();
    assert_eq!(f.runs(), 1);
    assert!(f.entry_of("alpha#1").needs_conductor.is_none());
}

#[test]
fn the_pipeline_base_is_read_once_per_window_and_again_after_it() {
    let f = Fixture::new(1);
    // The base needs a newer conductor, so the item stays unstarted and the base stays watched.
    f.fake().base_needs = Some(BaseNeeds {
        base_version: "999.0.0".into(),
        min_conductor: "999.0.0".into(),
    });
    f.settle();
    let first = f.fake().base_needs_reads;
    assert!(first >= 1);
    f.watch_again();
    f.watch_again();
    assert_eq!(f.fake().base_needs_reads, first, "reused within the window");

    f.advance(601);
    f.settle();
    f.watch_again();
    assert!(f.fake().base_needs_reads > first, "read again after it");
}

#[test]
fn a_failed_read_of_the_pipeline_base_is_not_retried_within_the_window() {
    let f = Fixture::new(1);
    f.fake().base_needs = Some(BaseNeeds {
        base_version: "999.0.0".into(),
        min_conductor: "999.0.0".into(),
    });
    f.settle();
    // The cached read expires, and the next one fails.
    f.fake().base_needs_fails = true;
    f.advance(601);
    f.watch_again();
    let reads = f.fake().base_needs_reads;
    f.watch_again();
    f.watch_again();
    assert_eq!(
        f.fake().base_needs_reads,
        reads,
        "no retry within the window"
    );
    assert!(f.entry_of("alpha#1").needs_conductor.is_none());
}

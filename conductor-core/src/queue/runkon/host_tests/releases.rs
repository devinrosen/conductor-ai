//! Items that wait for a release to ship (`queue add --after-release`, #3819), the release watch
//! that starts them, its alerts, and the hold of an item whose pipeline base needs a newer
//! conductor.

use super::*;
use crate::queue::readiness::{snapshot, StatusEntry};
use crate::queue::release_wait::{ready_key, Milestone, MilestoneIssue, QueueRelease};
use crate::queue::runkon::item::AfterRelease;
use crate::queue::runkon::release_watch::RELEASE_WATCH_AFTER_DONE_SECS;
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
    pub(super) fn add_after_release(&self, n: usize, base: &str, after: &str) {
        self.add("alpha", &n.to_string(), base, None);
        self.edit(n, |p| {
            p.after_release = Some(AfterRelease {
                version: after.into(),
                shipped: false,
                open_at_ship: Vec::new(),
                shipped_at: None,
            })
        });
    }

    pub(super) fn set_release_pr(&self, version: &str, pr: ReleasePr) {
        self.fake().release_prs.insert(version.into(), pr);
    }

    /// Ship release `version`: its PR merged, and its tag is on the default branch.
    pub(super) fn ship(&self, version: &str) {
        self.ship_with_tag(version, &format!("v{version}"));
    }

    /// Ship release `version` with tag `tag` on the default branch, its PR merged (#4476).
    fn ship_with_tag(&self, version: &str, tag: &str) {
        self.set_release_pr(version, ReleasePr::Merged(100));
        let mut fake = self.fake();
        fake.tags_on_default
            .insert(tag.to_string(), format!("sha-{version}"));
    }

    pub(super) fn set_milestone(&self, title: &str, issues: Vec<MilestoneIssue>) {
        self.fake().milestones.insert(
            title.into(),
            Milestone {
                closed: false,
                issues,
            },
        );
    }

    /// The milestone `title` is closed, with `issues`.
    fn set_closed_milestone(&self, title: &str, issues: Vec<MilestoneIssue>) {
        self.fake().milestones.insert(
            title.into(),
            Milestone {
                closed: true,
                issues,
            },
        );
    }

    /// Item `n` merged now, as the queue stores a merge.
    pub(super) fn merged_now(&self, n: usize) {
        let now = self.now.get();
        self.change(n, |item| {
            item.park = None;
            item.after = None;
            item.phase = PhaseState::Done {
                closed_by_person: false,
                at: now,
            };
            Ok(Vec::new())
        });
    }

    /// The calls of the release watch so far (#4478).
    fn release_calls(&self) -> Vec<String> {
        self.fake().release_calls.clone()
    }

    /// Let the release watch, which runs at most once a minute, run again, and settle.
    pub(super) fn watch_again(&self) {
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
    pub(super) fn releases(&self) -> Vec<QueueRelease> {
        runner_status_with(&self.conn, self.now.get(), &|_| true)
            .unwrap()
            .releases
    }

    pub(super) fn release(&self, version: &str) -> QueueRelease {
        self.releases()
            .into_iter()
            .find(|r| r.version == version)
            .unwrap_or_else(|| panic!("release {version} isn't watched"))
    }

    fn ensured(&self) -> Vec<String> {
        self.fake().ensured.clone()
    }

    pub(super) fn has_run(&self, label: &str) -> bool {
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
    let before = f.now.get();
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
    // When the runner saw it ship, at one of the polls since (#4700).
    for n in [1, 2] {
        let shipped_at = f.item(n).after_release.unwrap().shipped_at;
        assert!(
            shipped_at.is_some_and(|at| at > before && at <= f.now.get()),
            "{shipped_at:?}"
        );
    }
}

#[test]
fn a_release_ships_with_the_tag_that_release_tag_names_and_its_items_start() {
    let f = Fixture::new(0);
    f.pipeline_toml("[release]\ntag = \"runkon-flow-v{version}\"\n");
    f.add_after_release(1, "release/0.27.0", "0.26.0-alpha");
    // Merged, and tagged `v<version>` only, which isn't this repo's tag.
    f.ship_with_tag("0.26.0-alpha", "v0.26.0-alpha");
    f.settle();
    assert_eq!(f.runs(), 0);
    assert!(f.ensured().is_empty(), "nothing is cut before it ships");
    assert!(f
        .release_calls()
        .contains(&"tag_on_default runkon-flow-v0.26.0-alpha".to_string()));
    let release = f.release("0.26.0-alpha");
    assert!(!release.shipped);
    assert_eq!(
        release.state,
        "release PR #100 merged, waiting for tag runkon-flow-v0.26.0-alpha on main"
    );

    // Its own tag on the default branch: shipped, the branch is cut and the item starts.
    f.ship_with_tag("0.26.0-alpha", "runkon-flow-v0.26.0-alpha");
    f.watch_again();
    assert_eq!(f.ensured(), ["release/0.27.0"]);
    assert!(f.has_run("alpha#1"));
    assert!(f.item(1).after_release.unwrap().shipped);
    // And its line leaves `queue status`.
    f.watch_again();
    assert!(f.releases().iter().all(|r| r.version != "0.26.0-alpha"));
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
fn a_release_queued_behind_a_queued_release_starts_only_once_that_one_ships() {
    let f = Fixture::with_slots(2, 0);
    // 0.2.0 isn't on origin yet: its own items wait for 0.1.0 (#4742).
    f.fake().unknown_releases.insert("0.2.0".into());
    f.add_after_release(1, "release/0.2.0", "0.1.0");
    f.add_after_release(2, "release/0.3.0", "0.2.0");
    f.settle();
    assert_eq!(f.runs(), 0);
    assert!(f.ensured().is_empty());

    // 0.1.0 ships: 0.2.0's branch is cut and its item starts, 0.3.0's still waits.
    f.ship("0.1.0");
    f.watch_again();
    assert_eq!(f.ensured(), ["release/0.2.0"]);
    assert!(f.has_run("alpha#1"));
    assert!(!f.has_run("alpha#2"), "0.2.0 hasn't shipped");
    let entry = f.entry_of("alpha#2");
    assert_eq!(entry.item.state, QueueState::Pending);
    let waiting = entry.waiting_for_release.unwrap_or_default();
    assert!(waiting.starts_with("release/0.2.0 to ship"), "{waiting}");
    assert!(!f.item(2).after_release.unwrap().shipped);

    // 0.2.0 ships: release/0.3.0 is cut then, from the default branch it shipped to, and
    // 0.3.0's item starts on it.
    f.fake().unknown_releases.clear();
    f.ship("0.2.0");
    f.watch_again();
    assert_eq!(f.ensured(), ["release/0.2.0", "release/0.3.0"]);
    assert!(f.has_run("alpha#2"));
    assert_eq!(f.item(2).base_branch, "release/0.3.0");
    assert!(f.item(2).after_release.unwrap().shipped);
}

#[test]
fn the_release_watch_doesnt_ask_origin_about_a_release_the_queue_goes_into() {
    let f = Fixture::new(0);
    f.fake().unknown_releases.insert("0.2.0".into());
    f.add_after_release(1, "release/0.2.0", "0.1.0");
    f.add_after_release(2, "release/0.3.0", "0.2.0");
    f.settle();
    let probes = f.fake().known_probes.clone();
    assert!(!probes.contains(&"0.2.0".to_string()), "{probes:?}");

    // Once 0.2.0's item is gone, nothing in the queue goes into it, and origin is asked.
    f.remove(1);
    f.watch_again();
    assert!(f.fake().known_probes.contains(&"0.2.0".to_string()));
}

#[test]
fn queue_status_says_nothing_goes_into_a_release_whose_items_were_removed() {
    let f = Fixture::new(0);
    f.fake().unknown_releases.insert("0.2.0".into());
    f.add_after_release(1, "release/0.2.0", "0.1.0");
    f.add_after_release(2, "release/0.3.0", "0.2.0");
    f.settle();
    // While 0.2.0's own item is queued, it is waited for as usual.
    assert_eq!(
        f.entry_of("alpha#2").waiting_for_release.as_deref(),
        Some("release/0.2.0 to ship: no release PR from release/0.2.0 into main yet")
    );

    f.remove(1);
    f.watch_again();
    let orphaned = "release/0.2.0 to ship: nothing in the queue goes into release/0.2.0 any \
                    more, and origin has neither release/0.2.0 nor tag v0.2.0";
    let entry = f.entry_of("alpha#2");
    assert_eq!(entry.item.state, QueueState::Pending);
    assert_eq!(entry.waiting_for_release.as_deref(), Some(orphaned));
    assert_eq!(
        crate::queue::display::waits_on(&entry).as_deref(),
        Some(format!("waiting for {orphaned}").as_str())
    );
    assert_eq!(
        f.release("0.2.0").state,
        "nothing in the queue goes into release/0.2.0 any more, and origin has neither \
         release/0.2.0 nor tag v0.2.0"
    );
    assert_eq!(f.runs(), 0);
    assert!(f.ensured().is_empty());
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

// ---------------------------------------------------------------------------------------
// Which releases are watched, and the heartbeat while GitHub is slow (#4478)
// ---------------------------------------------------------------------------------------

#[test]
fn a_long_history_of_finished_releases_costs_no_release_call_at_a_start() {
    let mut f = Fixture::new(0);
    // 60 releases, each with its items merged before the runner started.
    for n in 1..=60 {
        f.add("alpha", &n.to_string(), &format!("release/0.{n}.0"), None);
        f.merged_now(n);
        f.set_release_pr(&format!("0.{n}.0"), ReleasePr::Merged(n as i64));
    }
    f.advance(3600);
    f.settle();
    f.watch_again();
    assert_eq!(f.release_calls(), Vec::<String>::new(), "the first start");
    assert!(f.releases().is_empty());

    f.restart();
    f.settle();
    f.watch_again();
    assert_eq!(f.release_calls(), Vec::<String>::new(), "the second start");
    assert_eq!(f.notices(RELEASE_READY), 0);
}

#[test]
fn a_second_start_makes_no_more_release_calls_than_the_first() {
    let mut f = Fixture::new(0);
    for n in 1..=20 {
        f.add("alpha", &n.to_string(), &format!("release/0.{n}.0"), None);
        f.merged_now(n);
    }
    // A shipped release whose item is still unfinished: checked once, and then remembered.
    f.add("alpha", "30", "release/0.30.0", None);
    f.ship("0.30.0");
    f.settle();
    f.watch_again();
    let first = f.release_calls();
    assert_eq!(
        first,
        [
            "release_pr 0.30.0",
            "tag_on_default v0.30.0",
            "milestone 0.30.0"
        ]
    );

    f.restart();
    f.fake().release_calls.clear();
    f.settle();
    f.watch_again();
    let second = f.release_calls();
    assert!(second.len() <= first.len(), "{second:?}");
    assert!(
        second.is_empty(),
        "the shipped release is read from the store: {second:?}"
    );
}

#[test]
fn a_release_that_never_gets_its_tag_isnt_checked_again_once_its_items_finished_long_ago() {
    let mut f = Fixture::new(0);
    f.poll();
    // Its PR merged, but tag v0.30.0 never comes; its milestone keeps an open issue.
    f.add("alpha", "1", "release/0.30.0", None);
    f.merged_now(1);
    f.set_release_pr("0.30.0", ReleasePr::Merged(12));
    f.set_milestone("0.30.0", vec![issue("9", "an umbrella", true)]);
    f.watch_again();
    assert!(
        f.release_calls().contains(&"release_pr 0.30.0".to_string()),
        "watched for a while after its last item finished"
    );

    f.advance(RELEASE_WATCH_AFTER_DONE_SECS);
    f.watch_again();
    let calls = f.release_calls();
    f.watch_again();
    f.watch_again();
    assert_eq!(f.release_calls(), calls, "not checked again");
    assert!(f.releases().iter().all(|r| r.version != "0.30.0"));

    f.restart();
    f.settle();
    f.watch_again();
    assert_eq!(f.release_calls(), calls, "nor after a restart");
}

#[test]
fn the_heartbeat_stays_fresh_while_a_release_check_takes_longer_than_the_lease() {
    let f = Fixture::new(0);
    f.add("alpha", "1", "release/0.30.0", None);
    f.set_release_pr("0.30.0", ReleasePr::Open(12));
    // GitHub doesn't answer.
    f.launcher.set_release_gate(true);
    f.poll();
    assert_eq!(f.release_calls(), ["release_pr 0.30.0"]);
    // Longer than the runner's 60 s lease.
    for _ in 0..3 {
        f.advance(40);
        f.poll();
        let status = runner_status_with(&f.conn, f.now.get(), &|_| true).unwrap();
        assert!(status.running, "{status:?}");
        let heartbeat: chrono::DateTime<chrono::Utc> =
            status.heartbeat_at.unwrap().parse().unwrap();
        assert!(
            f.now.get() - heartbeat < Duration::seconds(5),
            "{heartbeat}"
        );
    }
    assert!(f.releases().is_empty(), "nothing found yet");

    f.launcher.set_release_gate(false);
    f.wait_for_cleanup();
    f.poll();
    assert_eq!(f.release("0.30.0").state, "release PR #12 is open");
}

#[test]
fn no_ready_alert_for_a_release_that_finished_before_the_runner_started() {
    let mut f = Fixture::new(0);
    f.add("alpha", "1", "release/0.29.0", None);
    f.merged_now(1);
    f.set_milestone("0.29.0", vec![issue("1", "ticket 1", false)]);
    f.set_release_pr("0.29.0", ReleasePr::Open(12));
    // The next release's item waits for it, so it is watched.
    f.add_after_release(2, "release/0.29.1", "0.29.0");
    f.advance(60);
    f.restart();
    f.settle();
    assert!(f.release("0.29.0").ready, "ready, but in the past");
    assert_eq!(f.notices(RELEASE_READY), 0);

    // Its waiting item still starts once it ships.
    f.ship("0.29.0");
    f.watch_again();
    assert!(f.has_run("alpha#2"));
    assert_eq!(f.notices(RELEASE_READY), 0);
}

#[test]
fn the_ready_alert_is_sent_once_when_the_last_item_of_a_current_release_merges() {
    let f = Fixture::new(0);
    // Item 1 takes the one slot, so item 2 waits unstarted in the current release.
    f.add("alpha", "1", "main", None);
    f.add("alpha", "2", "release/0.30.0", None);
    f.settle();
    assert!(!f.has_run("alpha#2"));
    assert_eq!(f.notices(RELEASE_READY), 0);

    f.merged_now(2);
    f.watch_again();
    assert_eq!(f.notices(RELEASE_READY), 1);
    let calls = f.release_calls();
    f.watch_again();
    f.watch_again();
    assert_eq!(f.notices(RELEASE_READY), 1, "announced once");
    assert_eq!(f.release_calls(), calls, "no longer checked once announced");
}

#[test]
fn a_release_whose_milestone_is_closed_is_checked_once_after_its_items_finished() {
    let f = Fixture::new(0);
    f.poll();
    f.add("alpha", "1", "release/0.30.0", None);
    f.merged_now(1);
    f.set_closed_milestone("0.30.0", vec![issue("9", "left open", true)]);
    f.watch_again();
    assert_eq!(f.release_calls(), ["release_pr 0.30.0", "milestone 0.30.0"]);
    f.watch_again();
    f.watch_again();
    assert_eq!(f.release_calls(), ["release_pr 0.30.0", "milestone 0.30.0"]);
    assert_eq!(f.notices(RELEASE_READY), 0);
}

impl Fixture {
    /// The ready keys the runner last noted (#4748).
    fn ready_keys(&self) -> Vec<crate::queue::runner::ReadyKey> {
        crate::queue::runner::read_notes(&self.conn)
            .unwrap()
            .ready_keys
    }
}

#[test]
fn the_notes_keep_the_ready_key_of_a_ready_release_and_a_new_set_of_issues_changes_it() {
    let f = Fixture::new(0);
    f.add("alpha", "1", "release/0.30.0", None);
    f.add_after_release(2, "release/0.30.1", "0.30.0");
    f.set_milestone("0.30.0", vec![issue("1", "ticket 1", true)]);
    f.settle();
    assert!(f.ready_keys().is_empty(), "not ready yet");

    f.set_milestone("0.30.0", vec![issue("1", "ticket 1", false)]);
    f.watch_again();
    let keys = f.ready_keys();
    assert_eq!(keys.len(), 1);
    assert_eq!(
        (keys[0].repo.as_str(), keys[0].version.as_str()),
        ("alpha", "0.30.0")
    );
    let first = keys[0].key.clone();
    assert_eq!(
        first,
        ready_key(&keys[0].repo_id, "0.30.0", &["1".to_string()])
    );

    // An issue added and closed again: another set of issues, another key.
    f.set_milestone(
        "0.30.0",
        vec![issue("1", "ticket 1", false), issue("3", "late", true)],
    );
    f.watch_again();
    assert!(f.ready_keys().is_empty(), "no longer ready");
    f.set_milestone(
        "0.30.0",
        vec![issue("1", "ticket 1", false), issue("3", "late", false)],
    );
    f.watch_again();
    let second = f.ready_keys()[0].key.clone();
    assert_ne!(second, first);
}

#[test]
fn a_ready_release_in_the_past_has_its_ready_key_though_it_isnt_announced() {
    let mut f = Fixture::new(0);
    f.add("alpha", "1", "release/0.29.0", None);
    f.merged_now(1);
    f.set_milestone("0.29.0", vec![issue("1", "ticket 1", false)]);
    f.set_release_pr("0.29.0", ReleasePr::Open(12));
    f.add_after_release(2, "release/0.29.1", "0.29.0");
    f.advance(60);
    f.restart();
    f.settle();
    assert!(f.release("0.29.0").ready);
    assert_eq!(f.notices(RELEASE_READY), 0);
    let keys = f.ready_keys();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].version, "0.29.0");
}

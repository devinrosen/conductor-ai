//! The build of conductor of each base branch (#4752): the hold while it builds, the build a run
//! gets, which merges keep it, the park of a failed build and its retry.

use super::*;
use crate::queue::branch_build::{BaseHead, BuildFailure, BuildOutcome, BuildSpec};
use crate::waits::{ResourceWait, Wait};

/// What this repo's `verify.toml` has: `conductor = "cargo run -q --bin conductor --"`.
fn spec() -> BuildSpec {
    crate::queue::branch_build::spec_of_verify_toml(
        "conductor = \"cargo run -q --bin conductor --\"\n",
    )
    .unwrap()
}

fn binary(sha: &str) -> PathBuf {
    PathBuf::from(format!(
        "/home/.conductor/branch-builds/alpha/{sha}/conductor"
    ))
}

fn held(reason: &str) -> Option<Wait> {
    Some(Wait::Resource(ResourceWait::StartHeld {
        reason: reason.into(),
    }))
}

impl Fixture {
    /// `origin/main` is at `sha`, and its `verify.toml` has the key `conductor` (or not).
    fn main_at(&self, sha: &str, builds: bool) {
        self.fake().build_heads.insert(
            "main".into(),
            BaseHead {
                sha: sha.into(),
                spec: builds.then(spec),
            },
        );
    }

    /// The build of `sha` ends with its binary.
    fn built(&self, sha: &str) {
        self.launcher
            .build_ends
            .lock()
            .unwrap()
            .insert(sha.into(), BuildOutcome::Built(binary(sha)));
    }

    /// The build of `sha` fails.
    fn build_fails(&self, sha: &str) {
        self.launcher.build_ends.lock().unwrap().insert(
            sha.into(),
            BuildOutcome::Failed(BuildFailure {
                first_error: "error[E0425]: cannot find value `x` in this scope".into(),
                log: Some(PathBuf::from(format!(
                    "/home/.conductor/branch-builds/alpha/{sha}/build.log"
                ))),
            }),
        );
    }

    /// The next build of `sha` runs until it is told how it ends.
    fn still_builds(&self, sha: &str) {
        self.launcher.build_ends.lock().unwrap().remove(sha);
    }

    /// The commits of the builds started, in order.
    fn builds(&self) -> Vec<String> {
        self.fake()
            .builds
            .iter()
            .map(|(_, sha, _)| sha.clone())
            .collect()
    }

    /// The build run `run_id` was last started or resumed with.
    fn build_of_run(&self, run_id: &str) -> Option<PathBuf> {
        let fake = self.fake();
        let found = fake.run_builds.iter().rev().find(|(run, _)| run == run_id);
        found.and_then(|(_, build)| build.clone())
    }

    /// `files` changed from `from` to `to`.
    fn changed(&self, from: &str, to: &str, files: &[&str]) {
        self.fake().changed_files.insert(
            (from.into(), to.into()),
            files.iter().map(|f| f.to_string()).collect(),
        );
    }
}

/// A ticket whose scripts call a subcommand that its base branch has and the installed conductor
/// lacks: its run waits for the build of the base branch, starts with it, and the item merges,
/// with nothing set by hand. (The scripts' side, a build that answers a subcommand the installed
/// conductor lacks, or answers differently, is `test-pipeline-conductor.sh`.)
#[test]
fn an_item_waits_for_its_base_branchs_build_then_runs_with_it_and_merges() {
    let f = Fixture::new(1);
    f.main_at("a1", true);
    f.settle();
    assert_eq!(f.builds(), ["a1"]);
    assert_eq!(f.fake().builds[0].2, spec());
    assert_eq!(f.runs(), 0);
    assert_eq!(f.shown_wait(1), held("building conductor from main"));

    f.built("a1");
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.build_of_run(&f.run_of(1)), Some(binary("a1")));

    let merge = f.to_merging(1);
    assert_eq!(f.build_of_run(&merge), Some(binary("a1")));
    f.finish_merge(1);
    assert_eq!(f.builds(), ["a1"], "the merge built nothing more");
}

/// A build kept on disk for the head counts at once, after a restart too.
#[test]
fn a_build_kept_on_disk_for_the_head_is_used_without_building() {
    let f = Fixture::new(1);
    f.main_at("a1", true);
    f.fake()
        .disk_builds
        .insert("main".into(), ("a1".into(), binary("a1")));
    f.settle();
    assert!(f.builds().is_empty());
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.build_of_run(&f.run_of(1)), Some(binary("a1")));
}

/// alpha#2 waits for alpha#1; alpha#1 ran with the build of `a1` and merges, and `origin/main` is
/// then at `b2` with `files` changed since `a1`.
fn merge_changing(files: &[&str]) -> Fixture {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.main_at("a1", true);
    f.built("a1");
    f.to_merging(1);
    assert_eq!(f.builds(), ["a1"]);
    f.main_at("b2", true);
    f.changed("a1", "b2", files);
    f.finish_merge(1);
    f
}

#[test]
fn a_merge_of_only_pipeline_docs_github_or_markdown_files_starts_no_build() {
    let f = merge_changing(&[
        ".conductor/scripts/x.sh",
        "docs/a.md",
        ".github/w.yml",
        "README.md",
    ]);
    f.settle();
    assert_eq!(f.builds(), ["a1"], "the earlier build counts");
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.build_of_run(&f.run_of(2)), Some(binary("a1")));
}

#[test]
fn a_merge_that_also_changed_another_file_starts_a_build() {
    let f = merge_changing(&["docs/a.md", "conductor-core/src/lib.rs"]);
    f.settle();
    assert_eq!(f.builds(), ["a1", "b2"]);
    assert_eq!(f.runs(), 1, "alpha#2 waits");
    assert_eq!(f.shown_wait(2), held("building conductor from main"));
    f.built("b2");
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.build_of_run(&f.run_of(2)), Some(binary("b2")));
}

#[test]
fn a_repo_without_the_conductor_key_on_its_base_branch_never_gets_a_build() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.main_at("a1", false);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert_eq!(f.build_of_run(&f.run_of(1)), None);
    f.to_merging(1);
    f.main_at("b2", false);
    f.changed("a1", "b2", &["conductor-core/src/lib.rs"]);
    f.finish_merge(1);
    f.settle();
    assert_eq!(f.state(2), QueueState::Running);
    assert_eq!(f.build_of_run(&f.run_of(2)), None);
    assert!(f.builds().is_empty());
    // Nor does one whose origin has no such branch.
    let f = Fixture::new(1);
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    assert!(f.builds().is_empty());
}

#[test]
fn a_lane_that_never_builds_reads_its_head_less_often_than_one_that_does() {
    use crate::queue::runner::READINESS_EVERY;
    let every = READINESS_EVERY.as_secs() as i64;
    // No key on the branch: the head is read once, not each minute, yet a merge reads it at once.
    let f = Fixture::new(1);
    f.main_at("a1", false);
    f.settle();
    let after_first = f.fake().build_head_reads;
    assert!(after_first >= 1);
    f.advance(every + 1);
    f.poll();
    f.advance(every + 1);
    f.poll();
    assert_eq!(f.fake().build_head_reads, after_first);
    f.advance(every * 10);
    f.poll();
    assert_eq!(f.fake().build_head_reads, after_first + 1);
    // A lane with a key reads it each READINESS_EVERY.
    let f = Fixture::new(1);
    f.main_at("a1", true);
    f.built("a1");
    f.settle();
    let after_first = f.fake().build_head_reads;
    f.advance(every + 1);
    f.poll();
    assert_eq!(f.fake().build_head_reads, after_first + 1);
}

#[test]
fn a_failed_build_parks_one_item_holds_the_others_and_a_retry_builds_again() {
    let f = Fixture::with_slots(3, 3);
    f.main_at("a1abcdef", true);
    f.settle();
    assert_eq!(f.builds(), ["a1abcdef"]);
    f.build_fails("a1abcdef");
    f.settle();

    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(item.parked_from, Some(ParkedFrom::Run));
    assert_eq!(
        item.parked_reason.as_deref(),
        Some(
            "branch build of main at a1abcde failed: error[E0425]: cannot find value `x` in this \
             scope (log: /home/.conductor/branch-builds/alpha/a1abcdef/build.log)"
        )
    );
    assert_eq!(f.park_notices(1), 1);
    for n in [2, 3] {
        assert_eq!(f.state(n), QueueState::Ready, "alpha#{n}");
        assert_eq!(
            f.shown_wait(n),
            held("the build of main failed; waiting for alpha#1's retry"),
            "alpha#{n}"
        );
    }
    assert_eq!(f.runs(), 0);

    // The retry builds again, and everything waits for it.
    f.still_builds("a1abcdef");
    f.retry(1, RetryOption::StartOver);
    f.settle();
    assert_eq!(f.builds(), ["a1abcdef", "a1abcdef"]);
    assert_eq!(f.shown_wait(1), held("building conductor from main"));
    f.built("a1abcdef");
    f.settle();
    assert_eq!(f.runs(), 3);
    assert_eq!(f.park_notices(1), 1);
}

#[test]
fn a_failed_build_is_tried_again_when_the_parked_item_leaves_or_the_branch_moves() {
    let f = Fixture::with_slots(3, 2);
    f.main_at("a1", true);
    f.settle();
    f.build_fails("a1");
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    f.remove(1);
    f.settle();
    assert_eq!(f.builds(), ["a1", "a1"], "built again once alpha#1 left");
    // That one fails too, and parks alpha#2; a new commit on the branch builds again.
    f.settle();
    assert_eq!(f.state(2), QueueState::Parked);
    f.main_at("b2", true);
    f.wait(70);
    assert_eq!(f.builds(), ["a1", "a1", "b2"]);
}

#[test]
fn a_running_item_keeps_its_build_while_a_new_one_is_made() {
    let f = Fixture::with_slots(2, 2);
    f.block("alpha#1", "alpha#2");
    f.main_at("a1", true);
    f.built("a1");
    f.settle();
    let run = f.run_of(1);
    assert_eq!(f.build_of_run(&run), Some(binary("a1")));
    // The branch moves outside the queue, with code: the next read builds it.
    f.main_at("b2", true);
    f.changed("a1", "b2", &["src/main.rs"]);
    f.wait(70);
    assert_eq!(f.builds(), ["a1", "b2"]);
    assert_eq!(f.state(1), QueueState::Running, "it goes on");
    f.built("b2");
    f.settle();
    let prunes = f.fake().prunes.clone();
    let (base, keep) = prunes.last().expect("the new build prunes the old ones");
    assert_eq!(base, "main");
    assert!(keep.contains(&binary("b2")));
    assert!(
        keep.contains(&binary("a1")),
        "alpha#1 runs with it: {keep:?}"
    );
    assert_eq!(f.build_of_run(&run), Some(binary("a1")));
}

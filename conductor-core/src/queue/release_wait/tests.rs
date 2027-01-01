//! The rules of the release watch (#3819), and its live `git` calls against a local origin.

use std::path::{Path, PathBuf};

use super::*;
use crate::test_helpers::{bare_remote_with_commit, git_fixture, git_rev};

/// A bare origin with one commit on `main`, a clone that makes and pushes commits (`work`), and
/// the repo's checkout, which the live calls run in.
struct Origin {
    _dir: tempfile::TempDir,
    work: PathBuf,
    repo: Repo,
}

impl Origin {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bare = bare_remote_with_commit(dir.path(), "origin");
        git_fixture(dir.path(), &["clone", "-q", &bare, "work"]);
        git_fixture(dir.path(), &["clone", "-q", &bare, "checkout"]);
        let checkout = dir.path().join("checkout");
        let repo = Repo {
            id: "r1".into(),
            slug: "alpha".into(),
            local_path: checkout.to_string_lossy().into_owned(),
            remote_url: "https://github.com/test/repo.git".into(),
            default_branch: "main".into(),
            workspace_dir: String::new(),
            created_at: String::new(),
            model: None,
            allow_agent_issue_creation: false,
            runtime_overrides: None,
        };
        Origin {
            work: dir.path().join("work"),
            _dir: dir,
            repo,
        }
    }

    fn git(&self, args: &[&str]) {
        git_fixture(&self.work, args);
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        git_rev(&self.work, "HEAD")
    }

    /// Ship release `version` as a rebase-merged release PR does: a `release:` commit on `main`,
    /// then (as v0.31.0 was) one more commit, which the annotated tag is on.
    fn ship_tagged_one_commit_later(&self, version: &str) -> String {
        self.commit(&format!("release: {version}"));
        let tagged = self.commit("fix: the commit after the release commit");
        let tag = release_tag(DEFAULT_TAG_TEMPLATE, version);
        self.git(&["tag", "-a", &tag, "-m", &tag]);
        self.git(&["push", "-q", "origin", "main", &tag]);
        tagged
    }

    fn origin_head(&self, branch: &str) -> Option<String> {
        crate::queue::base_check::remote_head(Path::new(&self.repo.local_path), branch).unwrap()
    }
}

#[test]
fn a_release_has_shipped_only_once_its_pr_merged_and_its_tag_is_on_the_default_branch() {
    let state = |pr, tag: Option<&str>| ReleaseState {
        pr,
        tag: "v0.30.0".to_string(),
        tag_sha: tag.map(str::to_string),
    };
    let open = state(ReleasePr::Open(12), None);
    assert!(!open.shipped());
    assert_eq!(open.describe("0.30.0", "main"), "release PR #12 is open");

    // Some repos tag by hand: merged and not tagged is its own wait.
    let untagged = state(ReleasePr::Merged(12), None);
    assert!(!untagged.shipped());
    assert_eq!(
        untagged.describe("0.30.0", "main"),
        "release PR #12 merged, waiting for tag v0.30.0 on main"
    );

    // A release PR closed without merging keeps the items waiting, and says so.
    let closed = state(ReleasePr::ClosedUnmerged(12), Some("abc"));
    assert!(!closed.shipped());
    assert_eq!(
        closed.describe("0.30.0", "main"),
        "release PR #12 was closed without merging; still waiting"
    );

    // A tag without a merged PR isn't a shipped release either.
    assert!(!state(ReleasePr::None, Some("abc")).shipped());

    let shipped = state(ReleasePr::Merged(12), Some("abc"));
    assert!(shipped.shipped());
    assert_eq!(shipped.describe("0.30.0", "main"), "shipped");
}

#[test]
fn the_wait_for_a_tag_names_the_configured_tag() {
    let untagged = ReleaseState {
        pr: ReleasePr::Merged(12),
        tag: release_tag("runkon-flow-v{version}", "0.26.0-alpha"),
        tag_sha: None,
    };
    assert_eq!(
        untagged.describe("0.26.0-alpha", "main"),
        "release PR #12 merged, waiting for tag runkon-flow-v0.26.0-alpha on main"
    );
}

#[test]
fn the_tag_template_defaults_to_v_version_and_is_read_from_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    // No pipeline.toml: the tag is `v<version>`, as before.
    assert_eq!(release_tag_template(dir.path()).unwrap(), "v{version}");
    assert_eq!(
        release_tag(&release_tag_template(dir.path()).unwrap(), "0.30.0"),
        "v0.30.0"
    );
    std::fs::create_dir_all(dir.path().join(".conductor")).unwrap();
    let toml = dir.path().join(".conductor/pipeline.toml");
    // A `[release]` table without `tag`.
    std::fs::write(&toml, "[release]\nmerge_method = \"merge\"\n").unwrap();
    assert_eq!(release_tag_template(dir.path()).unwrap(), "v{version}");
    std::fs::write(&toml, "[release]\ntag = \"runkon-flow-v{version}\"\n").unwrap();
    assert_eq!(
        release_tag_template(dir.path()).unwrap(),
        "runkon-flow-v{version}"
    );
    std::fs::write(&toml, "[release]\ntag = \"runkon-flow\"\n").unwrap();
    let err = release_tag_template(dir.path()).unwrap_err().to_string();
    assert!(err.contains("[release] tag"), "{err}");
}

#[test]
fn the_release_pr_is_the_merged_one_and_a_forks_branch_of_that_name_is_left_out() {
    let prs = r#"[
        {"number": 9, "state": "CLOSED", "isCrossRepository": false},
        {"number": 11, "state": "MERGED", "isCrossRepository": true},
        {"number": 12, "state": "MERGED", "isCrossRepository": false},
        {"number": 13, "state": "OPEN", "isCrossRepository": false}
    ]"#;
    assert_eq!(parse_release_prs(prs).unwrap(), ReleasePr::Merged(12));
    let fork_only = r#"[{"number": 11, "state": "MERGED", "isCrossRepository": true}]"#;
    assert_eq!(parse_release_prs(fork_only).unwrap(), ReleasePr::None);
    let closed = r#"[{"number": 9, "state": "CLOSED", "isCrossRepository": false}]"#;
    assert_eq!(
        parse_release_prs(closed).unwrap(),
        ReleasePr::ClosedUnmerged(9)
    );
    assert_eq!(parse_release_prs("[]").unwrap(), ReleasePr::None);
}

#[test]
fn a_tag_on_a_later_commit_of_the_default_branch_counts_as_shipped() {
    let origin = Origin::new();
    let tagged = origin.ship_tagged_one_commit_later("0.30.0");
    assert_eq!(
        live_tag_on_default(&origin.repo, "v0.30.0").unwrap(),
        Some(tagged),
        "the tag is on the commit after the release commit, which is on main"
    );
    // A tag that origin doesn't have.
    assert_eq!(live_tag_on_default(&origin.repo, "v0.31.0").unwrap(), None);
}

#[test]
fn a_tag_that_is_on_another_branch_only_isnt_shipped() {
    let origin = Origin::new();
    origin.git(&["checkout", "-q", "-b", "side"]);
    origin.commit("release: 0.30.0 on a side branch");
    origin.git(&["tag", "v0.30.0"]);
    origin.git(&["push", "-q", "origin", "side", "v0.30.0"]);
    assert_eq!(live_tag_on_default(&origin.repo, "v0.30.0").unwrap(), None);
}

#[test]
fn the_next_branch_is_created_from_the_updated_default_branch_and_pushed() {
    let origin = Origin::new();
    let tagged = origin.ship_tagged_one_commit_later("0.30.0");
    assert_eq!(origin.origin_head("release/0.30.1"), None);
    assert_eq!(
        live_ensure_branch(&origin.repo, "release/0.30.1", &tagged).unwrap(),
        BranchOutcome::Created
    );
    assert_eq!(
        origin.origin_head("release/0.30.1"),
        Some(git_rev(&origin.work, "main")),
        "the new branch is origin's default branch, the shipped release included"
    );
    // Made again, as after a push that lost the race to `finish.sh`: it is taken as it is.
    assert_eq!(
        live_ensure_branch(&origin.repo, "release/0.30.1", &tagged).unwrap(),
        BranchOutcome::Accepted
    );
}

#[test]
fn an_existing_branch_that_contains_the_shipped_release_is_taken_as_it_is() {
    let origin = Origin::new();
    let tagged = origin.ship_tagged_one_commit_later("0.30.0");
    // Someone cut it already, and committed to it.
    origin.git(&["checkout", "-q", "-b", "release/0.30.1"]);
    let own = origin.commit("feat: work on the next release");
    origin.git(&["push", "-q", "origin", "release/0.30.1"]);
    assert_eq!(
        live_ensure_branch(&origin.repo, "release/0.30.1", &tagged).unwrap(),
        BranchOutcome::Accepted
    );
    assert_eq!(
        origin.origin_head("release/0.30.1"),
        Some(own),
        "never moved"
    );
}

#[test]
fn an_existing_branch_without_the_shipped_release_is_reported_and_never_moved() {
    let origin = Origin::new();
    let before = git_rev(&origin.work, "HEAD");
    // Cut from the old `main`, before the release reached it.
    origin.git(&["push", "-q", "origin", "HEAD:refs/heads/release/0.30.1"]);
    let tagged = origin.ship_tagged_one_commit_later("0.30.0");
    assert_eq!(
        live_ensure_branch(&origin.repo, "release/0.30.1", &tagged).unwrap(),
        BranchOutcome::Lacks {
            head: before.clone()
        }
    );
    assert_eq!(origin.origin_head("release/0.30.1"), Some(before.clone()));
    let reason = lacks_reason("release/0.30.1", "v0.30.0", &before, "main");
    assert!(
        reason.contains("release/0.30.1 exists but lacks the shipped release v0.30.0")
            && reason.contains("merge origin/main into it")
            && reason.contains("conductor queue retry"),
        "{reason}"
    );
}

#[test]
fn a_release_is_known_by_its_branch_or_its_tag() {
    let origin = Origin::new();
    assert!(!live_release_known(&origin.repo, "0.30.0").unwrap());
    origin.git(&["push", "-q", "origin", "HEAD:refs/heads/release/0.30.0"]);
    assert!(live_release_known(&origin.repo, "0.30.0").unwrap());
    origin.git(&["tag", "v0.29.0"]);
    origin.git(&["push", "-q", "origin", "v0.29.0"]);
    assert!(live_release_known(&origin.repo, "0.29.0").unwrap());
    assert!(!live_release_known(&origin.repo, "0.3.0").unwrap());
}

/// The `release` workflow deletes the released branch after the merge (#4783): the live calls
/// of the `--after-release` watch still know the release, find its tag and cut the next branch.
#[test]
fn a_shipped_release_whose_branch_is_gone_is_still_known_and_the_next_branch_is_cut() {
    let origin = Origin::new();
    origin.git(&["push", "-q", "origin", "HEAD:refs/heads/release/0.30.0"]);
    let tagged = origin.ship_tagged_one_commit_later("0.30.0");
    origin.git(&["push", "-q", "origin", "--delete", "release/0.30.0"]);
    assert_eq!(origin.origin_head("release/0.30.0"), None);

    assert!(
        live_release_known(&origin.repo, "0.30.0").unwrap(),
        "known by its tag"
    );
    assert_eq!(
        live_tag_on_default(&origin.repo, "v0.30.0").unwrap(),
        Some(tagged.clone())
    );
    assert_eq!(
        live_ensure_branch(&origin.repo, "release/0.30.1", &tagged).unwrap(),
        BranchOutcome::Created
    );
    assert_eq!(origin.origin_head("release/0.30.1"), Some(tagged));
}

#[test]
fn a_release_is_known_by_the_tag_that_release_tag_names() {
    let origin = Origin::new();
    let conductor = Path::new(&origin.repo.local_path).join(".conductor");
    std::fs::create_dir_all(&conductor).unwrap();
    std::fs::write(
        conductor.join("pipeline.toml"),
        "[release]\ntag = \"x-v{version}\"\n",
    )
    .unwrap();
    // `v0.29.0` isn't this repo's tag.
    origin.git(&["tag", "v0.29.0"]);
    origin.git(&["push", "-q", "origin", "v0.29.0"]);
    assert!(!live_release_known(&origin.repo, "0.29.0").unwrap());
    origin.git(&["tag", "x-v0.29.0"]);
    origin.git(&["push", "-q", "origin", "x-v0.29.0"]);
    assert!(live_release_known(&origin.repo, "0.29.0").unwrap());
}

fn issue(number: &str, open: bool) -> MilestoneIssue {
    MilestoneIssue {
        number: number.into(),
        title: format!("issue {number}"),
        open,
    }
}

#[test]
fn a_milestone_is_ready_once_it_has_no_open_issue() {
    let open = [issue("1", false), issue("2", true)];
    assert!(!is_ready(Some(&open), &[QueueState::Merged]));
    let closed = [issue("1", false), issue("2", false)];
    // Its queue items don't count when there is a milestone.
    assert!(is_ready(Some(&closed), &[QueueState::Running]));
}

#[test]
fn without_a_milestone_the_queues_items_for_the_base_decide_and_a_handed_off_one_isnt_merged() {
    assert!(is_ready(None, &[QueueState::Merged, QueueState::Closed]));
    assert!(!is_ready(
        None,
        &[QueueState::Merged, QueueState::HandedOff]
    ));
    assert!(!is_ready(None, &[QueueState::Merged, QueueState::Parked]));
    assert!(!is_ready(None, &[]), "nothing to count");
}

#[test]
fn an_issue_added_after_the_ready_alert_makes_a_new_alert_key() {
    let before = ready_key("r1", "0.30.0", &["2".into(), "1".into()]);
    assert_eq!(before, ready_key("r1", "0.30.0", &["1".into(), "2".into()]));
    let after = ready_key("r1", "0.30.0", &["1".into(), "2".into(), "3".into()]);
    assert_ne!(before, after);
}

#[test]
fn the_milestones_pull_requests_arent_its_issues() {
    let raw = r#"[{"number": 1, "title": "one", "state": "open"},
                  {"number": 2, "title": "a PR", "state": "open", "pull_request": {}}]
                 [{"number": 3, "title": "three", "state": "closed"}]"#;
    let issues = parse_milestone_issues(raw).unwrap();
    assert_eq!(
        issues,
        vec![
            MilestoneIssue {
                number: "1".into(),
                title: "one".into(),
                open: true
            },
            MilestoneIssue {
                number: "3".into(),
                title: "three".into(),
                open: false
            },
        ]
    );
    assert_eq!(issues[0].label(), "#1 one");
}

#[test]
fn a_base_that_needs_a_newer_conductor_says_which_to_install() {
    let needs = BaseNeeds {
        base_version: "0.31.0".into(),
        min_conductor: "0.31.0".into(),
    };
    assert!(needs_newer(&needs, "0.30.2"));
    assert!(!needs_newer(&needs, "0.31.0"));
    assert!(!needs_newer(&needs, "0.32.0"));
    let text = NeedsConductor {
        repo_id: "r1".into(),
        base_branch: "release/0.32.0".into(),
        base_version: "0.31.0".into(),
        min_conductor: "0.31.0".into(),
        build: "0.30.2".into(),
    }
    .text();
    assert!(
        text.starts_with("install conductor 0.31.0, then `conductor queue run`"),
        "{text}"
    );
}

#[test]
fn only_a_release_branch_names_a_release() {
    assert_eq!(release_version("release/0.30.1"), Some("0.30.1"));
    assert_eq!(release_version("main"), None);
    assert_eq!(release_version("release/1.0; rm"), None);
    assert_eq!(
        waiting_text("0.30.0", Some("release PR #12 is open")),
        "release/0.30.0 to ship: release PR #12 is open"
    );
}

#[test]
fn a_milestone_is_found_by_its_title_with_whether_it_is_closed() {
    let milestones: Vec<serde_json::Value> = serde_json::from_str(
        r#"[{"number": 4, "title": "0.29.0", "state": "closed"},
            {"number": 5, "title": " 0.30.0 ", "state": "open"}]"#,
    )
    .unwrap();
    assert_eq!(find_milestone(&milestones, "0.29.0"), Some((4, true)));
    assert_eq!(find_milestone(&milestones, "0.30.0"), Some((5, false)));
    assert_eq!(find_milestone(&milestones, "0.31.0"), None);
}

#[test]
fn the_shipped_releases_are_stored_and_read_back_and_a_corrupt_value_reads_as_none() {
    let conn = crate::test_helpers::create_test_conn();
    assert!(read_shipped_releases(&conn).unwrap().is_empty(), "none yet");
    let shipped: HashSet<(String, String)> = [
        ("r1".to_string(), "0.30.0".to_string()),
        ("r2".to_string(), "0.29.0".to_string()),
    ]
    .into_iter()
    .collect();
    write_shipped_releases(&conn, &shipped).unwrap();
    assert_eq!(read_shipped_releases(&conn).unwrap(), shipped);

    conn.execute(
        "UPDATE _conductor_meta SET value = 'not json' WHERE key = 'queue_shipped_releases'",
        [],
    )
    .unwrap();
    assert!(read_shipped_releases(&conn).unwrap().is_empty());
}

/// A top-level `workflow` run with `inputs`, not a dry run.
fn run_of(workflow: &str, inputs: &[(&str, &str)]) -> runkon_flow::types::WorkflowRun {
    use runkon_flow::status::WorkflowRunStatus;
    runkon_flow::types::WorkflowRun {
        id: "run-1".into(),
        workflow_name: workflow.into(),
        parent_run_id: String::new(),
        status: WorkflowRunStatus::Running,
        dry_run: false,
        trigger: "manual".into(),
        started_at: "2026-01-01T00:00:00Z".into(),
        ended_at: None,
        result_summary: None,
        error: None,
        definition_snapshot: None,
        inputs: inputs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        parent_workflow_run_id: None,
        iteration: 0,
        waiting_on: None,
        workflow_title: None,
        total_duration_ms: None,
        dismissed: false,
        pause: None,
        extensions: Default::default(),
        owner_token: None,
        lease_until: None,
        generation: 0,
    }
}

#[test]
fn a_release_run_releases_its_version_input_or_else_its_base_branchs() {
    let both = [
        ("version", "1.19.1"),
        ("feature_base_branch", "release/2.0.0"),
    ];
    assert_eq!(
        run_release_version(&run_of("release", &both)),
        Some("1.19.1")
    );
    let base = [("version", " "), ("feature_base_branch", "release/1.19.1")];
    assert_eq!(
        run_release_version(&run_of("release", &base)),
        Some("1.19.1")
    );
    let main = [("feature_base_branch", "main")];
    assert_eq!(run_release_version(&run_of("release", &main)), None);
}

#[test]
fn only_a_top_level_release_run_that_isnt_a_dry_run_releases_a_version() {
    let inputs = [
        ("version", "1.19.1"),
        ("feature_base_branch", "release/1.19.1"),
    ];
    assert_eq!(run_release_version(&run_of("ticket-to-pr", &inputs)), None);
    let mut dry = run_of("release", &inputs);
    dry.dry_run = true;
    assert_eq!(run_release_version(&dry), None);
    let mut child = run_of("release", &inputs);
    child.parent_workflow_run_id = Some("parent".into());
    assert_eq!(run_release_version(&child), None);
}

use crate::test_helpers::queue_fixture::check;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::json;

use super::*;
use crate::github_deps::{IssueKey, IssueState};
use crate::test_helpers::{create_test_conn, insert_test_repo, make_ticket, StubTicketFetch};

/// [`super::enqueue`] with a fetch that never runs `gh` and knows no tickets.
#[allow(clippy::too_many_arguments)]
fn enqueue(
    conn: &Connection,
    repo: &Repo,
    source: AddSource<'_>,
    base: Option<&str>,
    workflow: Option<&str>,
    force: bool,
    force_base: bool,
    lookup: &dyn MergeLookup,
    check: bool,
    at: Option<&QueuePlace>,
) -> Result<AddReport> {
    let listing = Listing {
        source,
        base,
        workflow,
        force,
        force_base,
        check,
        at,
        after_release: None,
    };
    let io = AddIo {
        fetch: &StubTicketFetch::default(),
        ..AddIo::live(lookup)
    };
    enqueue_listing(conn, &Config::default(), repo, &listing, &io)
}

/// Answers from fixtures; never calls `gh`.
#[derive(Default)]
struct FakeLookup {
    /// (repo slug, issue number, base)
    merged: HashSet<(String, String, String)>,
    /// (repo slug, issue number)
    closed_completed: HashSet<(String, String)>,
    /// (repo slug, `#<pr>` or branch, base): a blocker's own PR merged into base.
    merged_own: HashSet<(String, String, String)>,
    /// The state of an issue, by `owner/name#n`. Any other isn't asked about.
    issues: HashMap<String, IssueState>,
    fail: bool,
    /// Any lookup is a test failure.
    forbidden: bool,
    calls: Cell<u32>,
    /// The batches of issues asked about ahead of the per-issue lookups.
    prefetched: RefCell<Vec<Vec<String>>>,
}

impl FakeLookup {
    fn merged(mut self, repo: &str, n: &str, base: &str) -> Self {
        self.merged.insert((repo.into(), n.into(), base.into()));
        self
    }
    fn closed_completed(mut self, repo: &str, n: &str) -> Self {
        self.closed_completed.insert((repo.into(), n.into()));
        self
    }
    fn issue(mut self, issue: &str, state: IssueState) -> Self {
        self.issues.insert(issue.into(), state);
        self
    }
    fn merged_pr(mut self, repo: &str, pr: i64, base: &str) -> Self {
        self.merged_own
            .insert((repo.into(), format!("#{pr}"), base.into()));
        self
    }
    fn merged_branch(mut self, repo: &str, branch: &str, base: &str) -> Self {
        self.merged_own
            .insert((repo.into(), branch.into(), base.into()));
        self
    }
}

impl MergeLookup for FakeLookup {
    fn prefetch_issue_states(&self, issues: &[IssueKey]) {
        self.prefetched
            .borrow_mut()
            .push(issues.iter().map(ToString::to_string).collect());
    }

    fn issue_state(&self, issue: &IssueKey) -> Result<Option<IssueState>> {
        assert!(!self.forbidden, "unexpected lookup for {issue}");
        self.calls.set(self.calls.get() + 1);
        if self.fail {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        Ok(self.issues.get(&issue.to_string()).copied())
    }

    fn merged_pr_into(&self, repo: &Repo, n: &str, base: &str) -> Result<Option<i64>> {
        assert!(!self.forbidden, "unexpected lookup for {}#{n}", repo.slug);
        self.calls.set(self.calls.get() + 1);
        if self.fail {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        let hit = self
            .merged
            .contains(&(repo.slug.clone(), n.to_string(), base.to_string()));
        Ok(hit.then_some(77))
    }

    fn closed_as_completed(&self, repo: &Repo, n: &str) -> Result<bool> {
        assert!(!self.forbidden, "unexpected lookup for {}#{n}", repo.slug);
        self.calls.set(self.calls.get() + 1);
        if self.fail {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        Ok(self
            .closed_completed
            .contains(&(repo.slug.clone(), n.to_string())))
    }

    fn merged_pr_of(
        &self,
        repo: &Repo,
        pr: Option<i64>,
        branch: Option<&str>,
        base: &str,
    ) -> Result<Option<i64>> {
        assert!(
            !self.forbidden,
            "unexpected lookup for {}'s PR {pr:?} / {branch:?}",
            repo.slug
        );
        self.calls.set(self.calls.get() + 1);
        if self.fail {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        if let Some(n) = pr {
            let key = (repo.slug.clone(), format!("#{n}"), base.to_string());
            if self.merged_own.contains(&key) {
                return Ok(Some(n));
            }
        }
        if let Some(b) = branch {
            let key = (repo.slug.clone(), b.to_string(), base.to_string());
            if self.merged_own.contains(&key) {
                return Ok(Some(pr.unwrap_or(88)));
            }
        }
        Ok(None)
    }
}

struct Fixture {
    conn: Connection,
    config: Config,
    /// Holds alpha's checkout, with a `verify-and-merge` that has the `sign_off` input.
    alpha_dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let conn = create_test_conn();
        let alpha_dir = tempfile::tempdir().unwrap();
        crate::test_helpers::write_merge_def(alpha_dir.path(), true);
        insert_test_repo(&conn, "r1", "alpha", alpha_dir.path().to_str().unwrap());
        insert_test_repo(&conn, "r2", "beta", "/tmp/queue-test-beta");
        Fixture {
            conn,
            config: Config::default(),
            alpha_dir,
        }
    }

    fn repo(&self, slug: &str) -> Repo {
        find_repo(&self.conn, &self.config, slug).unwrap()
    }

    fn ticket(&self, repo: &str, n: &str) -> Ticket {
        let r = self.repo(repo);
        let syncer = TicketSyncer::new(&self.conn);
        syncer
            .upsert_tickets(&r.id, &[make_ticket(n, &format!("ticket {n}"))])
            .unwrap();
        syncer.get_by_source_id(&r.id, n).unwrap()
    }

    /// A ticket in `repo` with `body`.
    fn ticket_with_body(&self, repo: &str, n: &str, body: &str) -> Ticket {
        let r = self.repo(repo);
        let syncer = TicketSyncer::new(&self.conn);
        let mut input = make_ticket(n, &format!("ticket {n}"));
        input.body = body.to_string();
        syncer.upsert_tickets(&r.id, &[input]).unwrap();
        syncer.get_by_source_id(&r.id, n).unwrap()
    }

    /// `blocker` blocks `blocked`.
    fn block(&self, blocker: &Ticket, blocked: &Ticket) {
        crate::test_helpers::insert_blocks_edge(&self.conn, &blocker.id, &blocked.id);
    }

    fn queue(&self, repo: &str, tickets: &[&Ticket], base: &str) -> AddReport {
        let r = self.repo(repo);
        let owned: Vec<Ticket> = tickets.iter().map(|t| (*t).clone()).collect();
        add_items(&self.conn, &r, &owned, base, DEFAULT_WORKFLOW).unwrap()
    }

    fn state_of(&self, spec: &str) -> QueueState {
        resolve_item(&self.conn, spec).unwrap().state
    }

    fn refresh(&self, lookup: &dyn MergeLookup) -> Vec<StatusEntry> {
        refresh(&self.conn, &self.config, lookup).unwrap()
    }
}

#[test]
fn polled_reads_never_read_the_finished_history() {
    let conn = crate::test_helpers::create_test_conn();
    let done = crate::queue::insert_item(&conn, "r1", "1");
    set_state(&conn, &done, QueueState::Merged, None).unwrap();
    crate::queue::insert_item(&conn, "r1", "2");
    // Reading the done item fails.
    conn.execute(
        "UPDATE runkon_queue_items SET payload = '{' WHERE id = ?1",
        [&done],
    )
    .unwrap();
    assert!(list_items(&conn).is_err());
    assert_eq!(snapshot(&conn, &Config::default()).unwrap().len(), 1);
}

#[test]
fn dependent_is_ready_only_after_the_blocker_merges_into_its_base() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "release/1.0");

    let entries = f.refresh(&FakeLookup::default());
    assert_eq!(entries[0].item.state, QueueState::Pending);
    assert_eq!(entries[0].waiting_on.len(), 1);
    assert_eq!(entries[0].waiting_on[0].source_id, "1");
    assert_eq!(entries[0].waiting_on[0].base_branch, "release/1.0");
    assert_eq!(entries[0].waiting_on[0].reason, "not_merged");
    assert_eq!(entries[0].waiting_on[0].origin, "declared");

    // A PR merged into a different base doesn't count.
    let wrong_base = FakeLookup::default().merged("alpha", "1", "main");
    assert_eq!(f.refresh(&wrong_base)[0].item.state, QueueState::Pending);

    let merged = FakeLookup::default().merged("alpha", "1", "release/1.0");
    let entries = f.refresh(&merged);
    assert_eq!(entries[0].item.state, QueueState::Ready);
    assert!(entries[0].waiting_on.is_empty());
    assert_eq!(f.state_of("alpha#2"), QueueState::Ready, "persisted");
}

#[test]
fn item_without_dependencies_is_ready_without_a_lookup() {
    let f = Fixture::new();
    let a = f.ticket("alpha", "1");
    f.queue("alpha", &[&a], "main");
    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    assert_eq!(f.refresh(&lookup)[0].item.state, QueueState::Ready);
}

#[test]
fn cross_repo_dependency_is_shown_and_checked_against_its_repos_default_branch() {
    let f = Fixture::new();
    let (dep, item) = (f.ticket("beta", "9"), f.ticket("alpha", "2"));
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "release/1.0");
    let default_branch = f.repo("beta").default_branch;

    let entries = f.refresh(&FakeLookup::default());
    let w = &entries[0].waiting_on[0];
    assert_eq!((w.repo_slug.as_str(), w.source_id.as_str()), ("beta", "9"));
    assert_eq!(w.base_branch, default_branch);

    // The dependent's own base is another repo's branch: a PR there doesn't count.
    let wrong = FakeLookup::default().merged("beta", "9", "release/1.0");
    assert_eq!(f.refresh(&wrong)[0].item.state, QueueState::Pending);

    let right = FakeLookup::default().merged("beta", "9", &default_branch);
    assert_eq!(f.refresh(&right)[0].item.state, QueueState::Ready);
}

#[test]
fn dependency_with_its_own_queue_item_uses_that_items_base() {
    let f = Fixture::new();
    let (dep, item) = (f.ticket("beta", "9"), f.ticket("alpha", "2"));
    f.block(&dep, &item);
    f.queue("beta", &[&dep], "release/9");
    f.queue("alpha", &[&item], "release/1.0");

    let entries = f.refresh(&FakeLookup::default());
    let waiting = &entries
        .iter()
        .find(|e| e.item.ticket_source_id == "2")
        .unwrap();
    assert_eq!(waiting.waiting_on[0].base_branch, "release/9");

    let merged = FakeLookup::default().merged("beta", "9", "release/9");
    f.refresh(&merged);
    assert_eq!(f.state_of("alpha#2"), QueueState::Ready);
}

#[test]
fn blocker_closed_as_completed_counts_but_not_planned_does_not() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "main");

    // Closed as not planned: the fixture says "not completed".
    assert_eq!(
        f.refresh(&FakeLookup::default())[0].item.state,
        QueueState::Pending
    );
    let completed = FakeLookup::default().closed_completed("alpha", "1");
    assert_eq!(f.refresh(&completed)[0].item.state, QueueState::Ready);
}

#[test]
fn blocker_whose_queue_item_merged_needs_no_lookup() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&a, &b], "main");
    let first = resolve_item(&f.conn, "alpha#1").unwrap();
    set_state(&f.conn, &first.id, QueueState::Merged, None).unwrap();

    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    f.refresh(&lookup);
    assert_eq!(f.state_of("alpha#2"), QueueState::Ready);
}

#[test]
fn failed_lookup_keeps_the_item_waiting() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "main");
    let lookup = FakeLookup {
        fail: true,
        ..Default::default()
    };
    let entries = f.refresh(&lookup);
    assert_eq!(entries[0].item.state, QueueState::Pending);
    assert!(entries[0].waiting_on[0].reason.starts_with("lookup_failed"));
}

#[test]
fn non_github_blocker_is_done_when_its_ticket_is_closed() {
    let f = Fixture::new();
    let r = f.repo("alpha");
    let mut jira = make_ticket("PROJ-1", "jira one");
    jira.source_type = "jira".into();
    TicketSyncer::new(&f.conn)
        .upsert_tickets(&r.id, &[jira])
        .unwrap();
    let dep = TicketSyncer::new(&f.conn)
        .get_by_source_id(&r.id, "PROJ-1")
        .unwrap();
    let item = f.ticket("alpha", "2");
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "main");
    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    assert_eq!(f.refresh(&lookup)[0].item.state, QueueState::Pending);
    f.conn
        .execute(
            "UPDATE tickets SET state = 'closed' WHERE id = ?1",
            [&dep.id],
        )
        .unwrap();
    assert_eq!(f.refresh(&lookup)[0].item.state, QueueState::Ready);
}

/// A Jira ticket `key` in `repo`.
fn jira_ticket(f: &Fixture, repo: &str, key: &str) -> Ticket {
    let r = f.repo(repo);
    let mut jira = make_ticket(key, &format!("jira {key}"));
    jira.source_type = "jira".into();
    let syncer = TicketSyncer::new(&f.conn);
    syncer.upsert_tickets(&r.id, &[jira]).unwrap();
    syncer.get_by_source_id(&r.id, key).unwrap()
}

/// A worktree on `branch` for `ticket` in `repo_id`.
fn ticket_worktree(f: &Fixture, id: &str, repo_id: &str, ticket: &Ticket, branch: &str) {
    f.conn
        .execute(
            "INSERT INTO worktrees (id, repo_id, slug, branch, path, ticket_id, status, created_at) \
             VALUES (:id, :r, :id, :b, '/tmp/wt', :t, 'active', '2024-01-01T00:00:00Z')",
            rusqlite::named_params! { ":id": id, ":r": repo_id, ":b": branch, ":t": ticket.id },
        )
        .unwrap();
}

#[test]
fn jira_blocker_is_done_when_its_queue_items_pr_merged_into_the_base() {
    let f = Fixture::new();
    let dep = jira_ticket(&f, "alpha", "TKT-1");
    let item = f.ticket("alpha", "2");
    f.block(&dep, &item);
    f.queue("alpha", &[&dep, &item], "feat/x");
    let blocker = resolve_item(&f.conn, "alpha#TKT-1").unwrap();
    set_state(&f.conn, &blocker.id, QueueState::Parked, Some("refused")).unwrap();
    set_pr_number(&f.conn, &blocker.id, 41).unwrap();

    let entries = f.refresh(&FakeLookup::default());
    let dependent = entries
        .iter()
        .find(|e| e.item.ticket_id == item.id)
        .unwrap();
    assert_eq!(dependent.item.state, QueueState::Pending);
    assert_eq!(dependent.waiting_on[0].reason, "not_merged");

    let entries = f.refresh(&FakeLookup::default().merged_pr("alpha", 41, "feat/x"));
    let dependent = entries
        .iter()
        .find(|e| e.item.ticket_id == item.id)
        .unwrap();
    assert_eq!(dependent.item.state, QueueState::Ready);
}

#[test]
fn jira_blocker_without_an_item_is_done_when_its_worktree_branch_merged() {
    let f = Fixture::new();
    let dep = jira_ticket(&f, "alpha", "TKT-1");
    let item = f.ticket("alpha", "2");
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "feat/x");
    ticket_worktree(&f, "wt1", "r1", &dep, "feat/tkt-1-x");

    let wrong_base = FakeLookup::default().merged_branch("alpha", "feat/tkt-1-x", "main");
    assert_eq!(f.refresh(&wrong_base)[0].item.state, QueueState::Pending);
    let lookup = FakeLookup::default().merged_branch("alpha", "feat/tkt-1-x", "feat/x");
    assert_eq!(f.refresh(&lookup)[0].item.state, QueueState::Ready);
}

#[test]
fn jira_blocker_with_no_pr_or_worktree_waits_without_a_lookup() {
    let f = Fixture::new();
    let dep = jira_ticket(&f, "alpha", "TKT-1");
    let item = f.ticket("alpha", "2");
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "main");
    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    let entries = f.refresh(&lookup);
    assert_eq!(entries[0].item.state, QueueState::Pending);
    assert_eq!(entries[0].waiting_on[0].reason, "not_merged");
}

#[test]
fn jira_blocker_whose_pr_lookup_fails_is_lookup_failed() {
    let f = Fixture::new();
    let dep = jira_ticket(&f, "alpha", "TKT-1");
    let item = f.ticket("alpha", "2");
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "main");
    ticket_worktree(&f, "wt1", "r1", &dep, "feat/tkt-1-x");
    let lookup = FakeLookup {
        fail: true,
        ..Default::default()
    };
    let entries = f.refresh(&lookup);
    assert_eq!(entries[0].item.state, QueueState::Pending);
    assert!(
        entries[0].waiting_on[0]
            .reason
            .starts_with("lookup_failed: "),
        "{}",
        entries[0].waiting_on[0].reason
    );
}

#[test]
fn closed_jira_blocker_with_a_worktree_is_done_without_a_lookup() {
    let f = Fixture::new();
    let dep = jira_ticket(&f, "alpha", "TKT-1");
    let item = f.ticket("alpha", "2");
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "main");
    ticket_worktree(&f, "wt1", "r1", &dep, "feat/tkt-1-x");
    f.conn
        .execute(
            "UPDATE tickets SET state = 'closed' WHERE id = ?1",
            [&dep.id],
        )
        .unwrap();
    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    assert_eq!(f.refresh(&lookup)[0].item.state, QueueState::Ready);
}

#[test]
fn github_blocker_is_done_when_its_own_pr_merged_without_closing_it() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&a, &b], "main");
    let blocker = resolve_item(&f.conn, "alpha#1").unwrap();
    set_state(&f.conn, &blocker.id, QueueState::Parked, Some("refused")).unwrap();
    set_pr_number(&f.conn, &blocker.id, 9).unwrap();

    let entries = f.refresh(&FakeLookup::default().merged_pr("alpha", 9, "main"));
    let dependent = entries.iter().find(|e| e.item.ticket_id == b.id).unwrap();
    assert_eq!(dependent.item.state, QueueState::Ready);
}

#[test]
fn refresh_leaves_runner_states_alone() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "main");
    let item = resolve_item(&f.conn, "alpha#2").unwrap();
    for state in [QueueState::Running, QueueState::Parked] {
        set_state(&f.conn, &item.id, state, Some("why")).unwrap();
        let lookup = FakeLookup {
            forbidden: true,
            ..Default::default()
        };
        let entries = f.refresh(&lookup);
        assert_eq!(entries[0].item.state, state);
        assert!(entries[0].waiting_on.is_empty());
    }
}

#[test]
fn add_skips_queued_tickets_and_appends_in_order() {
    let f = Fixture::new();
    let (a, b, c) = (
        f.ticket("alpha", "1"),
        f.ticket("alpha", "2"),
        f.ticket("beta", "3"),
    );
    let first = f.queue("alpha", &[&a, &b], "main");
    assert_eq!(first.added.len(), 2);
    assert_eq!(
        first.added.iter().map(|i| i.position).collect::<Vec<_>>(),
        vec![0, 1]
    );
    assert_eq!(first.added[0].workflow, DEFAULT_WORKFLOW);
    assert_eq!(first.added[0].state, QueueState::Pending);

    let again = f.queue("alpha", &[&b], "main");
    assert!(again.added.is_empty());
    assert_eq!(again.skipped[0].ticket, "alpha#2");
    assert_eq!(again.skipped[0].reason, "already queued");

    assert_eq!(f.queue("beta", &[&c], "main").added[0].position, 2);

    // A removed item frees its ticket.
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    remove_item(&f.conn, &item.id).unwrap();
    assert_eq!(f.queue("alpha", &[&a], "main").added.len(), 1);
}

#[test]
fn add_resolved_skips_tickets_merged_into_the_base_and_defaults_base() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    let repo = f.repo("alpha");
    let lookup = FakeLookup::default().merged("alpha", "1", &repo.default_branch);
    let report = add_resolved(
        &f.conn,
        &repo,
        &[a.clone(), b],
        None,
        None,
        UmbrellaRule::Skip,
        &lookup,
        false,
    )
    .unwrap();
    assert_eq!(report.added.len(), 1);
    assert_eq!(report.added[0].base_branch, repo.default_branch);
    assert_eq!(report.base_branch, repo.default_branch);
    assert_eq!(report.base_note, None);
    assert_eq!(report.skipped.len(), 1);
    assert!(report.skipped[0].reason.starts_with("merged PR #77 into"));

    // Merged into a different base: not skipped there.
    let report = add_resolved(
        &f.conn,
        &repo,
        &[a],
        Some("release/1.0"),
        Some("quick-fix"),
        UmbrellaRule::Skip,
        &lookup,
        false,
    )
    .unwrap();
    assert_eq!(report.added[0].workflow, "quick-fix");
    assert_eq!(report.added[0].base_branch, "release/1.0");
}

/// A repo whose default branch is `main`, for the milestone base tests.
fn main_repo(f: &Fixture) -> Repo {
    let mut repo = f.repo("alpha");
    repo.default_branch = "main".into();
    repo
}

#[test]
fn a_milestone_add_targets_its_release_branch_when_it_exists() {
    let f = Fixture::new();
    let repo = main_repo(&f);
    let asked = std::cell::RefCell::new(Vec::new());
    let probe = |b: &str| -> Result<bool> {
        asked.borrow_mut().push(b.to_string());
        Ok(true)
    };
    let chosen = milestone_base(&repo, "1.2.0", None, false, &probe).unwrap();
    assert_eq!(chosen.branch, "release/1.2.0");
    assert_eq!(chosen.note.as_deref(), Some(RELEASE_BRANCH_NOTE));
    assert_eq!(*asked.borrow(), vec!["release/1.2.0".to_string()]);
}

#[test]
fn a_milestone_add_without_a_release_branch_or_base_is_refused() {
    let f = Fixture::new();
    let repo = main_repo(&f);
    let err = milestone_base(&repo, "1.2.0", None, false, &|_| Ok(false)).unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
    let msg = err.to_string();
    assert!(msg.contains("release/1.2.0"), "{msg}");
    assert!(
        msg.contains("git push origin origin/main:refs/heads/release/1.2.0"),
        "{msg}"
    );
    assert!(msg.contains("--base"), "{msg}");
}

#[test]
fn a_milestone_add_names_the_repos_default_branch_in_the_cut_command() {
    let f = Fixture::new();
    let mut repo = main_repo(&f);
    repo.default_branch = "trunk".into();
    let msg = milestone_base(&repo, "1.2.0", None, false, &|_| Ok(false))
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("git push origin origin/trunk:refs/heads/release/1.2.0"),
        "{msg}"
    );
}

#[test]
fn a_milestone_add_on_the_default_branch_is_refused_while_the_release_branch_exists() {
    let f = Fixture::new();
    let repo = main_repo(&f);
    let err = milestone_base(&repo, "1.2.0", Some("main"), false, &|_| Ok(true)).unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
    let msg = err.to_string();
    assert!(
        msg.contains("release/1.2.0") && msg.contains("--force-base"),
        "{msg}"
    );

    let chosen = milestone_base(&repo, "1.2.0", Some(" main "), true, &|_| Ok(true)).unwrap();
    assert_eq!(chosen.branch, "main");
    assert_eq!(chosen.note, None);
}

#[test]
fn a_milestone_add_on_the_default_branch_is_allowed_without_a_release_branch() {
    let f = Fixture::new();
    let repo = main_repo(&f);
    let chosen = milestone_base(&repo, "1.2.0", Some("main"), false, &|_| Ok(false)).unwrap();
    assert_eq!(
        chosen,
        ChosenBase {
            branch: "main".into(),
            note: None
        }
    );
}

#[test]
fn a_milestone_add_on_another_base_does_not_ask_origin() {
    let f = Fixture::new();
    let repo = main_repo(&f);
    let probe = |_: &str| -> Result<bool> { panic!("the release branch must not be checked") };
    let chosen = milestone_base(&repo, "1.2.0", Some("release/1.1.0"), false, &probe).unwrap();
    assert_eq!(chosen.branch, "release/1.1.0");
    assert_eq!(chosen.note, None);
}

#[test]
fn a_milestone_title_unsafe_in_a_branch_name_has_no_release_branch() {
    let f = Fixture::new();
    let repo = main_repo(&f);
    let probe = |_: &str| -> Result<bool> { panic!("an unsafe title must not be probed") };
    let err = milestone_base(&repo, "1.2 beta; rm", None, false, &probe).unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
    assert!(err.to_string().contains("--base"), "{err}");
    let chosen = milestone_base(&repo, "1.2 beta; rm", Some("main"), false, &probe).unwrap();
    assert_eq!(chosen.branch, "main");
}

#[test]
fn enqueue_milestone_without_a_release_branch_adds_nothing() {
    use crate::test_helpers::{bare_remote_with_commit, git_fixture};
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    let bare = bare_remote_with_commit(dir.path(), "origin");
    git_fixture(dir.path(), &["clone", "-q", &bare, "checkout"]);
    let mut repo = main_repo(&f);
    repo.local_path = dir.path().join("checkout").to_string_lossy().into_owned();
    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    let err = enqueue(
        &f.conn,
        &repo,
        AddSource::Milestone("9.9.9"),
        None,
        None,
        false,
        false,
        &lookup,
        false,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    assert!(
        err.to_string()
            .contains("git push origin origin/main:refs/heads/release/9.9.9"),
        "{err}"
    );
    assert!(list_items(&f.conn).unwrap().is_empty());
}

#[test]
fn a_failed_release_branch_lookup_says_how_to_add_and_adds_nothing() {
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    // No `origin` to ask.
    crate::test_helpers::git_fixture(dir.path(), &["init", "-q"]);
    let mut repo = main_repo(&f);
    repo.local_path = dir.path().to_string_lossy().into_owned();
    let lookup = FakeLookup {
        forbidden: true,
        ..Default::default()
    };
    let failure = |base: Option<&str>| {
        let listing = Listing {
            source: AddSource::Milestone("9.9.9"),
            base,
            workflow: None,
            force: false,
            force_base: false,
            check: false,
            at: None,
            after_release: None,
        };
        let io = AddIo {
            lookup: &lookup,
            list_milestone: &|_, _| panic!("the milestone must not be listed"),
            fetch: &StubTicketFetch::default(),
            branch_exists: &|_, _| panic!("no branch is probed"),
            release_known: &|_, _| panic!("no release is probed"),
        };
        let err = enqueue_listing(&f.conn, &f.config, &repo, &listing, &io).unwrap_err();
        assert!(matches!(err, ConductorError::Git(_)), "{err}");
        let msg = err.to_string();
        assert!(
            msg.contains("couldn't check origin for release/9.9.9")
                && msg.contains(&repo.local_path)
                && msg.contains("nothing was added"),
            "{msg}"
        );
        msg
    };
    let msg = failure(None);
    assert!(msg.contains("pass --base <branch> (MCP: base)"), "{msg}");
    let msg = failure(Some("main"));
    assert!(
        msg.contains("pass --force-base (MCP: force_base: true)") && !msg.contains("<branch>"),
        "{msg}"
    );
    assert!(list_items(&f.conn).unwrap().is_empty());
}

/// Add the tickets `specs` of `repo`, with no placement and no check, whose unknown ones are
/// synced with `fetch`.
fn add_with_fetch(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    specs: &[String],
    fetch: &StubTicketFetch,
) -> Result<AddReport> {
    let listing = Listing {
        source: AddSource::Tickets(specs),
        base: None,
        workflow: None,
        force: false,
        force_base: false,
        check: false,
        at: None,
        after_release: None,
    };
    let io = AddIo {
        lookup: &FakeLookup::default(),
        list_milestone: &|_, _| panic!("no milestone is listed"),
        fetch,
        branch_exists: &|_, _| panic!("no branch is probed"),
        release_known: &|_, _| panic!("no release is probed"),
    };
    enqueue_listing(conn, config, repo, &listing, &io)
}

/// Add the tickets `specs` of alpha (whose remote is `test/repo`) with `fetch`.
fn add_syncing(f: &Fixture, specs: &[&str], fetch: &StubTicketFetch) -> Result<AddReport> {
    let specs: Vec<String> = specs.iter().map(|s| s.to_string()).collect();
    add_with_fetch(&f.conn, &f.config, &f.repo("alpha"), &specs, fetch)
}

fn queued(conn: &Connection) -> Vec<String> {
    list_items(conn)
        .unwrap()
        .iter()
        .map(QueueItem::label)
        .collect()
}

#[test]
fn an_unknown_ticket_syncs_its_repo_and_is_queued() {
    let f = Fixture::new();
    let fetch = StubTicketFetch::default().with_tickets("test/repo", &["7"]);
    let report = add_syncing(&f, &["7"], &fetch).unwrap();
    assert_eq!(report.added.len(), 1, "{report:?}");
    assert_eq!(fetch.fetches(), 1);
    assert_eq!(queued(&f.conn), ["alpha#7"]);
}

#[test]
fn two_unknown_tickets_of_one_repo_sync_it_once() {
    let f = Fixture::new();
    let fetch = StubTicketFetch::default().with_tickets("test/repo", &["7", "8"]);
    let report = add_syncing(&f, &["7", "#8"], &fetch).unwrap();
    assert_eq!(report.added.len(), 2, "{report:?}");
    assert_eq!(fetch.fetches(), 1);
    assert_eq!(queued(&f.conn), ["alpha#7", "alpha#8"]);
}

#[test]
fn a_known_ticket_causes_no_sync() {
    let f = Fixture::new();
    f.ticket("alpha", "1");
    let fetch = StubTicketFetch::default().with_tickets("test/repo", &["1"]);
    let report = add_syncing(&f, &["1"], &fetch).unwrap();
    assert_eq!(report.added.len(), 1, "{report:?}");
    assert_eq!(fetch.fetches(), 0);
}

#[test]
fn a_ticket_that_does_not_exist_is_refused_after_the_sync_and_nothing_is_queued() {
    let f = Fixture::new();
    let fetch = StubTicketFetch::default().with_tickets("test/repo", &["7"]);
    let err = add_syncing(&f, &["7", "99"], &fetch).unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    assert_eq!(
        err.to_string(),
        not_found_after_sync("alpha", "99", None).to_string()
    );
    let message = err.to_string();
    assert!(
        message.contains("ticket 99 not found in alpha: its tickets were synced just now")
            && message.contains("no open ticket 99")
            && message.contains("nothing was added"),
        "{message}"
    );
    assert_eq!(fetch.fetches(), 1);
    assert!(queued(&f.conn).is_empty());
}

#[test]
fn a_failed_sync_is_in_the_refusal_and_nothing_is_queued() {
    let f = Fixture::new();
    let fetch = StubTicketFetch::default().failing("test/repo", "no access to test/repo");
    let message = add_syncing(&f, &["7"], &fetch).unwrap_err().to_string();
    assert!(
        message.contains("ticket 7 not found in alpha, and syncing its tickets failed: github: ")
            && message.contains("no access to test/repo")
            && message.contains("nothing was added"),
        "{message}"
    );
    assert!(queued(&f.conn).is_empty());
}

#[test]
fn unknown_tickets_lists_only_the_ones_the_database_lacks() {
    let f = Fixture::new();
    let known = f.ticket("alpha", "1");
    let specs = ["1", " #2 ", known.id.as_str(), "3"].map(String::from);
    let unknown = unknown_tickets(&f.conn, &f.repo("alpha"), &specs).unwrap();
    assert_eq!(unknown, ["#2", "3"]);
}

#[test]
fn no_write_lock_is_held_while_queue_add_fetches() {
    let (db, conn) = crate::test_helpers::TestDb::open();
    insert_test_repo(&conn, "r1", "alpha", "/tmp/queue-sync-alpha");
    let path = db.path().to_path_buf();
    let probes = Arc::new(AtomicUsize::new(0));
    let counted = probes.clone();
    let fetch = StubTicketFetch::default()
        .with_tickets("test/repo", &["7"])
        .during_fetch(move |_| {
            let other = Connection::open(&path).unwrap();
            other.busy_timeout(std::time::Duration::ZERO).unwrap();
            other
                .execute_batch(
                    "BEGIN IMMEDIATE; UPDATE repos SET slug = slug WHERE id = 'r1'; COMMIT;",
                )
                .expect("another connection can take the write lock during the fetch");
            counted.fetch_add(1, Ordering::SeqCst);
        });
    let config = Config::default();
    let repo = find_repo(&conn, &config, "alpha").unwrap();
    let report = add_with_fetch(&conn, &config, &repo, &["7".to_string()], &fetch).unwrap();
    assert_eq!(report.added.len(), 1, "{report:?}");
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}

#[test]
fn enqueue_tickets_reports_an_unknown_ticket() {
    let f = Fixture::new();
    f.ticket("alpha", "1");
    let repo = f.repo("alpha");
    let lookup = FakeLookup::default();
    let report = enqueue(
        &f.conn,
        &repo,
        AddSource::Tickets(&["#1".to_string()]),
        None,
        None,
        false,
        false,
        &lookup,
        false,
        None,
    )
    .unwrap();
    assert_eq!(report.added.len(), 1);
    let err = enqueue(
        &f.conn,
        &repo,
        AddSource::Tickets(&["404".to_string()]),
        None,
        None,
        false,
        false,
        &lookup,
        false,
        None,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("404") && err.contains("sync"), "{err}");
}

#[test]
fn move_places_an_item_before_or_after_another() {
    let f = Fixture::new();
    let ts: Vec<Ticket> = ["1", "2", "3"]
        .iter()
        .map(|n| f.ticket("alpha", n))
        .collect();
    f.queue("alpha", &[&ts[0], &ts[1], &ts[2]], "main");
    let id = |f: &Fixture, n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;

    let move_to = |f: &Fixture, n: &str, side: Placement, anchor: &str| {
        move_items_to(&f.conn, &[id(f, n)], &anchored(side, id(f, anchor)))
    };

    move_to(&f, "3", Placement::Before, "1").unwrap();
    assert_eq!(queue_order(&f), ["alpha#3", "alpha#1", "alpha#2"]);
    move_to(&f, "3", Placement::After, "2").unwrap();
    assert_eq!(queue_order(&f), ["alpha#1", "alpha#2", "alpha#3"]);
    assert!(move_to(&f, "1", Placement::After, "1").is_err());
}

/// The place `side` of the item `item_id`.
fn anchored(side: Placement, item_id: String) -> QueuePlace {
    QueuePlace::Anchor(QueueAnchor {
        placement: side,
        label: item_id.clone(),
        item_id,
    })
}

/// `alpha#<n>` for every item, in queue order, whose positions grow from 0 or later. A move may
/// leave a gap.
fn queue_order(f: &Fixture) -> Vec<String> {
    let items = list_items(&f.conn).unwrap();
    let positions: Vec<i64> = items.iter().map(|i| i.position).collect();
    assert!(positions.iter().all(|p| *p >= 0), "{positions:?}");
    assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
    items.into_iter().map(|i| i.label()).collect()
}

/// Every state an item can be put in. A `cancelled` item isn't stored any more.
fn stored_states() -> Vec<QueueState> {
    QueueState::ALL
        .into_iter()
        .filter(|s| *s != QueueState::Cancelled)
        .collect()
}

/// Queue tickets `alpha#1..=n` at the end, in order.
fn queue_alpha(f: &Fixture, n: u32) {
    let ts: Vec<Ticket> = (1..=n).map(|i| f.ticket("alpha", &i.to_string())).collect();
    let refs: Vec<&Ticket> = ts.iter().collect();
    f.queue("alpha", &refs, "main");
}

#[test]
fn a_placed_add_puts_the_new_tickets_after_the_anchor_in_order() {
    let f = Fixture::new();
    queue_alpha(&f, 3);
    let new = [f.ticket("alpha", "8"), f.ticket("alpha", "9")];
    let at = resolve_place(&f.conn, None, Some("alpha#1"), false, false)
        .unwrap()
        .unwrap();
    let report = add_items_at(
        &f.conn,
        &f.repo("alpha"),
        &new,
        "main",
        DEFAULT_WORKFLOW,
        false,
        Some(&at),
    )
    .unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#1", "alpha#8", "alpha#9", "alpha#2", "alpha#3"]
    );
    assert_eq!(
        report.placed,
        Some(AddPlacement {
            placement: "after",
            anchor: Some("alpha#1".into())
        })
    );
    let positions: Vec<i64> = report.added.iter().map(|i| i.position).collect();
    assert_eq!(positions, [1, 2]);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(
        json["placed"],
        json!({"placement": "after", "anchor": "alpha#1"})
    );
}

#[test]
fn a_placed_add_puts_the_new_tickets_before_the_anchor_in_order() {
    let f = Fixture::new();
    queue_alpha(&f, 3);
    let new = [f.ticket("alpha", "8"), f.ticket("alpha", "9")];
    let at = resolve_place(&f.conn, Some("3"), None, false, false)
        .unwrap()
        .unwrap();
    add_items_at(
        &f.conn,
        &f.repo("alpha"),
        &new,
        "main",
        DEFAULT_WORKFLOW,
        false,
        Some(&at),
    )
    .unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#1", "alpha#2", "alpha#8", "alpha#9", "alpha#3"]
    );
}

#[test]
fn a_placed_add_that_adds_nothing_reports_no_placement() {
    let f = Fixture::new();
    queue_alpha(&f, 2);
    let again = [f.ticket("alpha", "2")];
    let at = resolve_place(&f.conn, Some("1"), None, false, false)
        .unwrap()
        .unwrap();
    let report = add_items_at(
        &f.conn,
        &f.repo("alpha"),
        &again,
        "main",
        DEFAULT_WORKFLOW,
        false,
        Some(&at),
    )
    .unwrap();
    assert!(report.added.is_empty());
    assert_eq!(report.placed, None);
    assert_eq!(queue_order(&f), ["alpha#1", "alpha#2"]);
}

#[test]
fn resolve_anchor_refuses_both_and_an_unknown_anchor() {
    let f = Fixture::new();
    queue_alpha(&f, 2);
    let err = resolve_place(&f.conn, Some("1"), Some("2"), false, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not both"), "{err}");
    let err = resolve_place(&f.conn, None, Some("alpha#99"), false, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("no queue item matches"), "{err}");
    assert_eq!(
        resolve_place(&f.conn, Some(" "), None, false, false).unwrap(),
        None
    );
    assert_eq!(
        resolve_place(&f.conn, None, None, false, false).unwrap(),
        None
    );
}

#[test]
fn anchor_spec_trims_and_counts_a_blank_value_as_absent() {
    assert_eq!(
        anchor_spec(Some("  "), Some(" x ")).unwrap(),
        Some((Placement::After, "x"))
    );
    assert_eq!(
        anchor_spec(Some(" x "), None).unwrap(),
        Some((Placement::Before, "x"))
    );
    assert_eq!(anchor_spec(Some(""), None).unwrap(), None);
}

#[test]
fn a_placed_add_whose_anchor_is_gone_adds_nothing() {
    let f = Fixture::new();
    queue_alpha(&f, 2);
    let before = queue_order(&f);
    let new = [f.ticket("alpha", "8")];
    let gone = QueuePlace::Anchor(QueueAnchor {
        placement: Placement::After,
        item_id: crate::new_id(),
        label: "alpha#404".into(),
    });
    let err = add_items_at(
        &f.conn,
        &f.repo("alpha"),
        &new,
        "main",
        DEFAULT_WORKFLOW,
        false,
        Some(&gone),
    )
    .unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    assert_eq!(queue_order(&f), before);
}

#[test]
fn move_items_moves_a_block_before_or_after_an_anchor() {
    let f = Fixture::new();
    queue_alpha(&f, 5);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;

    move_items_to(
        &f.conn,
        &[id("5"), id("4")],
        &anchored(Placement::Before, id("2")),
    )
    .unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#1", "alpha#5", "alpha#4", "alpha#2", "alpha#3"]
    );
    // A repeated id counts once.
    move_items_to(
        &f.conn,
        &[id("1"), id("2"), id("1")],
        &anchored(Placement::After, id("3")),
    )
    .unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#5", "alpha#4", "alpha#3", "alpha#1", "alpha#2"]
    );
}

#[test]
fn move_items_refuses_an_anchor_in_the_block_or_an_unknown_id() {
    let f = Fixture::new();
    queue_alpha(&f, 3);
    let before = queue_order(&f);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;

    let err = move_items_to(
        &f.conn,
        &[id("1"), id("2")],
        &anchored(Placement::After, id("2")),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("relative to itself"), "{err}");
    let err = move_items_to(
        &f.conn,
        &[id("1"), crate::new_id()],
        &anchored(Placement::After, id("3")),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("not found"), "{err}");
    let err = move_items_to(
        &f.conn,
        &[id("1")],
        &anchored(Placement::After, crate::new_id()),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("not found"), "{err}");
    assert_eq!(queue_order(&f), before);
}

#[test]
fn move_items_to_first_goes_ahead_of_the_first_not_started_item() {
    let f = Fixture::new();
    queue_alpha(&f, 7);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;
    set_state(&f.conn, &id("1"), QueueState::Running, None).unwrap();
    set_state(&f.conn, &id("2"), QueueState::Gated, None).unwrap();
    set_state(&f.conn, &id("3"), QueueState::Approved, None).unwrap();
    set_state(&f.conn, &id("4"), QueueState::Merging, None).unwrap();
    set_state(&f.conn, &id("6"), QueueState::Ready, None).unwrap();

    move_items_to(&f.conn, &[id("7"), id("6")], &QueuePlace::First).unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#1", "alpha#2", "alpha#3", "alpha#4", "alpha#7", "alpha#6", "alpha#5"]
    );
}

#[test]
fn move_items_to_first_goes_ahead_of_a_ready_item() {
    let f = Fixture::new();
    queue_alpha(&f, 3);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;
    set_state(&f.conn, &id("1"), QueueState::Running, None).unwrap();
    set_state(&f.conn, &id("2"), QueueState::Ready, None).unwrap();

    move_items_to(&f.conn, &[id("3")], &QueuePlace::First).unwrap();
    assert_eq!(queue_order(&f), ["alpha#1", "alpha#3", "alpha#2"]);
}

#[test]
fn move_items_to_first_with_nothing_else_not_started_changes_nothing() {
    let f = Fixture::new();
    queue_alpha(&f, 3);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;
    set_state(&f.conn, &id("2"), QueueState::Running, None).unwrap();
    set_state(&f.conn, &id("3"), QueueState::Gated, None).unwrap();

    move_items_to(&f.conn, &[id("1")], &QueuePlace::First).unwrap();
    assert_eq!(queue_order(&f), ["alpha#1", "alpha#2", "alpha#3"]);
}

#[test]
fn move_items_to_last_goes_behind_every_item() {
    let f = Fixture::new();
    queue_alpha(&f, 4);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;
    set_state(&f.conn, &id("4"), QueueState::Running, None).unwrap();

    move_items_to(&f.conn, &[id("2"), id("1")], &QueuePlace::Last).unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#3", "alpha#4", "alpha#2", "alpha#1"]
    );
}

#[test]
fn a_placed_add_first_or_last_reports_the_placement_without_an_anchor() {
    let f = Fixture::new();
    queue_alpha(&f, 3);
    let id = |n: &str| resolve_item(&f.conn, &format!("alpha#{n}")).unwrap().id;
    set_state(&f.conn, &id("1"), QueueState::Running, None).unwrap();

    let new = [f.ticket("alpha", "8"), f.ticket("alpha", "9")];
    let report = add_items_at(
        &f.conn,
        &f.repo("alpha"),
        &new,
        "main",
        DEFAULT_WORKFLOW,
        false,
        Some(&QueuePlace::First),
    )
    .unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#1", "alpha#8", "alpha#9", "alpha#2", "alpha#3"]
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["placed"], json!({"placement": "first"}));

    let new = [f.ticket("alpha", "10")];
    let report = add_items_at(
        &f.conn,
        &f.repo("alpha"),
        &new,
        "main",
        DEFAULT_WORKFLOW,
        false,
        Some(&QueuePlace::Last),
    )
    .unwrap();
    assert_eq!(
        queue_order(&f),
        ["alpha#1", "alpha#8", "alpha#9", "alpha#2", "alpha#3", "alpha#10"]
    );
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["placed"], json!({"placement": "last"}));
}

#[test]
fn place_spec_takes_exactly_one_placement() {
    let err = place_spec(Some("1"), Some("2"), false, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not both"), "{err}");
    for (before, after, first, last) in [
        (None, None, true, true),
        (Some("1"), None, true, false),
        (None, Some("1"), false, true),
    ] {
        let err = place_spec(before, after, first, last)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only one"), "{err}");
    }
    assert_eq!(place_spec(None, None, false, false).unwrap(), None);
    assert_eq!(
        place_spec(Some(" "), None, true, false).unwrap(),
        Some(PlaceSpec::First)
    );
    assert_eq!(
        place_spec(None, Some(""), false, true).unwrap(),
        Some(PlaceSpec::Last)
    );
    assert_eq!(
        place_spec(None, Some(" x "), false, false).unwrap(),
        Some(PlaceSpec::Anchor(Placement::After, "x"))
    );
}

#[test]
fn resolve_place_refuses_two_placements_before_an_add_writes_anything() {
    let f = Fixture::new();
    queue_alpha(&f, 2);
    let before = queue_order(&f);
    f.ticket("alpha", "8");
    let err = resolve_place(&f.conn, Some("1"), None, true, false)
        .unwrap_err()
        .to_string();
    assert!(err.contains("only one"), "{err}");
    assert_eq!(queue_order(&f), before);
    assert_eq!(
        resolve_place(&f.conn, None, None, true, false).unwrap(),
        Some(QueuePlace::First)
    );
}

#[test]
fn remove_deletes_but_refuses_active_states() {
    let f = Fixture::new();
    let a = f.ticket("alpha", "1");
    f.queue("alpha", &[&a], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    for state in [
        QueueState::Running,
        QueueState::Gated,
        QueueState::Approved,
        QueueState::Merging,
    ] {
        set_state(&f.conn, &item.id, state, None).unwrap();
        let err = remove_item(&f.conn, &item.id).unwrap_err().to_string();
        assert!(err.contains("cancel its run"), "{err}");
    }
    set_state(&f.conn, &item.id, QueueState::Parked, Some("x")).unwrap();
    assert_eq!(remove_item(&f.conn, &item.id).unwrap().id, item.id);
    assert!(list_items(&f.conn).unwrap().is_empty());
}

#[test]
fn remove_still_deletes_finished_items() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.queue("alpha", &[&a, &b], "main");
    for (spec, state) in [
        ("alpha#1", QueueState::Merged),
        ("alpha#2", QueueState::Closed),
    ] {
        let item = resolve_item(&f.conn, spec).unwrap();
        set_state(&f.conn, &item.id, state, None).unwrap();
        assert_eq!(remove_item(&f.conn, &item.id).unwrap().id, item.id);
    }
    assert!(list_items(&f.conn).unwrap().is_empty());
}

/// Set workflow run `run_id`'s status.
fn set_run_status(f: &Fixture, run_id: &str, status: &str) {
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = ?1 WHERE id = ?2",
            rusqlite::params![status, run_id],
        )
        .unwrap();
}

#[test]
fn remove_takes_a_gated_item_whose_run_was_cancelled() {
    // No runner: the item stays `gated` (#3952).
    let f = Fixture::new();
    running_item_with_run(&f, "cancelled");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_state(&f.conn, &id, QueueState::Gated, None).unwrap();
    assert_eq!(remove_item(&f.conn, &id).unwrap().id, id);
    assert!(find_item(&f.conn, &id).unwrap().is_none());
}

#[test]
fn remove_takes_a_running_item_whose_run_ended() {
    for status in ["failed", "completed", "stopped"] {
        let f = Fixture::new();
        running_item_with_run(&f, status);
        let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
        assert_eq!(remove_item(&f.conn, &id).unwrap().id, id, "{status}");
        assert!(find_item(&f.conn, &id).unwrap().is_none(), "{status}");
    }
}

#[test]
fn remove_takes_a_running_item_whose_run_row_is_gone() {
    let f = Fixture::new();
    running_item_with_run(&f, "running");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    f.conn
        .execute("DELETE FROM workflow_runs WHERE id = 'run1'", [])
        .unwrap();
    assert_eq!(remove_item(&f.conn, &id).unwrap().id, id);
}

#[test]
fn remove_refuses_an_item_whose_run_is_in_flight() {
    let f = Fixture::new();
    running_item_with_run(&f, "running");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    let err = remove_item(&f.conn, &id).unwrap_err().to_string();
    assert!(
        err.contains("cancel its run") && err.contains("running"),
        "{err}"
    );

    // Waiting at a gate.
    set_run_status(&f, "run1", "waiting");
    insert_waiting_gate(&f.conn, "run1", "human_approval");
    set_state(&f.conn, &id, QueueState::Gated, None).unwrap();
    let err = remove_item(&f.conn, &id).unwrap_err().to_string();
    assert!(
        err.contains("cancel its run") && err.contains("gated"),
        "{err}"
    );
    assert!(find_item(&f.conn, &id).unwrap().is_some());

    // Cancelled: removable at once.
    set_run_status(&f, "run1", "cancelled");
    assert_eq!(remove_item(&f.conn, &id).unwrap().id, id);
}

#[test]
fn remove_refuses_an_item_whose_failed_run_has_a_pending_resume() {
    let f = Fixture::new();
    running_item_with_run(&f, "failed");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    crate::workflow::manager::usage_resume::record_usage_limit(
        &f.conn,
        "run1",
        "2099-01-01T00:00:00Z",
    )
    .unwrap();
    let err = remove_item(&f.conn, &id).unwrap_err().to_string();
    assert!(err.contains("cancel its run"), "{err}");
    assert!(find_item(&f.conn, &id).unwrap().is_some());
}

#[test]
fn remove_refuses_an_item_whose_runs_engine_died() {
    let f = Fixture::new();
    running_item_with_run(&f, "needs_resume");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    let err = remove_item(&f.conn, &id).unwrap_err().to_string();
    assert!(
        err.contains("engine died") && err.contains("start the queue runner"),
        "{err}"
    );
    assert!(find_item(&f.conn, &id).unwrap().is_some());
}

#[test]
fn remove_checks_a_merging_items_merge_run() {
    let f = Fixture::new();
    // The ticket run completed; only the merge run counts while merging.
    running_item_with_run(&f, "completed");
    crate::test_helpers::insert_test_wf_run(&f.conn, "merge1", "verify-and-merge", "running", None);
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_merge_run(&f.conn, &id, Some("merge1")).unwrap();
    set_state(&f.conn, &id, QueueState::Merging, None).unwrap();
    let err = remove_item(&f.conn, &id).unwrap_err().to_string();
    assert!(
        err.contains("cancel its run") && err.contains("merging"),
        "{err}"
    );

    set_run_status(&f, "merge1", "cancelled");
    assert_eq!(remove_item(&f.conn, &id).unwrap().id, id);
}

#[test]
fn remove_refuses_an_active_item_with_no_run_recorded() {
    let f = Fixture::new();
    running_item_with_run(&f, "cancelled");
    // alpha#2 is `running` before the runner recorded its run; alpha#3 is approved.
    let two = resolve_item(&f.conn, "alpha#2").unwrap().id;
    set_state(&f.conn, &two, QueueState::Running, None).unwrap();
    let three = resolve_item(&f.conn, "alpha#3").unwrap().id;
    set_state(&f.conn, &three, QueueState::Approved, None).unwrap();
    for id in [&two, &three] {
        let err = remove_item(&f.conn, id).unwrap_err().to_string();
        assert!(err.contains("cancel its run"), "{err}");
    }
}

#[test]
fn remove_items_with_an_in_flight_run_removes_nothing() {
    let f = Fixture::new();
    running_item_with_run(&f, "cancelled");
    crate::test_helpers::insert_test_wf_run(&f.conn, "run2", "ticket-to-pr", "running", None);
    let two = resolve_item(&f.conn, "alpha#2").unwrap().id;
    set_run(&f.conn, &two, "run2").unwrap();
    set_state(&f.conn, &two, QueueState::Running, None).unwrap();

    let err = remove_items(&f.conn, &["alpha#1".to_string(), "alpha#2".to_string()])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("alpha#2") || err.contains("cancel its run"),
        "{err}"
    );
    assert_eq!(list_items(&f.conn).unwrap().len(), 4);
}

#[test]
fn remove_keeps_an_item_started_since_it_was_read() {
    let f = Fixture::new();
    let a = f.ticket("alpha", "1");
    f.queue("alpha", &[&a], "main");
    // The stale copy is the remover's read; the state change is a runner starting the item.
    let stale = resolve_item(&f.conn, "alpha#1").unwrap();
    set_state(&f.conn, &stale.id, QueueState::Running, None).unwrap();
    let err = remove_item(&f.conn, &stale.id).unwrap_err().to_string();
    assert!(
        err.contains("cancel its run") && err.contains("running"),
        "{err}"
    );
    assert_eq!(list_items(&f.conn).unwrap().len(), 1);
}

#[test]
fn remove_reports_an_item_removed_since_it_was_read() {
    let f = Fixture::new();
    let a = f.ticket("alpha", "1");
    f.queue("alpha", &[&a], "main");
    let stale = resolve_item(&f.conn, "alpha#1").unwrap();
    remove_item(&f.conn, &stale.id).unwrap();
    let err = remove_item(&f.conn, &stale.id).unwrap_err().to_string();
    assert!(err.contains("not found"), "{err}");
}

#[test]
fn resolve_item_accepts_each_form_and_reports_ambiguity() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "5"), f.ticket("beta", "5"));
    let only = f.ticket("alpha", "6");
    f.queue("alpha", &[&a, &only], "main");
    f.queue("beta", &[&b], "main");

    assert_eq!(resolve_item(&f.conn, "alpha#5").unwrap().repo_slug, "alpha");
    assert_eq!(resolve_item(&f.conn, "beta#5").unwrap().repo_slug, "beta");
    assert_eq!(resolve_item(&f.conn, "6").unwrap().ticket_source_id, "6");
    assert_eq!(resolve_item(&f.conn, "#6").unwrap().ticket_source_id, "6");
    assert_eq!(resolve_item(&f.conn, &a.id).unwrap().repo_slug, "alpha");
    let item = resolve_item(&f.conn, "beta#5").unwrap();
    assert_eq!(resolve_item(&f.conn, &item.id).unwrap().id, item.id);

    let err = resolve_item(&f.conn, "5").unwrap_err().to_string();
    assert!(err.contains("alpha#5") && err.contains("beta#5"), "{err}");
    assert!(resolve_item(&f.conn, "99").is_err());
}

#[test]
fn status_json_lists_state_and_waiting_dependencies() {
    let f = Fixture::new();
    let (dep, item) = (f.ticket("beta", "9"), f.ticket("alpha", "2"));
    f.block(&dep, &item);
    f.queue("alpha", &[&item], "release/1.0");
    let json = status_json(
        &f.refresh(&FakeLookup::default()),
        &runner::RunnerStatus::default(),
    );
    assert_eq!(json["runner"]["running"], false);
    let first = &json["items"][0];
    assert_eq!(first["state"], "pending");
    assert_eq!(first["repo"], "alpha");
    assert_eq!(first["ticket"], "2");
    assert_eq!(first["waiting_on"][0]["repo"], "beta");
    assert_eq!(first["waiting_on"][0]["ticket"], "9");
    assert_eq!(first["waiting_on"][0]["reason"], "not_merged");
    assert_eq!(
        status_json(&[], &runner::RunnerStatus::default())["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn queue_state_round_trips_through_strings() {
    for s in QueueState::ALL {
        assert_eq!(s.as_str().parse::<QueueState>().unwrap(), s);
    }
    assert!("nope".parse::<QueueState>().is_err());
}

#[test]
fn only_merged_closed_and_cancelled_items_are_finished() {
    let finished: Vec<_> = QueueState::ALL
        .into_iter()
        .filter(|s| s.is_finished())
        .collect();
    // A handed-off item (#4076) is finished too: a person merges its PR.
    assert_eq!(
        finished,
        [
            QueueState::Merged,
            QueueState::Closed,
            QueueState::HandedOff,
            QueueState::Cancelled
        ]
    );
    // Merged and closed (as already fixed, #3891) count as done for the items waiting on them.
    // A handed-off one doesn't: they wait for its PR to merge.
    let done: Vec<_> = QueueState::ALL
        .into_iter()
        .filter(|s| s.is_done())
        .collect();
    assert_eq!(done, [QueueState::Merged, QueueState::Closed]);
    assert!(finished.iter().all(|s| !s.is_left_to_run()));
}

#[test]
fn add_resolved_reports_a_failed_merged_pr_lookup_and_still_queues() {
    let f = Fixture::new();
    let a = f.ticket("alpha", "1");
    let repo = f.repo("alpha");
    let lookup = FakeLookup {
        fail: true,
        ..Default::default()
    };
    let report = add_resolved(
        &f.conn,
        &repo,
        &[a],
        None,
        None,
        UmbrellaRule::Skip,
        &lookup,
        false,
    )
    .unwrap();
    assert_eq!(report.added.len(), 1);
    assert!(report.skipped.is_empty());
    assert_eq!(report.lookup_failed.len(), 1);
    assert_eq!(report.lookup_failed[0].ticket, "alpha#1");
    assert!(
        report.lookup_failed[0].reason.contains("gh unavailable"),
        "{}",
        report.lookup_failed[0].reason
    );
}

#[test]
fn remove_items_resolves_everything_before_deleting() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.queue("alpha", &[&a, &b], "main");
    let specs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    // A typo after a valid spec removes nothing.
    assert!(remove_items(&f.conn, &specs(&["alpha#1", "alpha#99"])).is_err());
    assert_eq!(list_items(&f.conn).unwrap().len(), 2);

    // So does an active item later in the list.
    let two = resolve_item(&f.conn, "alpha#2").unwrap();
    set_state(&f.conn, &two.id, QueueState::Running, None).unwrap();
    let err = remove_items(&f.conn, &specs(&["alpha#1", "alpha#2"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("cancel its run"), "{err}");
    assert_eq!(list_items(&f.conn).unwrap().len(), 2);

    set_state(&f.conn, &two.id, QueueState::Parked, Some("x")).unwrap();
    // Two specs for one item remove it once.
    let removed = remove_items(&f.conn, &specs(&["alpha#1", "alpha#2", two.id.as_str()])).unwrap();
    assert_eq!(removed.len(), 2);
    assert!(list_items(&f.conn).unwrap().is_empty());
}

fn gh_repo() -> Repo {
    Repo {
        id: "r1".into(),
        slug: "alpha".into(),
        local_path: "/tmp/alpha".into(),
        remote_url: "https://github.com/test/alpha.git".into(),
        default_branch: "main".into(),
        workspace_dir: "/tmp/ws".into(),
        created_at: "2024-01-01T00:00:00Z".into(),
        model: None,
        allow_agent_issue_creation: false,
        runtime_overrides: None,
    }
}

fn unrelated_prs(n: usize) -> Vec<serde_json::Value> {
    (0..n)
        .map(|i| serde_json::json!({"number": i + 1000, "body": "", "closingIssuesReferences": []}))
        .collect()
}

#[test]
fn a_full_merged_listing_without_a_match_is_an_error() {
    let lookup = GhMergeLookup::with_fetch(Box::new(|_, _, _| {
        Ok(unrelated_prs(crate::github::MERGED_PR_LIMIT))
    }));
    let err = lookup.merged_pr_into(&gh_repo(), "7", "main").unwrap_err();
    assert!(err.to_string().contains("may be missing"), "{err}");
}

#[test]
fn a_short_merged_listing_without_a_match_is_none() {
    let lookup = GhMergeLookup::with_fetch(Box::new(|_, _, _| Ok(unrelated_prs(3))));
    assert_eq!(
        lookup.merged_pr_into(&gh_repo(), "7", "main").unwrap(),
        None
    );
}

#[test]
fn a_full_merged_listing_with_a_match_is_found() {
    let lookup = GhMergeLookup::with_fetch(Box::new(|_, _, _| {
        let mut prs = unrelated_prs(crate::github::MERGED_PR_LIMIT - 1);
        prs.push(serde_json::json!({
            "number": 42, "body": "", "closingIssuesReferences": [{"number": 7}]
        }));
        Ok(prs)
    }));
    assert_eq!(
        lookup.merged_pr_into(&gh_repo(), "7", "main").unwrap(),
        Some(42)
    );
}

#[test]
fn a_failed_merged_listing_is_fetched_once_per_repo_and_base() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let lookup = GhMergeLookup::with_fetch(Box::new(move |_, _, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        Err(ConductorError::TicketSync("gh auth expired".into()))
    }));
    for ticket in ["1", "2", "3"] {
        let err = lookup
            .merged_pr_into(&gh_repo(), ticket, "main")
            .unwrap_err();
        assert!(err.to_string().contains("gh auth expired"), "{err}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(lookup.merged_pr_into(&gh_repo(), "1", "release/1").is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn branch_prs() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"number": 41, "body": "", "headRefName": "feat/tkt-1-x"}),
        serde_json::json!({"number": 42, "body": "", "headRefName": "feat/tkt-2-y"}),
    ]
}

#[test]
fn merged_pr_of_matches_by_number_or_branch() {
    let lookup = GhMergeLookup::with_fetch(Box::new(|_, _, _| Ok(branch_prs())));
    let repo = gh_repo();
    assert_eq!(
        lookup.merged_pr_of(&repo, Some(42), None, "main").unwrap(),
        Some(42)
    );
    assert_eq!(
        lookup
            .merged_pr_of(&repo, None, Some("feat/tkt-1-x"), "main")
            .unwrap(),
        Some(41)
    );
    assert_eq!(
        lookup
            .merged_pr_of(&repo, Some(7), Some("feat/other"), "main")
            .unwrap(),
        None
    );
}

#[test]
fn merged_pr_of_with_a_full_listing_and_no_match_is_an_error() {
    let lookup = GhMergeLookup::with_fetch(Box::new(|_, _, _| {
        Ok(unrelated_prs(crate::github::MERGED_PR_LIMIT))
    }));
    let err = lookup
        .merged_pr_of(&gh_repo(), None, Some("feat/tkt-1-x"), "main")
        .unwrap_err();
    assert!(err.to_string().contains("may be missing"), "{err}");
}

#[test]
fn merged_pr_of_without_a_pr_or_branch_does_not_fetch() {
    let lookup = GhMergeLookup::with_fetch(Box::new(|_, _, _| panic!("no fetch expected")));
    assert_eq!(
        lookup.merged_pr_of(&gh_repo(), None, None, "main").unwrap(),
        None
    );
}

#[test]
fn forget_makes_the_next_lookup_fetch_again() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let lookup = GhMergeLookup::with_fetch(Box::new(move |_, _, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(branch_prs())
    }));
    let repo = gh_repo();
    lookup.merged_pr_of(&repo, Some(41), None, "main").unwrap();
    lookup.merged_pr_into(&repo, "7", "main").unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one listing answers both");
    lookup.forget();
    lookup.merged_pr_of(&repo, Some(41), None, "main").unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn add_resolved_skips_an_umbrella_and_queues_its_parts() {
    let f = Fixture::new();
    let u = f.ticket("alpha", "10");
    let p1 = f.ticket_with_body("alpha", "11", "Part 1/3 of #10\n\nwork");
    let p2 = f.ticket_with_body("alpha", "12", "Part 2/3 of #10\n\nwork");
    f.ticket_with_body("alpha", "13", "Part 3/3 of #10\n\nwork");
    f.conn
        .execute(
            "UPDATE tickets SET state = 'closed' WHERE source_id = '13'",
            [],
        )
        .unwrap();
    let repo = f.repo("alpha");
    // A lookup for the umbrella would fail the test.
    let lookup = FakeLookup::default();
    let report = add_resolved(
        &f.conn,
        &repo,
        &[u, p1, p2],
        None,
        None,
        UmbrellaRule::Skip,
        &lookup,
        false,
    )
    .unwrap();
    let added: Vec<_> = report.added.iter().map(|i| i.label()).collect();
    assert_eq!(added, ["alpha#11", "alpha#12"]);
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(report.skipped[0].ticket, "alpha#10");
    assert_eq!(report.skipped[0].reason, "umbrella of #11, #12, #13");
    assert_eq!(
        lookup.calls.get(),
        2,
        "no merged-PR lookup for the umbrella"
    );
}

#[test]
fn a_part_outside_the_input_still_marks_the_umbrella() {
    let f = Fixture::new();
    let u = f.ticket("alpha", "10");
    f.ticket_with_body("alpha", "20", "Part 1/1 of #10");
    let repo = f.repo("alpha");
    let report = add_resolved(
        &f.conn,
        &repo,
        &[u],
        None,
        None,
        UmbrellaRule::Skip,
        &FakeLookup {
            forbidden: true,
            ..Default::default()
        },
        false,
    )
    .unwrap();
    assert!(report.added.is_empty());
    assert_eq!(report.skipped[0].reason, "umbrella of #20");
}

#[test]
fn cross_repo_part_names_its_umbrella() {
    let f = Fixture::new();
    f.conn
        .execute(
            "UPDATE repos SET remote_url = 'https://github.com/o/alpha.git' WHERE id = 'r1'",
            [],
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE repos SET remote_url = 'https://github.com/o/beta.git' WHERE id = 'r2'",
            [],
        )
        .unwrap();
    let u = f.ticket("alpha", "10");
    f.ticket_with_body("beta", "5", "Part 1/1 of o/alpha#10");
    let repo = f.repo("alpha");
    let report = add_resolved(
        &f.conn,
        &repo,
        &[u],
        None,
        None,
        UmbrellaRule::Skip,
        &FakeLookup::default(),
        false,
    )
    .unwrap();
    assert_eq!(report.skipped[0].reason, "umbrella of beta#5");
}

#[test]
fn two_cross_repo_parts_naming_one_remote_both_mark_the_umbrella() {
    let f = Fixture::new();
    f.conn
        .execute(
            "UPDATE repos SET remote_url = 'https://github.com/o/alpha.git' WHERE id = 'r1'",
            [],
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE repos SET remote_url = 'https://github.com/o/beta.git' WHERE id = 'r2'",
            [],
        )
        .unwrap();
    let u = f.ticket("alpha", "10");
    f.ticket_with_body("beta", "5", "Part 1/2 of o/alpha#10");
    f.ticket_with_body("beta", "6", "Part 2/2 of O/Alpha#10");
    let repo = f.repo("alpha");
    let report = add_resolved(
        &f.conn,
        &repo,
        &[u],
        None,
        None,
        UmbrellaRule::Skip,
        &FakeLookup::default(),
        false,
    )
    .unwrap();
    assert_eq!(report.skipped[0].reason, "umbrella of beta#5, beta#6");
}

#[test]
fn named_umbrella_is_refused_without_force() {
    let f = Fixture::new();
    let u = f.ticket("alpha", "10");
    let plain = f.ticket("alpha", "30");
    f.ticket_with_body("alpha", "11", "Part 1/1 of #10");
    let repo = f.repo("alpha");
    let lookup = FakeLookup::default();
    let err = add_resolved(
        &f.conn,
        &repo,
        &[plain.clone(), u.clone()],
        None,
        None,
        UmbrellaRule::Refuse,
        &lookup,
        false,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("alpha#10") && err.contains("umbrella of #11"),
        "{err}"
    );
    assert!(list_items(&f.conn).unwrap().is_empty(), "all or nothing");
    let report = add_resolved(
        &f.conn,
        &repo,
        &[plain, u],
        None,
        None,
        UmbrellaRule::Allow,
        &lookup,
        false,
    )
    .unwrap();
    assert_eq!(report.added.len(), 2);
}

#[test]
fn enqueue_tickets_refuses_an_umbrella_unless_forced() {
    let f = Fixture::new();
    f.ticket("alpha", "10");
    f.ticket_with_body("alpha", "11", "Part 1/1 of #10");
    let repo = f.repo("alpha");
    let specs = ["10".to_string()];
    let lookup = FakeLookup::default();
    let err = enqueue(
        &f.conn,
        &repo,
        AddSource::Tickets(&specs),
        None,
        None,
        false,
        false,
        &lookup,
        false,
        None,
    )
    .unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)));
    let report = enqueue(
        &f.conn,
        &repo,
        AddSource::Tickets(&specs),
        None,
        None,
        true,
        false,
        &lookup,
        false,
        None,
    )
    .unwrap();
    assert_eq!(report.added.len(), 1);
}

#[test]
fn a_quoted_or_self_naming_header_is_not_an_umbrella() {
    let f = Fixture::new();
    let a = f.ticket("alpha", "10");
    f.ticket_with_body("alpha", "11", "> Part 1/1 of #10");
    f.ticket_with_body("alpha", "12", "```\nPart 1/1 of #10\n```");
    let b = f.ticket_with_body("alpha", "13", "Part 1/1 of #13");
    let repo = f.repo("alpha");
    let map = crate::tickets::umbrella_parts(&f.conn, &repo, &[a, b]).unwrap();
    assert!(map.is_empty(), "{map:?}");
}

#[test]
fn approve_item_resumes_only_an_item_parked_for_sign_off() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    assert_eq!(item.sign_off, None);
    assert_eq!(item.merge_run_id, None);

    // Not parked: refused, with its state.
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &FakeLookup::default(),
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("is pending, not waiting for a sign-off"),
        "{err}"
    );

    // Parked for another reason: refused, with the reason.
    set_state(
        &f.conn,
        &item.id,
        QueueState::Parked,
        Some("checks failing"),
    )
    .unwrap();
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &FakeLookup::default(),
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("it failed for another reason (checks failing)"),
        "{err}"
    );

    // Parked for sign-off, but the repo's verify-and-merge predates the input: refused, and
    // the item stays parked.
    crate::test_helpers::write_merge_def(f.alpha_dir.path(), false);
    set_state(
        &f.conn,
        &item.id,
        QueueState::Parked,
        Some("needs sign-off"),
    )
    .unwrap();
    set_sign_off(&f.conn, &item.id, Some(SignOff::Needed)).unwrap();
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &FakeLookup::default(),
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("has no `sign_off` input"), "{err}");
    assert_eq!(
        resolve_item(&f.conn, "alpha#1").unwrap().state,
        QueueState::Parked
    );
    crate::test_helpers::write_merge_def(f.alpha_dir.path(), true);

    // Parked for sign-off: back to approved with the sign-off given and no reason.
    set_state(
        &f.conn,
        &item.id,
        QueueState::Parked,
        Some("needs sign-off"),
    )
    .unwrap();
    set_sign_off(&f.conn, &item.id, Some(SignOff::Needed)).unwrap();
    let approval = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &FakeLookup::default(),
        crate::queue::Actor::Person,
    )
    .unwrap();
    assert!(!approval.check_overridden && approval.passed_over.is_empty());
    let approved = approval.item;
    assert_eq!(approved.state, QueueState::Approved);
    assert_eq!(approved.sign_off, Some(SignOff::Given));
    assert_eq!(approved.parked_reason, None);

    // A second approve finds it approved already.
    let err = approve_item(
        &f.conn,
        &f.config,
        "alpha#1",
        &FakeLookup::default(),
        crate::queue::Actor::Person,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("is approved"), "{err}");
}

/// `queue status --json` shows the stuck signs of an item's run and of a run below it (#4090),
/// as a field: the item's state stays, and an item without a sign has no such field.
#[test]
fn status_json_shows_the_stuck_signs_of_an_items_runs() {
    let f = Fixture::new();
    let one = f.ticket("alpha", "1");
    let two = f.ticket("alpha", "2");
    f.queue("alpha", &[&one, &two], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    crate::test_helpers::insert_test_wf_run(&f.conn, "trun", "ticket-to-pr", "running", None);
    crate::test_helpers::insert_test_wf_run(&f.conn, "crun", "implement-wf", "running", None);
    crate::queue::cost::tests::link_child(&f.conn, "trun", "crun");
    set_run(&f.conn, &item.id, "trun").unwrap();
    let seen = crate::workflow::stuck_signs::StuckSignSeen {
        sign: crate::workflow::stuck_signs::StuckSign::NoChange,
        run_id: "crun".to_string(),
        step_name: "implement".to_string(),
        iteration: 0,
        step_id: "step-1".to_string(),
        agent_run_id: Some("agent-1".to_string()),
        detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".to_string(),
        turn: 20,
        seen_at: "2026-01-01T00:10:00+00:00".to_string(),
    };
    assert!(crate::workflow::stuck_signs::record(&f.conn, &seen).unwrap());

    let entries = refresh(&f.conn, &f.config, &FakeLookup::default()).unwrap();
    let json = status_json(&entries, &runner::RunnerStatus::default());
    let of = |ticket: &str| {
        json["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["ticket"] == ticket)
            .cloned()
            .unwrap()
    };
    let signs = &of("1")["stuck_signs"];
    assert_eq!(signs.as_array().map(Vec::len), Some(1), "{json}");
    assert_eq!(signs[0]["sign"], "no_change");
    assert_eq!(signs[0]["run_id"], "crun");
    assert_eq!(signs[0]["step_name"], "implement");
    assert_eq!(
        signs[0]["detail"],
        "no change to the worktree in 20 turns (turns 1\u{2013}20)"
    );
    assert_eq!(signs[0]["turn"], 20);
    assert!(of("2").get("stuck_signs").is_none(), "{json}");
}

#[test]
fn merge_run_and_sign_off_round_trip_and_show_in_status_json() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    crate::test_helpers::insert_test_wf_run(&f.conn, "mrun", "verify-and-merge", "running", None);
    set_merge_run(&f.conn, &item.id, Some("mrun")).unwrap();
    set_sign_off(&f.conn, &item.id, Some(SignOff::Given)).unwrap();
    let got = get_item(&f.conn, &item.id).unwrap();
    assert_eq!(got.merge_run_id.as_deref(), Some("mrun"));
    assert_eq!(got.sign_off, Some(SignOff::Given));

    let entries = refresh(&f.conn, &f.config, &FakeLookup::default()).unwrap();
    let json = status_json(&entries, &runner::RunnerStatus::default());
    assert_eq!(json["items"][0]["merge_run_id"], "mrun");
    assert_eq!(json["items"][0]["sign_off"], "given");

    // The run can be deleted, and the item still names it: it reads as missing.
    f.conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    f.conn
        .execute("DELETE FROM workflow_runs WHERE id = 'mrun'", [])
        .unwrap();
    let got = get_item(&f.conn, &item.id).unwrap();
    assert_eq!(got.merge_run_id.as_deref(), Some("mrun"));
}

/// A waiting gate step of `gate_type` in `run_id`, with a prompt.
fn insert_waiting_gate(conn: &Connection, run_id: &str, gate_type: &str) {
    conn.execute(
        "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
         position, started_at, iteration, gate_type, gate_prompt) \
         VALUES (?1, ?2, 'human_review', 'gate', 'waiting', 0, '2026-01-01T00:00:00Z', 0, ?3, \
         'Check it on a phone')",
        rusqlite::params![format!("{run_id}-{gate_type}"), run_id, gate_type],
    )
    .unwrap();
}

#[test]
fn a_merge_waiting_for_a_person_shows_its_gate_in_status() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    crate::test_helpers::insert_test_wf_run(&f.conn, "mrun", "verify-and-merge", "running", None);
    set_merge_run(&f.conn, &item.id, Some("mrun")).unwrap();
    set_state(&f.conn, &item.id, QueueState::Merging, None).unwrap();
    let gate_json = || {
        let entries = f.refresh(&FakeLookup::default());
        assert_eq!(entries[0].item.state, QueueState::Merging);
        status_json(&entries, &runner::RunnerStatus::default())["items"][0]["waiting_gate"].clone()
    };
    assert!(gate_json().is_null());

    // Nobody has to answer a gate conductor decides itself.
    insert_waiting_gate(&f.conn, "mrun", "pr_checks");
    insert_waiting_gate(&f.conn, "mrun", "quality_gate");
    assert!(gate_json().is_null());

    insert_waiting_gate(&f.conn, "mrun", "human_review");
    assert_eq!(
        gate_json(),
        json!({
            "run_id": "mrun",
            "step_id": "mrun-human_review",
            "step_name": "human_review",
            "gate_type": "human_review",
            "prompt": "Check it on a phone",
            "waiting_since": "2026-01-01T00:00:00Z",
        })
    );

    // Answered: the gate is gone from the status, and the item is still merging.
    f.conn
        .execute(
            "UPDATE workflow_run_steps SET status = 'completed' WHERE id = 'mrun-human_review'",
            [],
        )
        .unwrap();
    assert!(gate_json().is_null());
}

#[test]
fn a_gate_in_a_child_run_is_shown_with_the_childs_run_id() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    crate::test_helpers::insert_test_wf_run(&f.conn, "mrun", "verify-and-merge", "running", None);
    crate::test_helpers::insert_test_wf_run(&f.conn, "kid", "iterate-pr", "waiting", None);
    f.conn
        .execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'mrun' WHERE id = 'kid'",
            [],
        )
        .unwrap();
    insert_waiting_gate(&f.conn, "kid", "human_approval");

    let gate_run = || {
        f.refresh(&FakeLookup::default())[0]
            .waiting_gate
            .as_ref()
            .map(|g| g.run_id.clone())
    };
    set_merge_run(&f.conn, &item.id, Some("mrun")).unwrap();
    set_state(&f.conn, &item.id, QueueState::Merging, None).unwrap();
    assert_eq!(gate_run().as_deref(), Some("kid"));

    // A gated ticket run shows its own run's gate, and other states show none.
    set_merge_run(&f.conn, &item.id, None).unwrap();
    set_run(&f.conn, &item.id, "mrun").unwrap();
    set_state(&f.conn, &item.id, QueueState::Gated, None).unwrap();
    assert_eq!(gate_run().as_deref(), Some("kid"));
    set_state(&f.conn, &item.id, QueueState::Running, None).unwrap();
    assert_eq!(gate_run(), None);
}

/// Other merges pass one whose run waits for a person, anywhere in its tree.
#[test]
fn a_merge_is_at_a_gate_only_while_a_person_must_answer() {
    let at_gate = |gate_type: &str, status: &str, answered: bool, in_child: bool| {
        let f = Fixture::new();
        let t = f.ticket("alpha", "1");
        f.queue("alpha", &[&t], "main");
        let item = resolve_item(&f.conn, "alpha#1").unwrap();
        for run in ["mrun", "kid"] {
            crate::test_helpers::insert_test_wf_run(&f.conn, run, "a-flow", "waiting", None);
        }
        f.conn
            .execute_batch(
                "UPDATE workflow_runs SET parent_workflow_run_id = 'mrun' WHERE id = 'kid'; \
                 UPDATE workflow_runs SET definition_snapshot = '[\"sync-base\"]' \
                 WHERE id = 'mrun';",
            )
            .unwrap();
        insert_waiting_gate(&f.conn, if in_child { "kid" } else { "mrun" }, gate_type);
        f.conn
            .execute(
                "UPDATE workflow_run_steps SET status = ?1, \
                 gate_approved_at = CASE WHEN ?2 THEN '2026-12-16T11:00:00Z' END",
                rusqlite::params![status, answered],
            )
            .unwrap();
        set_merge_run(&f.conn, &item.id, Some("mrun")).unwrap();
        set_state(&f.conn, &item.id, QueueState::Merging, None).unwrap();
        let item = get_item(&f.conn, &item.id).unwrap();
        pool_wait::merge_at_gate(&f.conn, &item).unwrap()
    };
    assert!(at_gate("human_approval", "waiting", false, false));
    assert!(at_gate("human_review", "waiting", false, true));
    assert!(!at_gate("human_approval", "waiting", true, false));
    assert!(!at_gate("human_approval", "completed", false, false));
    assert!(!at_gate("pr_checks", "waiting", false, false));
}

#[test]
fn item_worktree_is_none_without_a_recorded_or_existing_worktree() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let mut item = resolve_item(&f.conn, "alpha#1").unwrap();
    assert!(item_worktree(&f.conn, &f.config, &item).unwrap().is_none());
    item.worktree_id = Some("gone".into());
    assert!(item_worktree(&f.conn, &f.config, &item).unwrap().is_none());
}

#[test]
fn item_worktree_error_names_the_worktree_and_item() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let mut item = resolve_item(&f.conn, "alpha#1").unwrap();
    item.worktree_id = Some("wt-broken".into());
    f.conn.execute("DROP TABLE worktrees", []).unwrap();
    let err = item_worktree(&f.conn, &f.config, &item)
        .unwrap_err()
        .to_string();
    assert!(err.contains("wt-broken"), "{err}");
    assert!(err.contains(&item.label()), "{err}");
}

#[test]
fn item_pr_url_is_none_without_a_pr_or_a_github_remote_and_names_the_pr_otherwise() {
    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let mut item = resolve_item(&f.conn, "alpha#1").unwrap();

    item.pr_number = None;
    assert_eq!(item_pr_url(&f.conn, &f.config, &item).unwrap(), None);

    item.pr_number = Some(42);
    assert_eq!(
        item_pr_url(&f.conn, &f.config, &item).unwrap().as_deref(),
        Some("https://github.com/test/repo/pull/42")
    );

    f.conn
        .execute(
            "UPDATE repos SET remote_url = 'https://example.com/test/repo.git' WHERE id = 'r1'",
            [],
        )
        .unwrap();
    assert_eq!(item_pr_url(&f.conn, &f.config, &item).unwrap(), None);
}

#[test]
fn parked_from_round_trips_and_the_park_fields_show_in_status_json() {
    for lane in [ParkedFrom::Run, ParkedFrom::Merge, ParkedFrom::Dependency] {
        assert_eq!(lane.as_str().parse::<ParkedFrom>(), Ok(lane));
    }
    assert!("elsewhere".parse::<ParkedFrom>().is_err());

    let f = Fixture::new();
    let t = f.ticket("alpha", "1");
    f.queue("alpha", &[&t], "main");
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    assert_eq!(item.parked_from, None);
    assert_eq!(item.parked_on, None);
    assert_eq!(item.resume_from_step, None);

    park_item(
        &f.conn,
        &item.id,
        "failed at verify: x",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    set_resume_from_step(&f.conn, &item.id, Some("verify")).unwrap();
    let got = get_item(&f.conn, &item.id).unwrap();
    assert_eq!(got.state, QueueState::Parked);
    assert_eq!(got.parked_from, Some(ParkedFrom::Run));
    assert_eq!(got.resume_from_step.as_deref(), Some("verify"));

    let entries = refresh(&f.conn, &f.config, &FakeLookup::default()).unwrap();
    let json = status_json(&entries, &runner::RunnerStatus::default());
    assert_eq!(json["items"][0]["parked_from"], "run");
    assert_eq!(json["items"][0]["parked_on"], Value::Null);
    assert_eq!(json["items"][0]["resume_from_step"], "verify");

    // Any state but parked drops the lane.
    set_state(&f.conn, &item.id, QueueState::Pending, None).unwrap();
    assert_eq!(get_item(&f.conn, &item.id).unwrap().parked_from, None);
}

#[test]
fn a_ready_item_shows_the_merge_into_its_base_that_holds_it() {
    let f = Fixture::new();
    let t: Vec<Ticket> = ["1", "2", "3", "4", "5"]
        .iter()
        .map(|n| f.ticket("alpha", n))
        .collect();
    let other_repo = f.ticket("beta", "9");
    // #1 and #2 come and go through the merge lane; #3 is ready for the same base, #4 for
    // another one, and #5 is blocked by #3.
    f.block(&t[2], &t[4]);
    f.queue("alpha", &[&t[0], &t[1], &t[2]], "main");
    f.queue("alpha", &[&t[3]], "release/1.0");
    f.queue("alpha", &[&t[4]], "main");
    f.queue("beta", &[&other_repo], "main");
    let set = |spec: &str, state: QueueState| {
        let item = resolve_item(&f.conn, spec).unwrap();
        set_state(&f.conn, &item.id, state, None).unwrap();
    };
    let held_by = |spec: &str| {
        let entries = f.refresh(&FakeLookup::default());
        let entry = entries.iter().find(|e| e.item.label() == spec).unwrap();
        entry.waiting_for_merge.as_ref().map(|m| {
            assert_eq!(entry.item.state, QueueState::Ready);
            (m.source_id.clone(), m.state)
        })
    };

    set("alpha#1", QueueState::Approved);
    set("alpha#2", QueueState::Running);
    assert_eq!(
        held_by("alpha#3"),
        Some(("1".to_string(), QueueState::Approved))
    );
    assert_eq!(held_by("alpha#1"), None, "not ready");
    assert_eq!(held_by("alpha#4"), None, "another base");
    assert_eq!(held_by("alpha#5"), None, "pending: it shows its blocker");
    assert_eq!(f.state_of("alpha#5"), QueueState::Pending);
    assert_eq!(held_by("beta#9"), None, "another repo");

    // The merging item wins over an approved one ahead of it.
    set("alpha#2", QueueState::Merging);
    let merging = resolve_item(&f.conn, "alpha#2").unwrap();
    set_pr_number(&f.conn, &merging.id, 77).unwrap();
    assert_eq!(
        held_by("alpha#3"),
        Some(("2".to_string(), QueueState::Merging))
    );
    let json = status_json(
        &f.refresh(&FakeLookup::default()),
        &runner::RunnerStatus::default(),
    );
    assert_eq!(
        json["items"][2]["waiting_for_merge"],
        json!({
            "repo": "alpha",
            "ticket": "2",
            "base_branch": "main",
            "state": "merging",
            "pr_number": 77,
        })
    );
    assert!(json["items"][1]["waiting_for_merge"].is_null());

    set("alpha#1", QueueState::Parked);
    set("alpha#2", QueueState::Merged);
    assert_eq!(held_by("alpha#3"), None);
}

/// Every stored column of the queue, to prove that a read changed nothing.
fn stored_items(f: &Fixture) -> Vec<String> {
    list_items(&f.conn)
        .unwrap()
        .iter()
        .map(|i| format!("{i:?}"))
        .collect()
}

fn set_to(f: &Fixture, spec: &str, state: QueueState) {
    let item = resolve_item(&f.conn, spec).unwrap();
    set_state(&f.conn, &item.id, state, None).unwrap();
}

#[test]
fn snapshot_lists_a_pending_items_blocker_and_writes_nothing() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "release/1.0");
    // Closed in our table, which doesn't say whether it was completed: still a blocker.
    f.conn
        .execute("UPDATE tickets SET state = 'closed' WHERE id = ?1", [&a.id])
        .unwrap();
    let before = stored_items(&f);

    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].item.state, QueueState::Pending);
    assert_eq!(entries[0].waiting_on.len(), 1);
    assert_eq!(entries[0].waiting_on[0].source_id, "1");
    assert_eq!(entries[0].waiting_on[0].base_branch, "release/1.0");
    assert_eq!(entries[0].waiting_on[0].reason, "not_merged");
    assert_eq!(stored_items(&f), before);
}

#[test]
fn snapshot_trusts_a_stored_ready() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "main");
    // GitHub said the blocker merged; only the resulting state is stored.
    f.refresh(&FakeLookup::default().merged("alpha", "1", "main"));

    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries[0].item.state, QueueState::Ready);
    assert!(entries[0].waiting_on.is_empty());
}

#[test]
fn snapshot_shows_a_pending_item_ready_once_its_blockers_item_merged() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&a, &b], "main");
    set_to(&f, "alpha#1", QueueState::Merged);
    let before = stored_items(&f);

    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries.len(), 1, "the merged item is left out");
    assert_eq!(entries[0].item.label(), "alpha#2");
    assert_eq!(entries[0].item.state, QueueState::Ready);
    assert!(entries[0].waiting_on.is_empty());
    assert_eq!(stored_items(&f), before);
    assert_eq!(f.state_of("alpha#2"), QueueState::Pending);
}

#[test]
fn snapshot_leaves_out_only_finished_items() {
    let f = Fixture::new();
    let tickets: Vec<Ticket> = (1..=stored_states().len())
        .map(|n| f.ticket("alpha", &n.to_string()))
        .collect();
    f.queue("alpha", &tickets.iter().collect::<Vec<_>>(), "main");
    for (item, state) in list_items(&f.conn).unwrap().iter().zip(stored_states()) {
        set_state(&f.conn, &item.id, state, None).unwrap();
    }
    let shown: Vec<String> = snapshot(&f.conn, &f.config)
        .unwrap()
        .iter()
        .map(|e| e.item.ticket_source_id.clone())
        .collect();
    let expected: Vec<String> = tickets
        .iter()
        .zip(stored_states())
        // A handed-off item stays in the snapshot: its dependents wait on its PR (#4076).
        .filter(|(_, s)| !s.is_finished() || *s == QueueState::HandedOff)
        .map(|(t, _)| t.source_id.clone())
        .collect();
    assert_eq!(shown, expected);
}

#[test]
fn snapshot_fills_in_the_gate_and_the_merge_an_item_waits_for() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.queue("alpha", &[&a, &b], "main");
    crate::test_helpers::insert_test_wf_run(&f.conn, "mrun", "verify-and-merge", "running", None);
    insert_waiting_gate(&f.conn, "mrun", "human_review");
    let merging = resolve_item(&f.conn, "alpha#1").unwrap();
    set_merge_run(&f.conn, &merging.id, Some("mrun")).unwrap();
    set_to(&f, "alpha#1", QueueState::Merging);

    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries[0].waiting_gate.as_ref().unwrap().run_id, "mrun");
    let merge = entries[1].waiting_for_merge.as_ref().unwrap();
    assert_eq!(merge.item_id, merging.id);
}

/// The scripts, the MCP tool and the iPhone app read these names, and an absent value is `null`.
#[test]
fn in_flight_says_whether_anything_is_still_under_way() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.queue("alpha", &[&a, &b], "main");
    let in_flight = |runner: &RunnerStatus| {
        QueueStatus::new(&snapshot(&f.conn, &f.config).unwrap(), runner).in_flight
    };
    let idle = RunnerStatus::default();
    let pause = |let_merges_finish| RunnerStatus {
        pause: Some(QueuePause {
            reason: None,
            since: "2026-12-17T10:00:00+00:00".into(),
            until: None,
            until_conductor: None,
            let_merges_finish,
            except: Vec::new(),
            paused_runs: Vec::new(),
        }),
        ..RunnerStatus::default()
    };
    // Only pending items: nothing is under way.
    assert!(!in_flight(&idle));

    let first = resolve_item(&f.conn, "alpha#1").unwrap();
    for state in [QueueState::Running, QueueState::Merging] {
        set_state(&f.conn, &first.id, state, None).unwrap();
        assert!(in_flight(&idle), "{state}");
        assert!(in_flight(&pause(false)), "{state} goes on while paused");
    }
    // An approved item is under way while its merge can still start.
    set_state(&f.conn, &first.id, QueueState::Approved, None).unwrap();
    assert!(in_flight(&idle));
    assert!(in_flight(&pause(true)));
    assert!(!in_flight(&pause(false)));
    // Not a prepared one whose merge is held after an item the pause keeps from starting (a
    // merge hold holds only the merge: an approved item still prepares, #4217).
    set_state(&f.conn, &first.id, QueueState::Prepared, None).unwrap();
    edit_item(&f.conn, &first.id, |item| {
        item.hold = Some(ItemHold {
            item_id: "other".into(),
            ticket_id: b.id.clone(),
        });
    })
    .unwrap();
    assert!(!in_flight(&pause(true)));
    // Nor one whose hold ended: it parks instead of merging.
    edit_item(&f.conn, &first.id, |item| {
        item.hold = None;
        item.hold_ended = Some("the other item failed".into());
    })
    .unwrap();
    assert!(!in_flight(&pause(true)));
    // A gated item waits for a person.
    set_state(&f.conn, &first.id, QueueState::Gated, None).unwrap();
    assert!(!in_flight(&idle));
    // A ticket check under way counts, paused or not.
    set_state(&f.conn, &first.id, QueueState::Pending, None).unwrap();
    edit_item(&f.conn, &first.id, |item| {
        item.check = Some(ItemCheck {
            run_id: Some("check1".into()),
            ..check(CheckState::Checking)
        });
    })
    .unwrap();
    assert!(in_flight(&idle));
    assert!(in_flight(&pause(false)));
}

/// An item shows the step at work in its run or one below it (#4123): of steps that run at once,
/// one that reported progress, then the latest started, then the highest ID.
#[test]
fn an_item_shows_its_running_step() {
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
    let f = Fixture::new();
    let ticket = f.ticket("alpha", "1");
    f.queue("alpha", &[&ticket], "main");
    insert_test_wf_run(&f.conn, "root", "ticket-to-pr", "running", None);
    insert_test_wf_run(&f.conn, "child", "review-pr", "running", None);
    f.conn
        .execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'child'",
            [],
        )
        .unwrap();
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_run(&f.conn, &id, "root").unwrap();
    set_state(&f.conn, &id, QueueState::Running, None).unwrap();
    let now = crate::test_helpers::t0();
    let step = |id: &str, run: &str, role: &str, seconds_ago: i64| {
        let started = (now - chrono::Duration::seconds(seconds_ago)).to_rfc3339();
        insert_test_wf_step(
            &f.conn, id, run, id, role, "running", 0, &started, None, None,
        );
    };
    let item = || {
        let entries = snapshot_at(&f.conn, &f.config, now).unwrap();
        status_json(&entries, &RunnerStatus::default())["items"][0].clone()
    };

    // The step that calls the child run does no work itself.
    step("call", "root", "workflow", 60);
    assert!(item()["running_step"].is_null());

    step("a-review", "child", "reviewer", 50);
    let shown = item();
    let started = shown["running_step"]["started_at"].clone();
    assert_eq!(
        shown["running_step"],
        json!({
            "run_id": "child",
            "workflow": "review-pr",
            "step_id": "a-review",
            "step_name": "a-review",
            "role": "reviewer",
            "started_at": started,
            "progress": null,
            "last_output_at": null,
            "script_wait": null,
        })
    );
    assert!(shown["display"]["detail"].is_null(), "{shown}");

    step("b-lint", "child", "script", 40);
    step("c-lint", "child", "script", 40);
    assert_eq!(item()["running_step"]["step_id"], "c-lint");
    step("d-older", "child", "script", 45);
    assert_eq!(item()["running_step"]["step_id"], "c-lint");

    f.conn
        .execute(
            "UPDATE workflow_run_steps SET progress = '{\"doing\":\"UI tests\",\"done\":43}' \
             WHERE id = 'd-older'",
            [],
        )
        .unwrap();
    let shown = item();
    assert_eq!(shown["running_step"]["step_id"], "d-older");
    assert_eq!(
        shown["running_step"]["progress"],
        json!({"doing": "UI tests", "done": 43})
    );
    assert_eq!(shown["display"]["detail"], "d-older: UI tests · 43 done");

    set_state(&f.conn, &id, QueueState::Parked, Some("it broke")).unwrap();
    assert!(item()["running_step"].is_null(), "its run doesn't count");
}

#[test]
fn status_json_has_exactly_these_keys() {
    fn keys(v: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        keys
    }
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.block(&a, &b);
    f.queue("alpha", &[&b], "main");
    let json = status_json(
        &snapshot(&f.conn, &f.config).unwrap(),
        &RunnerStatus::default(),
    );

    assert_eq!(keys(&json), ["in_flight", "items", "runner", "watch_mode"]);
    assert_eq!(json["in_flight"], false);
    assert_eq!(
        json["watch_mode"],
        json!({
            "mode": "off",
            "until": null,
            "notify": "unhandled",
            "limits": {
                "answer_holds": false,
                "answer_gates": [],
                "retry": false,
                "fixes": null,
                "cost_cap_usd": null,
            },
        })
    );
    assert_eq!(
        json["runner"],
        json!({
            "running": false,
            "pid": null,
            "started_at": null,
            "heartbeat_at": null,
            "build": null,
            "stop_requested_at": null,
            "queue_stopped_at": null,
            "outside_runner": null,
            "disk_hold": null,
            "admission_hold_until": null,
            "admission_message": null,
            "last_error": null,
            "pools_set_live": [],
            "pool_processes": [],
            "pause": null,
            "releases": [],
        })
    );
    let item = &json["items"][0];
    assert_eq!(
        keys(item),
        [
            "active_run_id",
            "already_fixed",
            "base_branch",
            "being_fixed",
            "blocker_warnings",
            "check",
            "created_at",
            "delayed_step",
            "display",
            "id",
            "merge_run_id",
            "needs_person",
            "parked_from",
            "parked_on",
            "parked_reason",
            "person_request",
            "position",
            "pr_number",
            "prepare_run_id",
            "repo",
            "resume_from_step",
            "retry",
            "run_ids",
            "run_status",
            "running_step",
            "sign_off",
            "stage",
            "start_holds",
            "state",
            "ticket",
            "ticket_id",
            "title",
            "updated_at",
            "url",
            "wait",
            "waiting_after",
            "waiting_for_merge",
            "waiting_for_slot",
            "waiting_gate",
            "waiting_on",
            "workflow",
            "workflow_run_id",
            "worktree_id",
        ]
    );
    for absent in [
        "merge_run_id",
        "already_fixed",
        "parked_from",
        "parked_on",
        "parked_reason",
        "pr_number",
        "resume_from_step",
        "retry",
        "run_status",
        "running_step",
        "sign_off",
        "being_fixed",
        "check",
        "person_request",
        "waiting_after",
        "waiting_for_merge",
        "waiting_for_slot",
        "waiting_gate",
        "workflow_run_id",
        "worktree_id",
    ] {
        assert!(item[absent].is_null(), "{absent}");
    }
    // A pending item waits for its blocker, not for a person.
    assert_eq!(item["needs_person"], false);
    assert_eq!(
        item["waiting_on"],
        json!([{
            "repo": "alpha",
            "ticket": "1",
            "ticket_id": a.id,
            "title": "ticket 1",
            "base_branch": "main",
            "reason": "not_merged",
            "origin": "declared",
        }])
    );
    // Its one wait says the same (#3929).
    assert_eq!(
        item["wait"],
        json!({"resource": {"kind": "blocker", "tickets": ["alpha#1"]}})
    );
}

#[test]
fn clear_removes_only_items_not_in_flight_or_finished() {
    let f = Fixture::new();
    let states = stored_states();
    let tickets: Vec<Ticket> = (1..=states.len())
        .map(|n| f.ticket("alpha", &n.to_string()))
        .collect();
    let refs: Vec<&Ticket> = tickets.iter().collect();
    f.queue("alpha", &refs, "main");
    for (n, state) in states.iter().enumerate() {
        set_to(&f, &format!("alpha#{}", n + 1), *state);
    }

    // A failed item is stored as a parked one.
    let removed = ["pending", "ready", "parked", "parked"];
    let preview = clear(&f.conn, &f.config, None, true).unwrap();
    let labels = |v: &[QueueItem]| v.iter().map(|i| i.state.as_str()).collect::<Vec<_>>();
    assert_eq!(labels(&preview.removed), removed);
    assert_eq!(
        list_items(&f.conn).unwrap().len(),
        states.len(),
        "a preview removes nothing"
    );
    assert!(preview.dry_run);

    let report = clear(&f.conn, &f.config, None, false).unwrap();
    assert_eq!(serde_json::to_value(&report).unwrap()["dry_run"], false);
    assert_eq!(labels(&report.removed), removed);
    assert_eq!(
        labels(&report.in_flight),
        [
            "running",
            "gated",
            "approved",
            "preparing",
            "prepared",
            "merging"
        ]
    );
    let left: Vec<QueueState> = list_items(&f.conn)
        .unwrap()
        .iter()
        .map(|i| i.state)
        .collect();
    assert_eq!(
        left,
        [
            QueueState::Running,
            QueueState::Gated,
            QueueState::Approved,
            QueueState::Preparing,
            QueueState::Prepared,
            QueueState::Merging,
            QueueState::Merged,
            QueueState::Closed,
            QueueState::HandedOff,
        ]
    );
}

#[test]
fn clear_with_a_repo_leaves_other_repos_items() {
    let f = Fixture::new();
    let (a, b) = (f.ticket("alpha", "1"), f.ticket("beta", "2"));
    f.queue("alpha", &[&a], "main");
    f.queue("beta", &[&b], "main");
    let config = Config::default();

    assert!(clear(&f.conn, &config, Some("nope"), false).is_err());
    let report = clear(&f.conn, &config, Some("alpha"), false).unwrap();
    assert_eq!(
        report
            .removed
            .iter()
            .map(QueueItem::label)
            .collect::<Vec<_>>(),
        ["alpha#1"]
    );
    assert!(report.in_flight.is_empty());
    let left: Vec<String> = list_items(&f.conn)
        .unwrap()
        .iter()
        .map(QueueItem::label)
        .collect();
    assert_eq!(left, ["beta#2"]);
}

#[test]
fn clear_of_an_empty_queue_reports_nothing() {
    let f = Fixture::new();
    let report = clear(&f.conn, &f.config, None, false).unwrap();
    assert!(report.removed.is_empty());
    assert!(report.in_flight.is_empty());
}

/// Labels of `items`, in order.
fn item_labels(items: &[QueueItem]) -> Vec<String> {
    items.iter().map(QueueItem::label).collect()
}

/// Assert that clear's preview and clear itself both remove alpha#1 (with the pending
/// alpha#2..#4) and keep nothing in flight; `why` names the case.
fn assert_clear_removes_alpha1(f: &Fixture, why: &str) {
    let all = ["alpha#1", "alpha#2", "alpha#3", "alpha#4"];
    let preview = clear(&f.conn, &f.config, None, true).unwrap();
    assert_eq!(item_labels(&preview.removed), all, "{why}");
    assert!(preview.in_flight.is_empty(), "{why}");
    let report = clear(&f.conn, &f.config, None, false).unwrap();
    assert_eq!(item_labels(&report.removed), all, "{why}");
    assert!(report.in_flight.is_empty(), "{why}");
    assert!(list_items(&f.conn).unwrap().is_empty(), "{why}");
}

/// Assert that clear's preview and clear itself both keep alpha#1 as in flight and remove the
/// pending alpha#2..#4; `why` names the case.
fn assert_clear_keeps_alpha1(f: &Fixture, why: &str) {
    let rest = ["alpha#2", "alpha#3", "alpha#4"];
    let preview = clear(&f.conn, &f.config, None, true).unwrap();
    assert_eq!(item_labels(&preview.removed), rest, "{why}");
    assert_eq!(item_labels(&preview.in_flight), ["alpha#1"], "{why}");
    let report = clear(&f.conn, &f.config, None, false).unwrap();
    assert_eq!(item_labels(&report.removed), rest, "{why}");
    assert_eq!(item_labels(&report.in_flight), ["alpha#1"], "{why}");
    assert_eq!(
        item_labels(&list_items(&f.conn).unwrap()),
        ["alpha#1"],
        "{why}"
    );
}

#[test]
fn clear_removes_a_gated_item_whose_run_was_cancelled() {
    // No runner: the item stays `gated` (#3961).
    let f = Fixture::new();
    running_item_with_run(&f, "cancelled");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_state(&f.conn, &id, QueueState::Gated, None).unwrap();
    assert_clear_removes_alpha1(&f, "cancelled");
    assert!(find_item(&f.conn, &id).unwrap().is_none());
}

#[test]
fn clear_removes_running_items_whose_run_ended() {
    for status in ["failed", "completed", "stopped"] {
        let f = Fixture::new();
        running_item_with_run(&f, status);
        assert_clear_removes_alpha1(&f, status);
    }

    let f = Fixture::new();
    running_item_with_run(&f, "running");
    f.conn
        .execute("DELETE FROM workflow_runs WHERE id = 'run1'", [])
        .unwrap();
    assert_clear_removes_alpha1(&f, "run row deleted");
}

#[test]
fn clear_keeps_items_whose_run_is_in_flight() {
    let f = Fixture::new();
    running_item_with_run(&f, "running");
    assert_clear_keeps_alpha1(&f, "live run");

    // Waiting at a gate.
    let f = Fixture::new();
    running_item_with_run(&f, "waiting");
    insert_waiting_gate(&f.conn, "run1", "human_approval");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_state(&f.conn, &id, QueueState::Gated, None).unwrap();
    assert_clear_keeps_alpha1(&f, "waiting gate");

    // Failed with a usage-limit resume pending.
    let f = Fixture::new();
    running_item_with_run(&f, "failed");
    crate::workflow::manager::usage_resume::record_usage_limit(
        &f.conn,
        "run1",
        "2099-01-01T00:00:00Z",
    )
    .unwrap();
    assert_clear_keeps_alpha1(&f, "pending resume");

    // Its engine died: the runner resumes it.
    let f = Fixture::new();
    running_item_with_run(&f, "needs_resume");
    assert_clear_keeps_alpha1(&f, "dead engine");
}

#[test]
fn clear_checks_a_merging_items_merge_run() {
    let f = Fixture::new();
    // The ticket run completed; only the merge run counts while merging.
    running_item_with_run(&f, "completed");
    crate::test_helpers::insert_test_wf_run(&f.conn, "merge1", "verify-and-merge", "running", None);
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_merge_run(&f.conn, &id, Some("merge1")).unwrap();
    set_state(&f.conn, &id, QueueState::Merging, None).unwrap();
    assert_clear_keeps_alpha1(&f, "merge run live");

    set_run_status(&f, "merge1", "cancelled");
    let report = clear(&f.conn, &f.config, None, false).unwrap();
    assert_eq!(item_labels(&report.removed), ["alpha#1"]);
    assert!(report.in_flight.is_empty());
    assert!(list_items(&f.conn).unwrap().is_empty());
}

/// Queue alpha#1 to alpha#4 and give alpha#1 a `running` ticket run `run1` with `status`.
fn running_item_with_run(f: &Fixture, status: &str) {
    let tickets: Vec<Ticket> = ["1", "2", "3", "4"]
        .iter()
        .map(|n| f.ticket("alpha", n))
        .collect();
    let refs: Vec<&Ticket> = tickets.iter().collect();
    f.queue("alpha", &refs, "main");
    crate::test_helpers::insert_test_wf_run(&f.conn, "run1", "ticket-to-pr", status, None);
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_run(&f.conn, &id, "run1").unwrap();
    set_state(&f.conn, &id, QueueState::Running, None).unwrap();
}

#[test]
fn status_reads_a_finished_run_without_moving_its_item() {
    let f = Fixture::new();
    running_item_with_run(&f, "completed");

    // No runner (#3951).
    let entries = snapshot(&f.conn, &f.config).unwrap();
    let e = &entries[0];
    assert_eq!(e.item.state, QueueState::Running);
    assert_eq!(e.run_status, Some(WorkflowRunStatus::Completed));
    assert_eq!(
        e.run_lag().as_deref(),
        Some("run completed; the runner will update it")
    );
    let json = status_json(&entries, &runner::RunnerStatus::default());
    assert_eq!(json["items"][0]["state"], "running");
    assert_eq!(json["items"][0]["run_status"], "completed");
    // A pending item has no run to read.
    assert!(json["items"][1]["run_status"].is_null());
    assert_eq!(entries[1].run_lag(), None);

    // Only the runner writes item states: neither snapshot nor refresh moves it.
    assert_eq!(f.state_of("alpha#1"), QueueState::Running);
    let entries = f.refresh(&FakeLookup::default());
    assert_eq!(entries[0].run_status, Some(WorkflowRunStatus::Completed));
    assert_eq!(f.state_of("alpha#1"), QueueState::Running);
}

#[test]
fn status_reads_a_merging_items_merge_run() {
    let f = Fixture::new();
    running_item_with_run(&f, "completed");
    crate::test_helpers::insert_test_wf_run(&f.conn, "merge1", "verify-and-merge", "running", None);
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_merge_run(&f.conn, &id, Some("merge1")).unwrap();
    set_state(&f.conn, &id, QueueState::Merging, None).unwrap();

    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries[0].run_status, Some(WorkflowRunStatus::Running));
    assert_eq!(entries[0].run_lag(), None);

    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed' WHERE id = 'merge1'",
            [],
        )
        .unwrap();
    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries[0].run_status, Some(WorkflowRunStatus::Failed));
    assert_eq!(
        entries[0].run_lag().as_deref(),
        Some("run failed; the runner will update it")
    );
}

#[test]
fn status_marks_a_gated_item_whose_run_went_on() {
    let f = Fixture::new();
    running_item_with_run(&f, "running");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    set_state(&f.conn, &id, QueueState::Gated, None).unwrap();

    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries[0].item.state, QueueState::Gated);
    assert_eq!(entries[0].run_status, Some(WorkflowRunStatus::Running));
    assert_eq!(
        entries[0].run_lag().as_deref(),
        Some("gate answered and the run went on; the runner will update it")
    );
}

#[test]
fn parked_and_ready_items_have_no_run_status() {
    let f = Fixture::new();
    running_item_with_run(&f, "completed");
    let id = resolve_item(&f.conn, "alpha#1").unwrap().id;
    // The run is still on the item, but a parked item has no live run to read.
    set_state(&f.conn, &id, QueueState::Parked, Some("why")).unwrap();
    let ready = resolve_item(&f.conn, "alpha#2").unwrap().id;
    set_state(&f.conn, &ready, QueueState::Ready, None).unwrap();
    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(entries[0].run_status, None);
    assert_eq!(entries[1].item.state, QueueState::Ready);
    assert_eq!(entries[1].run_status, None);
}

#[test]
fn run_lag_follows_the_state_and_the_run() {
    use WorkflowRunStatus as S;
    let lag = |state, status: Option<S>, waits| run_lag(state, status.as_ref(), waits);
    for state in [QueueState::Running, QueueState::Merging, QueueState::Gated] {
        for status in [S::Completed, S::Failed, S::Cancelled, S::Stopped] {
            assert_eq!(
                lag(state, Some(status.clone()), false),
                Some(format!("run {status}; the runner will update it"))
            );
        }
        assert_eq!(lag(state, Some(S::Waiting), false), None);
        assert_eq!(lag(state, None, false), None);
    }
    assert_eq!(lag(QueueState::Running, Some(S::Running), false), None);
    assert_eq!(lag(QueueState::Merging, Some(S::Running), false), None);
    assert!(lag(QueueState::Gated, Some(S::Running), false).is_some());
    assert!(lag(QueueState::Gated, Some(S::Pending), false).is_some());
    // An open gate (a child's) or an answer held for a slot: the item still waits.
    assert_eq!(lag(QueueState::Gated, Some(S::Running), true), None);
    // States the runner doesn't watch a run for.
    for state in [QueueState::Pending, QueueState::Ready, QueueState::Parked] {
        assert_eq!(lag(state, Some(S::Completed), false), None);
    }
}

// -----------------------------------------------------------------------
// Blockers that aren't synced tickets (#4324)
// -----------------------------------------------------------------------

mod unresolved_blockers {
    use super::*;
    use crate::github_deps::{parse_body, DepRef, GithubDeps, IssueInfo};
    use crate::tickets::{unresolved_blockers, BlockerRef};

    /// Issues of a repo that isn't registered.
    const OTHER: &str = "runkon/runkon#402";
    const SECOND: &str = "runkon/runkon#403";

    fn fixture() -> Fixture {
        let f = Fixture::new();
        f.conn
            .execute(
                "UPDATE repos SET remote_url = 'https://github.com/test/' || slug || '.git'",
                [],
            )
            .unwrap();
        f
    }

    fn key(issue: &str) -> IssueKey {
        match issue.parse().unwrap() {
            BlockerRef::Issue(key) => key,
            other => panic!("not an issue: {other}"),
        }
    }

    /// What a sync reads of a ticket with `body` and the "blocked by" `links`, given the states
    /// of the issues they name.
    fn deps(body: &str, links: &[&str], states: &[(&str, IssueState)]) -> GithubDeps {
        let (header, body) = parse_body(body);
        let link = |issue: &&str| {
            let key = key(issue);
            DepRef::Issue {
                repo: Some((key.owner, key.name)),
                number: key.number,
            }
        };
        let info = |state: IssueState| IssueInfo {
            state,
            error: None,
            title: None,
        };
        GithubDeps {
            header,
            body,
            relation: Some(links.iter().map(link).collect()),
            issues: states.iter().map(|(i, s)| (key(i), info(*s))).collect(),
            ..GithubDeps::default()
        }
    }

    /// Sync alpha's ticket 1 with `deps`.
    fn sync(f: &Fixture, body: &str, deps: GithubDeps) -> Ticket {
        let repo = f.repo("alpha");
        let syncer = TicketSyncer::new(&f.conn);
        let mut input = make_ticket("1", "ticket 1");
        input.body = body.to_string();
        input.github_deps = Some(deps);
        syncer.upsert_tickets(&repo.id, &[input]).unwrap();
        syncer.get_by_source_id(&repo.id, "1").unwrap()
    }

    /// Alpha's ticket 1, linked as blocked by `links`, each open, and queued.
    fn queued_behind(f: &Fixture, links: &[&str]) -> Ticket {
        let states: Vec<_> = links.iter().map(|l| (*l, IssueState::Open)).collect();
        let ticket = sync(f, "", deps("", links, &states));
        f.queue("alpha", &[&ticket], "main");
        ticket
    }

    fn approve(f: &Fixture) -> Result<Approval> {
        approve_item(
            &f.conn,
            &f.config,
            "alpha#1",
            &FakeLookup::default(),
            crate::queue::Actor::Person,
        )
    }

    #[test]
    fn open_unresolved_blockers_are_asked_about_in_one_batch() {
        let f = fixture();
        queued_behind(&f, &[OTHER, SECOND]);
        let lookup = FakeLookup::default();
        f.refresh(&lookup);
        assert_eq!(
            *lookup.prefetched.borrow(),
            vec![vec![OTHER.to_string(), SECOND.to_string()]]
        );
    }

    #[test]
    fn an_open_blocker_in_an_unregistered_repo_holds_until_it_is_completed() {
        let f = fixture();
        queued_behind(&f, &[OTHER]);
        for entries in [
            f.refresh(&FakeLookup::default()),
            snapshot(&f.conn, &f.config).unwrap(),
        ] {
            assert_eq!(entries[0].item.state, QueueState::Pending);
            let [w] = entries[0].waiting_on.as_slice() else {
                panic!("{:?}", entries[0].waiting_on);
            };
            assert_eq!((w.label().as_str(), &w.ticket_id), (OTHER, &None));
            assert_eq!(
                w.reason,
                format!("{OTHER} is open; that repo isn't registered")
            );
            assert_eq!(w.origin, "github_relation");
            let json = status_json(&entries, &RunnerStatus::default());
            let shown = &json["items"][0]["waiting_on"][0];
            assert_eq!(shown["repo"], "runkon/runkon");
            assert!(shown["ticket_id"].is_null());
        }

        let not_planned = FakeLookup::default().issue(OTHER, IssueState::NotPlanned);
        assert_eq!(
            f.refresh(&not_planned)[0].waiting_on[0].reason,
            format!("{OTHER} was closed as not planned; that repo isn't registered")
        );
        // Without another sync.
        let completed = FakeLookup::default().issue(OTHER, IssueState::Completed);
        let entries = f.refresh(&completed);
        assert_eq!(entries[0].item.state, QueueState::Ready);
        assert!(entries[0].waiting_on.is_empty());
    }

    #[test]
    fn a_never_synced_blocker_in_a_registered_repo_is_listed_once_and_holds() {
        let f = fixture();
        let body = "Depends on test/beta#9";
        let blocked = deps(body, &["test/beta#9"], &[("test/beta#9", IssueState::Open)]);
        let ticket = sync(&f, body, blocked);
        f.queue("alpha", &[&ticket], "release/1.0");

        let entries = f.refresh(&FakeLookup::default());
        assert_eq!(entries[0].item.state, QueueState::Pending);
        assert_eq!(entries[0].waiting_on.len(), 1);
        let w = &entries[0].waiting_on[0];
        assert_eq!(w.reason, "test/beta#9 is open; it was never synced");
        assert_eq!(w.origin, "github_relation");

        // A PR that closes it counts, merged into the base an ordinary blocker there has.
        let base = f.repo("beta").default_branch;
        assert_eq!(w.base_branch, base);
        let merged = FakeLookup::default().merged("beta", "9", &base);
        assert_eq!(f.refresh(&merged)[0].item.state, QueueState::Ready);
    }

    #[test]
    fn a_completed_blocker_that_was_never_synced_doesnt_hold() {
        let f = fixture();
        let completed = deps("", &[OTHER], &[(OTHER, IssueState::Completed)]);
        let ticket = sync(&f, "", completed);
        f.queue("alpha", &[&ticket], "main");
        let lookup = FakeLookup {
            forbidden: true,
            ..Default::default()
        };
        assert_eq!(f.refresh(&lookup)[0].item.state, QueueState::Ready);
    }

    #[test]
    fn a_blocker_whose_state_cant_be_read_holds() {
        let f = fixture();
        queued_behind(&f, &[OTHER]);
        let failing = FakeLookup {
            fail: true,
            ..Default::default()
        };
        let entries = f.refresh(&failing);
        assert_eq!(entries[0].item.state, QueueState::Pending);
        assert_eq!(
            entries[0].waiting_on[0].reason,
            "lookup_failed: gh unavailable"
        );

        // GitHub lists a blocker and doesn't say which.
        let unreadable = GithubDeps {
            unreadable_link: true,
            ..deps("", &[], &[])
        };
        sync(&f, "", unreadable);
        let entries = f.refresh(&FakeLookup::default());
        assert_eq!(entries[0].item.state, QueueState::Pending);
        let w = &entries[0].waiting_on[0];
        assert_eq!(w.label(), "unreadable link");
        assert!(w.reason.starts_with("lookup_failed: "), "{}", w.reason);

        // A link to an issue that GitHub says it doesn't have.
        let missing = deps("", &[OTHER], &[(OTHER, IssueState::NotAnIssue)]);
        sync(&f, "", missing);
        let entries = f.refresh(&FakeLookup::default());
        assert_eq!(entries[0].item.state, QueueState::Pending);
        let reason = &entries[0].waiting_on[0].reason;
        assert!(reason.starts_with("lookup_failed: "), "{reason}");
    }

    #[test]
    fn a_probable_typo_only_warns() {
        let f = fixture();
        let body = "Part 1/3 of #50. Depends on part 3; Blocked by test/alpha#77.";
        let named = deps(body, &[], &[("test/alpha#77", IssueState::NotAnIssue)]);
        let ticket = sync(&f, body, named);
        let mut report = f.queue("alpha", &[&ticket], "main");
        let lookup = FakeLookup::default();
        note_unresolved_blockers(&f.conn, &f.config, &lookup, &mut report);
        assert!(report.held_by.is_empty(), "{:?}", report.held_by);
        let warned: Vec<&str> = report
            .blocker_warnings
            .iter()
            .map(|w| w.reason.as_str())
            .collect();
        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(warned[0].starts_with("part 3 in the ticket's text isn't known"));
        assert!(warned[1].starts_with("test/alpha#77 in the ticket's text is no such issue"));

        for entries in [f.refresh(&lookup), snapshot(&f.conn, &f.config).unwrap()] {
            assert_eq!(entries[0].item.state, QueueState::Ready);
            assert_eq!(entries[0].blocker_warnings, warned);
            let json = status_json(&entries, &RunnerStatus::default());
            assert_eq!(json["items"][0]["blocker_warnings"], json!(warned));
        }
    }

    #[test]
    fn an_add_reports_the_blockers_that_hold_its_tickets() {
        let f = fixture();
        let ticket = sync(&f, "", deps("", &[OTHER], &[(OTHER, IssueState::Open)]));
        let mut report = f.queue("alpha", &[&ticket], "main");
        note_unresolved_blockers(&f.conn, &f.config, &FakeLookup::default(), &mut report);
        assert_eq!(report.held_by.len(), 1);
        assert_eq!(report.held_by[0].ticket, "alpha#1");
        assert_eq!(
            report.held_by[0].reason,
            format!("{OTHER} is open; that repo isn't registered")
        );
        assert!(report.blocker_warnings.is_empty());
    }

    #[test]
    fn approve_starts_without_exactly_the_blockers_it_names() {
        let f = fixture();
        queued_behind(&f, &[OTHER]);
        f.refresh(&FakeLookup::default());

        let approval = approve(&f).unwrap();
        assert!(!approval.check_overridden);
        assert_eq!(
            approval.passed_over,
            [format!("{OTHER} is open; that repo isn't registered")]
        );
        assert_eq!(
            f.refresh(&FakeLookup::default())[0].item.state,
            QueueState::Ready
        );

        // The next sync keeps the answer.
        sync(&f, "", deps("", &[OTHER], &[(OTHER, IssueState::Open)]));
        assert_eq!(
            f.refresh(&FakeLookup::default())[0].item.state,
            QueueState::Ready
        );

        // It isn't an answer about a blocker added later.
        let both = [(OTHER, IssueState::Open), (SECOND, IssueState::Open)];
        sync(&f, "", deps("", &[OTHER, SECOND], &both));
        let entries = f.refresh(&FakeLookup::default());
        assert_eq!(entries[0].item.state, QueueState::Pending);
        assert_eq!(entries[0].waiting_on.len(), 1);
        assert_eq!(entries[0].waiting_on[0].label(), SECOND);
    }

    #[test]
    fn approve_refuses_a_synced_blocker_and_changes_nothing() {
        let f = fixture();
        let ticket = queued_behind(&f, &[OTHER]);
        let synced = f.ticket("alpha", "9");
        f.block(&synced, &ticket);
        f.refresh(&FakeLookup::default());

        let err = approve(&f).unwrap_err().to_string();
        assert!(err.contains("it waits for alpha#9"), "{err}");
        assert!(!err.contains(OTHER), "{err}");
        let stored = unresolved_blockers(&f.conn, &ticket.id).unwrap();
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].passed_over);
        assert_eq!(f.state_of("alpha#1"), QueueState::Pending);
    }
}

// ---------------------------------------------------------------------------------------
// `--after-release`, and a `--base` origin doesn't have (#3819)
// ---------------------------------------------------------------------------------------

/// A request to add `source` of alpha with nothing else set.
fn add_request<'a>(source: AddSource<'a>) -> AddRequest<'a> {
    AddRequest {
        repo: "alpha",
        source,
        base: None,
        workflow: None,
        force: false,
        force_base: false,
        no_check: true,
        before: None,
        after: None,
        first: false,
        last: false,
        after_release: None,
    }
}

/// Add `request` where origin has only `branches` and knows only releases `releases`, and the
/// milestone lists tickets 5 and 6.
fn add_on_origin(
    f: &Fixture,
    request: &AddRequest<'_>,
    branches: &[&str],
    releases: &[&str],
) -> Result<AddReport> {
    let lookup = FakeLookup::default();
    let branch_exists = |_: &Repo, b: &str| Ok(branches.contains(&b));
    let release_known = |_: &Repo, v: &str| Ok(releases.contains(&v));
    let io = AddIo {
        lookup: &lookup,
        list_milestone: &|_, _| Ok(vec![make_ticket("5", "five"), make_ticket("6", "six")]),
        fetch: &StubTicketFetch::default(),
        branch_exists: &branch_exists,
        release_known: &release_known,
    };
    add_to_queue(&f.conn, &f.config, request, &io)
}

#[test]
fn a_milestone_added_after_an_unshipped_release_waits_on_a_branch_that_neednt_exist() {
    let f = Fixture::new();
    let request = AddRequest {
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Milestone("0.30.1"))
    };
    let report = add_on_origin(&f, &request, &[], &["0.30.0"]).unwrap();
    assert_eq!(report.added.len(), 2, "{report:?}");
    assert_eq!(report.base_branch, "release/0.30.1");
    assert_eq!(report.after_release.as_deref(), Some("0.30.0"));
    assert!(report
        .base_note
        .as_deref()
        .is_some_and(|n| n.contains("cut when release/0.30.0 ships")));
    let items = list_items(&f.conn).unwrap();
    assert_eq!(items.len(), 2);
    for item in &items {
        assert_eq!(item.base_branch, "release/0.30.1");
        let wait = item.after_release.as_ref().unwrap();
        assert_eq!(wait.version, "0.30.0");
        assert!(!wait.shipped);
    }
}

#[test]
fn after_release_with_a_release_base_names_that_branch() {
    let f = Fixture::new();
    f.ticket("alpha", "1");
    let specs = ["1".to_string()];
    let request = AddRequest {
        base: Some("release/0.30.1"),
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Tickets(&specs))
    };
    let report = add_on_origin(&f, &request, &[], &["0.30.0"]).unwrap();
    assert_eq!(report.added.len(), 1, "{report:?}");
    assert_eq!(report.added[0].base_branch, "release/0.30.1");
    assert_eq!(
        report.added[0].after_release.as_ref().unwrap().version,
        "0.30.0"
    );
}

/// Queue alpha#2 on `base`, then add alpha#1 on `release/0.30.1` waiting for 0.30.0 and placed
/// with `place` (`before` or `after`) alpha#2.
fn place_waiting_for_a_release(f: &Fixture, anchor_base: &str, place: Placement) -> AddReport {
    let two = f.ticket("alpha", "2");
    f.ticket("alpha", "1");
    f.queue("alpha", &[&two], anchor_base);
    let specs = ["1".to_string()];
    let anchor = Some("alpha#2");
    let (before, after) = match place {
        Placement::Before => (anchor, None),
        Placement::After => (None, anchor),
    };
    let request = AddRequest {
        base: Some("release/0.30.1"),
        before,
        after,
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Tickets(&specs))
    };
    add_on_origin(f, &request, &[], &["0.30.0"]).unwrap()
}

/// The release the queue item `spec` waits for.
fn waits_for(f: &Fixture, spec: &str) -> Option<String> {
    resolve_item(&f.conn, spec)
        .unwrap()
        .after_release
        .map(|w| w.version)
}

#[test]
fn after_with_after_release_places_the_item_after_the_anchor_waiting_for_the_release() {
    let f = Fixture::new();
    let report = place_waiting_for_a_release(&f, "release/0.30.1", Placement::After);
    assert_eq!(queued(&f.conn), ["alpha#2", "alpha#1"]);
    assert_eq!(waits_for(&f, "alpha#1").as_deref(), Some("0.30.0"));
    assert_eq!(report.after_release.as_deref(), Some("0.30.0"));
    assert_eq!(
        report.placed,
        Some(AddPlacement {
            placement: "after",
            anchor: Some("alpha#2".into())
        })
    );
}

#[test]
fn before_with_after_release_places_the_item_before_the_anchor_waiting_for_the_release() {
    let f = Fixture::new();
    let report = place_waiting_for_a_release(&f, "release/0.30.1", Placement::Before);
    assert_eq!(queued(&f.conn), ["alpha#1", "alpha#2"]);
    assert_eq!(waits_for(&f, "alpha#1").as_deref(), Some("0.30.0"));
    assert_eq!(report.after_release.as_deref(), Some("0.30.0"));
    assert_eq!(
        report.placed,
        Some(AddPlacement {
            placement: "before",
            anchor: Some("alpha#2".into())
        })
    );
}

#[test]
fn an_anchor_of_another_base_or_repo_is_refused_with_after_release_and_nothing_is_added() {
    let f = Fixture::new();
    let two = f.ticket("alpha", "2");
    f.ticket("alpha", "1");
    f.queue("alpha", &[&two], "main");
    let five = f.ticket("beta", "5");
    f.queue("beta", &[&five], "release/0.30.1");
    let refused = |request: &AddRequest<'_>| {
        let err = add_on_origin(&f, request, &[], &["0.30.0"]).unwrap_err();
        assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains("nothing was added"), "{msg}");
        msg
    };
    let specs = ["1".to_string()];
    let other_base = AddRequest {
        base: Some("release/0.30.1"),
        after: Some("alpha#2"),
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Tickets(&specs))
    };
    let msg = refused(&other_base);
    assert!(
        msg.contains("--after alpha#2 is queued on main") && msg.contains("release/0.30.1"),
        "{msg}"
    );
    // A milestone source: the refusal comes before the listing, which would add 5 and 6.
    let other_repo = AddRequest {
        before: Some("beta#5"),
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Milestone("0.30.1"))
    };
    let msg = refused(&other_repo);
    assert!(msg.contains("--before beta#5 is a ticket of beta"), "{msg}");
    let mut left = queued(&f.conn);
    left.sort();
    assert_eq!(left, ["alpha#2", "beta#5"]);
}

#[test]
fn after_alone_still_takes_an_anchor_of_another_base() {
    let f = Fixture::new();
    let two = f.ticket("alpha", "2");
    f.ticket("alpha", "1");
    f.queue("alpha", &[&two], "main");
    let specs = ["1".to_string()];
    let request = AddRequest {
        base: Some("release/0.30.1"),
        after: Some("alpha#2"),
        ..add_request(AddSource::Tickets(&specs))
    };
    let report = add_on_origin(&f, &request, &["release/0.30.1"], &[]).unwrap();
    assert!(report.after_release.is_none());
    assert_eq!(queued(&f.conn), ["alpha#2", "alpha#1"]);
    assert_eq!(waits_for(&f, "alpha#1"), None);
}

#[test]
fn after_release_without_a_release_to_go_into_or_of_an_unknown_release_is_refused() {
    let f = Fixture::new();
    f.ticket("alpha", "1");
    let specs = ["1".to_string()];
    let refused = |request: &AddRequest<'_>| {
        let err = add_on_origin(&f, request, &[], &["0.30.0"]).unwrap_err();
        assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
        err.to_string()
    };
    let no_base = AddRequest {
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Tickets(&specs))
    };
    assert!(refused(&no_base).contains("pass --milestone <version> or --base release/<version>"));
    let not_a_release = AddRequest {
        base: Some("develop"),
        ..no_base
    };
    assert!(refused(&not_a_release).contains("develop isn't one"));
    let unknown = AddRequest {
        after_release: Some("0.29.9"),
        ..add_request(AddSource::Milestone("0.30.1"))
    };
    let msg = refused(&unknown);
    assert!(msg.contains("release 0.29.9 is unknown"), "{msg}");
    assert!(
        msg.contains("origin of alpha has neither release/0.29.9 nor tag v0.29.9")
            && msg.contains("no unfinished item of alpha in the queue goes into release/0.29.9"),
        "{msg}"
    );
    let itself = AddRequest {
        after_release: Some("0.30.0"),
        ..add_request(AddSource::Milestone("0.30.0"))
    };
    assert!(refused(&itself).contains("is the release the tickets go into"));
    assert!(list_items(&f.conn).unwrap().is_empty());
}

/// Add `request` as [`add_on_origin`] does, and the releases origin was asked about.
fn add_probing_origin(
    f: &Fixture,
    request: &AddRequest<'_>,
    releases: &[&str],
) -> (Result<AddReport>, Vec<String>) {
    let asked = std::cell::RefCell::new(Vec::new());
    let lookup = FakeLookup::default();
    let release_known = |_: &Repo, v: &str| {
        asked.borrow_mut().push(v.to_string());
        Ok(releases.contains(&v))
    };
    let io = AddIo {
        lookup: &lookup,
        list_milestone: &|_, _| Ok(vec![make_ticket("5", "five"), make_ticket("6", "six")]),
        fetch: &StubTicketFetch::default(),
        branch_exists: &|_, _| Ok(false),
        release_known: &release_known,
    };
    let report = add_to_queue(&f.conn, &f.config, request, &io);
    (report, asked.into_inner())
}

/// A request to add alpha's tickets `specs` on `release/<target>`, waiting for `after`.
fn chained<'a>(specs: &'a [String], target: &'a str, after: &'a str) -> AddRequest<'a> {
    AddRequest {
        base: Some(target),
        after_release: Some(after),
        ..add_request(AddSource::Tickets(specs))
    }
}

#[test]
fn a_release_the_queue_goes_into_is_taken_by_after_release() {
    let f = Fixture::new();
    for n in ["1", "2"] {
        f.ticket("alpha", n);
    }
    // Origin knows only 0.1.0; 0.2.0's items wait for it.
    let one = ["1".to_string()];
    let (first, asked) =
        add_probing_origin(&f, &chained(&one, "release/0.2.0", "0.1.0"), &["0.1.0"]);
    first.unwrap();
    assert_eq!(asked, ["0.1.0"]);

    // Named tickets for 0.3.0 after 0.2.0: the queue knows 0.2.0, so origin isn't asked.
    let two = ["2".to_string()];
    let (report, asked) =
        add_probing_origin(&f, &chained(&two, "release/0.3.0", "0.2.0"), &["0.1.0"]);
    let report = report.unwrap();
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(report.added.len(), 1, "{report:?}");
    assert_eq!(report.base_branch, "release/0.3.0");
    assert_eq!(report.after_release.as_deref(), Some("0.2.0"));
    assert_eq!(waits_for(&f, "alpha#2").as_deref(), Some("0.2.0"));

    // A milestone 0.3.0 after 0.2.0, which lists tickets 5 and 6.
    let milestone = AddRequest {
        after_release: Some("0.2.0"),
        ..add_request(AddSource::Milestone("0.3.0"))
    };
    let (report, asked) = add_probing_origin(&f, &milestone, &["0.1.0"]);
    let report = report.unwrap();
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(report.added.len(), 2, "{report:?}");
    assert_eq!(report.base_branch, "release/0.3.0");
    for spec in ["alpha#5", "alpha#6"] {
        assert_eq!(waits_for(&f, spec).as_deref(), Some("0.2.0"), "{spec}");
    }
    assert_eq!(list_items(&f.conn).unwrap().len(), 4);
}

/// The refusal of `request` where origin knows every release, with nothing added.
fn refused_circle(f: &Fixture, request: &AddRequest<'_>) -> String {
    let before = list_items(&f.conn).unwrap().len();
    let all = ["0.1.0", "0.2.0", "0.3.0", "0.4.0"];
    let (report, _) = add_probing_origin(f, request, &all);
    let err = report.unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    assert_eq!(list_items(&f.conn).unwrap().len(), before);
    let msg = err.to_string();
    assert!(
        msg.contains("releases can't wait for each other in a circle")
            && msg.contains("nothing was added"),
        "{msg}"
    );
    msg
}

#[test]
fn a_circle_of_two_releases_is_refused_and_nothing_is_added() {
    let f = Fixture::new();
    for n in ["1", "2"] {
        f.ticket("alpha", n);
    }
    let all = ["0.1.0", "0.2.0", "0.3.0"];
    let one = ["1".to_string()];
    let (report, _) = add_probing_origin(&f, &chained(&one, "release/0.3.0", "0.2.0"), &all);
    report.unwrap();

    let two = ["2".to_string()];
    let msg = refused_circle(&f, &chained(&two, "release/0.2.0", "0.3.0"));
    assert!(
        msg.contains("release 0.2.0 would wait for 0.3.0, which waits for 0.2.0")
            && msg.contains("(0.2.0 → 0.3.0 → 0.2.0)"),
        "{msg}"
    );
    // A milestone is refused before it is listed.
    let milestone = AddRequest {
        after_release: Some("0.3.0"),
        ..add_request(AddSource::Milestone("0.2.0"))
    };
    let msg = refused_circle(&f, &milestone);
    assert!(msg.contains("(0.2.0 → 0.3.0 → 0.2.0)"), "{msg}");
    assert_eq!(queued(&f.conn), ["alpha#1"]);
}

#[test]
fn a_circle_of_three_releases_is_refused_and_nothing_is_added() {
    let f = Fixture::new();
    for n in ["1", "2", "3"] {
        f.ticket("alpha", n);
    }
    let all = ["0.1.0", "0.2.0", "0.3.0", "0.4.0"];
    let one = ["1".to_string()];
    let (report, _) = add_probing_origin(&f, &chained(&one, "release/0.3.0", "0.2.0"), &all);
    report.unwrap();
    let two = ["2".to_string()];
    let (report, _) = add_probing_origin(&f, &chained(&two, "release/0.4.0", "0.3.0"), &all);
    report.unwrap();

    let three = ["3".to_string()];
    let msg = refused_circle(&f, &chained(&three, "release/0.2.0", "0.4.0"));
    assert!(
        msg.contains("release 0.2.0 would wait for 0.4.0, which waits for 0.3.0")
            && msg.contains("(0.2.0 → 0.4.0 → 0.3.0 → 0.2.0)"),
        "{msg}"
    );
    assert_eq!(queued(&f.conn), ["alpha#1", "alpha#2"]);
}

#[test]
fn a_release_only_another_repos_or_only_finished_items_go_into_is_refused() {
    let f = Fixture::new();
    let five = f.ticket("beta", "5");
    f.queue("beta", &[&five], "release/0.2.0");
    let (one, two) = (f.ticket("alpha", "1"), f.ticket("alpha", "2"));
    f.ticket("alpha", "3");
    let three = ["3".to_string()];
    let request = chained(&three, "release/0.3.0", "0.2.0");
    let refused = |f: &Fixture| {
        let before = list_items(&f.conn).unwrap().len();
        let (report, asked) = add_probing_origin(f, &request, &["0.1.0"]);
        let err = report.unwrap_err();
        assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
        assert_eq!(asked, ["0.2.0"]);
        assert_eq!(list_items(&f.conn).unwrap().len(), before);
        let msg = err.to_string();
        assert!(
            msg.contains("no unfinished item of alpha in the queue goes into release/0.2.0")
                && msg.contains("release 0.2.0 is unknown")
                && msg.contains("nothing was added"),
            "{msg}"
        );
    };
    // Only beta's item goes into release/0.2.0.
    refused(&f);
    // alpha's merged item doesn't count.
    f.queue("alpha", &[&one], "release/0.2.0");
    set_to(&f, "alpha#1", QueueState::Merged);
    refused(&f);
    // Nor does a closed one (a cancelled item isn't stored: runkon-queue has no such state).
    f.queue("alpha", &[&two], "release/0.2.0");
    set_to(&f, "alpha#2", QueueState::Closed);
    refused(&f);
}

#[test]
fn a_base_origin_doesnt_have_is_refused_without_after_release() {
    let f = Fixture::new();
    f.ticket("alpha", "1");
    let specs = ["1".to_string()];
    let request = AddRequest {
        base: Some("release/0.30.1"),
        ..add_request(AddSource::Tickets(&specs))
    };
    let err = add_on_origin(&f, &request, &[], &[]).unwrap_err();
    assert!(matches!(err, ConductorError::InvalidInput(_)), "{err}");
    let msg = err.to_string();
    assert!(
        msg.contains("has no branch release/0.30.1")
            && msg.contains("--after-release")
            && msg.contains("nothing was added"),
        "{msg}"
    );
    assert!(list_items(&f.conn).unwrap().is_empty());

    // The branch on origin, or the default branch, which isn't asked about, is taken.
    add_on_origin(&f, &request, &["release/0.30.1"], &[]).unwrap();
    f.ticket("alpha", "2");
    let specs = ["2".to_string()];
    let main = AddRequest {
        base: Some("main"),
        ..add_request(AddSource::Tickets(&specs))
    };
    let lookup = FakeLookup::default();
    let io = AddIo {
        lookup: &lookup,
        list_milestone: &|_, _| panic!("no milestone is listed"),
        fetch: &StubTicketFetch::default(),
        branch_exists: &|_, _| panic!("the default branch isn't probed"),
        release_known: &|_, _| panic!("no release is probed"),
    };
    add_to_queue(&f.conn, &f.config, &main, &io).unwrap();
    assert_eq!(queued(&f.conn), ["alpha#1", "alpha#2"]);
}

#[test]
fn after_a_ticket_places_as_before_without_after_release() {
    let f = Fixture::new();
    for n in ["1", "2", "3"] {
        f.ticket("alpha", n);
    }
    let first = ["1".to_string(), "2".to_string()];
    add_on_origin(&f, &add_request(AddSource::Tickets(&first)), &[], &[]).unwrap();
    let third = ["3".to_string()];
    let request = AddRequest {
        after: Some("1"),
        ..add_request(AddSource::Tickets(&third))
    };
    let report = add_on_origin(&f, &request, &[], &[]).unwrap();
    assert!(report.placed.is_some(), "{report:?}");
    assert!(report.after_release.is_none());
    assert_eq!(queued(&f.conn), ["alpha#1", "alpha#3", "alpha#2"]);
}

/// Answers each issue's labels and author from a fixture (#4600).
struct StartFacts(HashMap<String, crate::github::IssueStartFacts>);

impl MergeLookup for StartFacts {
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

    fn issue_start_facts(
        &self,
        _repo: &Repo,
        ticket_source_id: &str,
    ) -> Result<Option<crate::github::IssueStartFacts>> {
        Ok(self.0.get(ticket_source_id).cloned())
    }
}

#[test]
fn queue_add_accepts_a_held_ticket_and_says_it_will_be_held_and_why() {
    let f = Fixture::new();
    let tickets = [
        f.ticket("alpha", "1"),
        f.ticket("alpha", "2"),
        f.ticket("alpha", "3"),
    ];
    let facts = |labels: &[&str], author: &str, association: &str| crate::github::IssueStartFacts {
        title: "t".into(),
        body: "b".into(),
        labels: labels.iter().map(ToString::to_string).collect(),
        author: Some(author.into()),
        author_association: Some(association.into()),
    };
    let lookup = StartFacts(HashMap::from([
        ("1".to_string(), facts(&["needs-triage"], "owner", "OWNER")),
        ("2".to_string(), facts(&[], "octocat", "NONE")),
        ("3".to_string(), facts(&[], "owner", "OWNER")),
    ]));
    let mut report = f.queue("alpha", &[&tickets[0], &tickets[1], &tickets[2]], "main");
    assert_eq!(report.added.len(), 3, "every ticket is accepted");
    note_start_holds(&f.conn, &f.config, &lookup, &mut report);

    let held: Vec<(&str, &str)> = report
        .will_be_held
        .iter()
        .map(|s| (s.ticket.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        held,
        [
            ("alpha#1", "it has the label needs-triage"),
            (
                "alpha#2",
                "written by octocat, who isn't a trusted author of this repo. \
                 Once you have read it: conductor queue approve alpha#2"
            ),
        ]
    );
    let item = resolve_item(&f.conn, "alpha#1").unwrap();
    assert_eq!(item.start_holds, [start_hold::TicketHold::NeedsTriage]);
    assert_eq!(item.state, QueueState::Parked);
    assert!(resolve_item(&f.conn, "alpha#3")
        .unwrap()
        .start_holds
        .is_empty());
}

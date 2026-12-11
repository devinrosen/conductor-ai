//! `conductor pipeline smoke`: validate and dry-run smoke each registered downstream repo
//! against an unreleased pipeline base (#3594). The CLI supplies the check runner, as
//! `pipeline bump` does through [`super::bump::BumpDeps`], and renders the report.

use std::path::Path;

use rusqlite::Connection;

use super::bump::{ensure_worktree, pin_on_branch, resolve_smoke_ticket, NO_TICKETS_NOTE};
use super::{is_base_repo, CheckResults, CheckStatus, SmokeOutcome, SmokeTicket, ValidateOutcome};
use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::repo::Repo;
use crate::tickets::TicketSyncer;
use crate::worktree::WorktreeManager;

/// One repo's downstream smoke against an unreleased base (`pipeline smoke`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RepoSmoke {
    pub repo: String,
    /// The base version the repo's default branch pins.
    pub pin: Option<String>,
    /// The throwaway worktree the checks ran in.
    pub worktree: Option<String>,
    pub validate: Option<ValidateOutcome>,
    pub smokes: Vec<SmokeOutcome>,
    pub smoke_ticket: Option<SmokeTicket>,
    /// Why the repo was not smoked (no pin); a skip doesn't fail the command.
    pub skipped_reason: Option<String>,
    /// What stopped the repo's checks (a pin that can't be read, a worktree that can't be
    /// created); fails the command.
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

impl RepoSmoke {
    pub fn new(repo: &str) -> Self {
        Self {
            repo: repo.to_string(),
            pin: None,
            worktree: None,
            validate: None,
            smokes: Vec::new(),
            smoke_ticket: None,
            skipped_reason: None,
            error: None,
            warnings: Vec::new(),
        }
    }

    /// An error, a failed `validate --all` or a failed smoke. Skips don't count.
    pub fn failed(&self) -> bool {
        self.error.is_some()
            || self.validate.as_ref().is_some_and(|v| !v.passed)
            || self.smokes.iter().any(|s| s.status == CheckStatus::Fail)
    }
}

/// What `pipeline smoke` reports.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SmokeReport {
    pub base_dir: String,
    pub base_version: String,
    pub base_commit: String,
    pub repos: Vec<RepoSmoke>,
}

impl SmokeReport {
    /// Exit status: 1 when any repo failed, else 0.
    pub fn exit_code(&self) -> i32 {
        i32::from(self.repos.iter().any(RepoSmoke::failed))
    }
}

/// The registered repos `pipeline smoke` covers: every one except conductor-ai itself, or
/// only those `named` (in that order). A named slug that isn't registered, or names
/// conductor-ai, is an error.
pub fn select_smoke_repos<'a>(
    repos: &'a [crate::repo::Repo],
    named: &[String],
) -> Result<Vec<&'a Repo>> {
    if named.is_empty() {
        return Ok(repos
            .iter()
            .filter(|r| !is_base_repo(&r.remote_url))
            .collect());
    }
    let mut out: Vec<&crate::repo::Repo> = Vec::new();
    for slug in named {
        let Some(r) = repos.iter().find(|r| &r.slug == slug) else {
            return Err(ConductorError::InvalidInput(format!(
                "{slug} is not a registered repo"
            )));
        };
        if is_base_repo(&r.remote_url) {
            return Err(ConductorError::InvalidInput(format!(
                "{slug} is conductor-ai, the pipeline base's source; its smokes are the release \
                 smokes"
            )));
        }
        if !out.iter().any(|o| o.slug == r.slug) {
            out.push(r);
        }
    }
    Ok(out)
}

/// The throwaway worktree name for a base built from `commit`: `chore-base-smoke-<8 hex>`.
pub fn smoke_worktree_name(commit: &str, version: &str) -> String {
    let short: String = commit
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_lowercase();
    if short.is_empty() {
        format!("chore-base-smoke-{}", version.replace('.', "-"))
    } else {
        format!("chore-base-smoke-{short}")
    }
}

/// One repo of `pipeline smoke`. Never fails: every problem lands in the result.
#[allow(clippy::too_many_arguments)]
pub fn smoke_one_repo(
    conn: &Connection,
    config: &Config,
    repo: &Repo,
    wt_name: &str,
    ticket: Option<&str>,
    keep_worktree: bool,
    checker: &dyn Fn(&Path, Option<&str>) -> Result<CheckResults>,
) -> RepoSmoke {
    let mut out = RepoSmoke::new(&repo.slug);
    let branch = &repo.default_branch;
    match pin_on_branch(Path::new(&repo.local_path), branch) {
        Ok(Some(pin)) => out.pin = Some(pin),
        Ok(None) => {
            out.skipped_reason = Some(format!("no pipeline base pinned on {branch}"));
            return out;
        }
        Err(e) => {
            out.error = Some(format!("could not read the pin on {branch}: {e}"));
            return out;
        }
    }
    let given = match ticket {
        Some(id) => match TicketSyncer::new(conn).get_by_id(id) {
            Ok(t) => Some(t),
            Err(e) => {
                out.error = Some(format!("ticket {id}: {e}"));
                return out;
            }
        },
        None => None,
    };
    match resolve_smoke_ticket(conn, &repo.id, given.as_ref()) {
        Ok(t) => out.smoke_ticket = t,
        Err(e) => {
            out.error = Some(format!("could not pick a ticket for the smokes: {e}"));
            return out;
        }
    }

    let wt = match ensure_worktree(conn, config, &repo.slug, &repo.id, wt_name, branch, None) {
        Ok((wt, warnings)) => {
            out.warnings.extend(warnings);
            wt
        }
        Err(e) => {
            out.error = Some(format!("could not create worktree {wt_name}: {e}"));
            return out;
        }
    };
    out.worktree = Some(wt.path.clone());

    let ticket_id = out.smoke_ticket.as_ref().map(|t| t.id.clone());
    match checker(Path::new(&wt.path), ticket_id.as_deref()) {
        Ok(results) => {
            out.validate = Some(results.validate);
            out.smokes = results.smokes;
            if out.smoke_ticket.is_none() {
                for s in out.smokes.iter_mut() {
                    if s.status == CheckStatus::Skip
                        && s.missing_inputs.iter().any(|i| i == "ticket_id")
                    {
                        s.note = Some(NO_TICKETS_NOTE.to_string());
                    }
                }
            }
        }
        Err(e) => out.error = Some(format!("the checks could not run: {e}")),
    }

    if !keep_worktree {
        if let Err(e) = WorktreeManager::new(conn, config).delete_by_id(&wt.id) {
            out.warnings
                .push(format!("could not delete worktree {}: {e}", wt.path));
        } else {
            out.worktree = None;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered(slug: &str, remote: &str) -> crate::repo::Repo {
        serde_json::from_value(serde_json::json!({
            "id": format!("id-{slug}"),
            "slug": slug,
            "local_path": format!("/repos/{slug}"),
            "remote_url": remote,
            "default_branch": "main",
            "workspace_dir": "/ws",
            "created_at": "2026-01-01T00:00:00Z",
            "allow_agent_issue_creation": false,
        }))
        .unwrap()
    }

    fn registered_repos() -> Vec<crate::repo::Repo> {
        vec![
            registered("conductor-ai", "git@github.com:devinrosen/conductor-ai.git"),
            registered("aperture", "https://github.com/devinrosen/aperture"),
            registered("runkon", "https://github.com/runkon/runkon.git"),
        ]
    }

    #[test]
    fn smoke_selection_leaves_out_conductor_ai() {
        let repos = registered_repos();
        let slugs: Vec<&str> = select_smoke_repos(&repos, &[])
            .unwrap()
            .iter()
            .map(|r| r.slug.as_str())
            .collect();
        assert_eq!(slugs, ["aperture", "runkon"]);
    }

    #[test]
    fn smoke_selection_keeps_named_repos_in_order_once() {
        let repos = registered_repos();
        let named = vec!["runkon".to_string(), "aperture".into(), "runkon".into()];
        let slugs: Vec<&str> = select_smoke_repos(&repos, &named)
            .unwrap()
            .iter()
            .map(|r| r.slug.as_str())
            .collect();
        assert_eq!(slugs, ["runkon", "aperture"]);
    }

    #[test]
    fn smoke_selection_refuses_unknown_repos_and_conductor_ai() {
        let repos = registered_repos();
        let err = select_smoke_repos(&repos, &["nope".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a registered repo"), "{err}");
        let err = select_smoke_repos(&repos, &["conductor-ai".to_string()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("base's source"), "{err}");
    }

    #[test]
    fn smoke_worktree_name_uses_the_short_commit() {
        assert_eq!(
            smoke_worktree_name("ABCdef0123456789", "0.27.7"),
            "chore-base-smoke-abcdef01"
        );
        assert_eq!(smoke_worktree_name("", "0.27.7"), "chore-base-smoke-0-27-7");
    }

    fn smoke(workflow: &str, status: CheckStatus) -> SmokeOutcome {
        SmokeOutcome {
            workflow: workflow.into(),
            status,
            run_id: (status == CheckStatus::Pass).then(|| format!("run-{workflow}")),
            error: (status == CheckStatus::Fail).then(|| "boom".to_string()),
            missing_inputs: Vec::new(),
            warnings: Vec::new(),
            note: None,
        }
    }

    fn smoke_report() -> SmokeReport {
        let mut ok = RepoSmoke::new("aperture");
        ok.pin = Some("0.27.6".into());
        ok.validate = Some(ValidateOutcome {
            passed: true,
            detail: "5 workflow(s) passed".into(),
        });
        ok.smokes = vec![
            smoke("review-pr", CheckStatus::Pass),
            smoke("ticket-to-pr", CheckStatus::Skip),
        ];
        let mut skipped = RepoSmoke::new("notes");
        skipped.skipped_reason = Some("no pipeline base pinned on main".into());
        SmokeReport {
            base_dir: "/tmp/base".into(),
            base_version: "0.27.7".into(),
            base_commit: "0123456789abcdef".into(),
            repos: vec![ok, skipped],
        }
    }

    #[test]
    fn smoke_exit_code_fails_only_on_a_failure() {
        let mut r = smoke_report();
        assert_eq!(r.exit_code(), 0, "a pass and skips succeed");

        r.repos[0].smokes[0].status = CheckStatus::Fail;
        assert_eq!(r.exit_code(), 1, "a failed smoke");

        let mut r = smoke_report();
        r.repos[0].validate.as_mut().unwrap().passed = false;
        assert_eq!(r.exit_code(), 1, "a failed validate");

        let mut r = smoke_report();
        r.repos[1].skipped_reason = None;
        r.repos[1].error = Some("could not create worktree".into());
        assert_eq!(r.exit_code(), 1, "a repo that could not run");
    }

    #[test]
    fn smoke_json_names_every_field() {
        let v = serde_json::to_value(smoke_report()).unwrap();
        assert_eq!(v["base_version"], "0.27.7");
        let repo = &v["repos"][0];
        for key in [
            "repo",
            "pin",
            "worktree",
            "validate",
            "smokes",
            "smoke_ticket",
            "skipped_reason",
            "error",
            "warnings",
        ] {
            assert!(repo.get(key).is_some(), "missing {key}: {repo}");
        }
        assert_eq!(repo["smokes"][0]["run_id"], "run-review-pr");
    }

    /// A registered repo whose checkout is a git repo pinning `pin` (or none), with an
    /// active worktree row named `wt_name` so the smoke reuses it and creates nothing.
    fn smoke_fixture(pin: Option<&str>, wt_name: &str) -> (tempfile::TempDir, Connection, Repo) {
        use crate::test_helpers::{git_fixture, insert_test_repo, insert_test_worktree};
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        git_fixture(&checkout, &["init", "-q", "-b", "main"]);
        crate::test_helpers::write_fixture(&checkout, "README", "x\n");
        if let Some(p) = pin {
            crate::test_helpers::write_fixture(
                &checkout,
                ".conductor/pipeline.toml",
                format!("base = \"{p}\"\n"),
            );
        }
        git_fixture(&checkout, &["add", "-A"]);
        git_fixture(&checkout, &["commit", "-q", "-m", "init"]);
        let wt = root.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let conn = crate::test_helpers::create_test_conn();
        insert_test_repo(&conn, "r1", "alpha", &checkout.display().to_string());
        insert_test_worktree(&conn, "w1", "r1", wt_name, &wt.display().to_string());
        let repo = crate::repo::RepoManager::new(&conn, &Config::default())
            .get_by_slug("alpha")
            .unwrap();
        (root, conn, repo)
    }

    fn run_smoke_one(
        conn: &Connection,
        repo: &Repo,
        checker: &dyn Fn(&Path, Option<&str>) -> Result<CheckResults>,
    ) -> RepoSmoke {
        smoke_one_repo(
            conn,
            &Config::default(),
            repo,
            "chore-base-smoke-test",
            None,
            true,
            checker,
        )
    }

    fn checks(passed: bool, smoke_status: CheckStatus) -> CheckResults {
        CheckResults {
            validate: ValidateOutcome {
                passed,
                detail: "detail".into(),
            },
            smokes: vec![smoke("review-pr", smoke_status)],
        }
    }

    #[test]
    fn smoke_one_repo_skips_a_repo_with_no_pin_without_running_checks() {
        let (_root, conn, repo) = smoke_fixture(None, "chore-base-smoke-test");
        let called = std::cell::Cell::new(false);
        let checker = |_: &Path, _: Option<&str>| -> Result<CheckResults> {
            called.set(true);
            Err(ConductorError::InvalidInput("unreachable".into()))
        };
        let out = run_smoke_one(&conn, &repo, &checker);
        assert!(!called.get(), "the checker must not run");
        assert!(out
            .skipped_reason
            .unwrap()
            .contains("no pipeline base pinned"));
        assert!(out.error.is_none() && out.pin.is_none());
    }

    #[test]
    fn smoke_one_repo_fails_on_a_failed_check() {
        let (_root, conn, repo) = smoke_fixture(Some("0.27.6"), "chore-base-smoke-test");
        let failed_smoke = |_: &Path, _: Option<&str>| -> Result<CheckResults> {
            Ok(checks(true, CheckStatus::Fail))
        };
        let out = run_smoke_one(&conn, &repo, &failed_smoke);
        assert_eq!(out.pin.as_deref(), Some("0.27.6"));
        assert!(out.worktree.is_some(), "kept worktree is reported");
        assert!(out.failed());

        let failed_validate = |_: &Path, _: Option<&str>| -> Result<CheckResults> {
            Ok(checks(false, CheckStatus::Pass))
        };
        assert!(run_smoke_one(&conn, &repo, &failed_validate).failed());

        let passing = |_: &Path, _: Option<&str>| -> Result<CheckResults> {
            Ok(checks(true, CheckStatus::Pass))
        };
        assert!(!run_smoke_one(&conn, &repo, &passing).failed());
    }

    #[test]
    fn smoke_one_repo_records_a_checker_error() {
        let (_root, conn, repo) = smoke_fixture(Some("0.27.6"), "chore-base-smoke-test");
        let checker = |_: &Path, _: Option<&str>| -> Result<CheckResults> {
            Err(ConductorError::InvalidInput("no conductor binary".into()))
        };
        let out = run_smoke_one(&conn, &repo, &checker);
        let err = out.error.clone().unwrap();
        assert!(err.contains("the checks could not run"), "{err}");
        assert!(err.contains("no conductor binary"), "{err}");
        assert!(out.failed());
    }
}

//! `workflow review-show` / MCP `conductor_get_review`: one `review-pr` run's review as
//! structured data (#3092).
//!
//! The report is built from the database alone: the run row, its latest step rows and
//! the definition snapshot. The `review-aggregator` output is passed through as JSON so
//! a new aggregator field needs no change here. The posted review's URL comes from the
//! `submit-review` step's output, which `submit-review.sh` records after posting.

use std::collections::HashMap;
use std::fmt::Write as _;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{ConductorError, Result};
use crate::workflow::run_stats::parse_output;

const REVIEW_WORKFLOW: &str = "review-pr";
const AGGREGATOR_STEP: &str = "review-aggregator";
const SUBMIT_STEP: &str = "submit-review";
const VALIDATE_STEP: &str = "validate-workflows";
/// The step that resolves the `scope` input (`auto` by default) to `full` or
/// `incremental` (#3627).
const RESOLVE_SCOPE_STEP: &str = "resolve-scope";
/// The parallel block's output name that marks the reviewer fan-out.
const REVIEWERS_OUTPUT: &str = "review-findings";
/// Steps that start with `review-` but are not reviewers (snapshot fallback only).
const NON_REVIEWER_STEPS: &[&str] = &[AGGREGATOR_STEP, "review-reply-check"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReviewScope {
    /// `full` or `incremental`.
    pub kind: String,
    /// The sha an incremental review started from.
    pub since: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReviewerStatus {
    pub name: String,
    /// The step's status (`completed`, `failed`, `skipped`, ...), or `not_started`.
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PostedReview {
    pub url: Option<String>,
    pub id: Option<i64>,
    /// `APPROVE`, `COMMENT` or `REQUEST_CHANGES`.
    pub event: Option<String>,
    /// The verdict the submit-review step posted; may differ from the aggregator's.
    #[serde(default)]
    pub overall_approved: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewReport {
    pub run_id: String,
    pub workflow_name: String,
    pub status: String,
    pub dry_run: bool,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub repo_id: Option<String>,
    pub pr_number: Option<u64>,
    /// The commit the review is of: the `submit-review` step's `reviewed_sha`, else the
    /// `resolve-scope` step's `review_head`. `None` when neither recorded one.
    pub commit: Option<String>,
    pub parent_workflow_run_id: Option<String>,
    pub scope: ReviewScope,
    pub reviewers: Vec<ReviewerStatus>,
    /// The final verdict: the posted review's `overall_approved` when recorded, else the
    /// aggregator's.
    pub approved: Option<bool>,
    /// The aggregator's output (`blocking_findings`, `answered_findings`,
    /// `off_diff_findings`, `overall_approved`, ...) without `markers` and `context`.
    pub review: Option<Value>,
    pub aggregator_status: Option<String>,
    pub posted_review: Option<PostedReview>,
    pub notes: Vec<String>,
}

fn not_found(msg: String) -> ConductorError {
    ConductorError::Workflow(msg)
}

/// Resolve `run_id` to a `review-pr` run: the run itself, or, for any other workflow
/// (a ticket-to-pr or iterate-pr id), the most recent `review-pr` descendant.
pub fn resolve_review_run(conn: &Connection, run_id: &str) -> Result<String> {
    match newest_review_run(conn, run_id)? {
        NewestReview::Found(id) => Ok(id),
        NewestReview::Missing(name) => Err(not_found(format!(
            "run {run_id} is a '{name}' run with no review-pr run under it"
        ))),
    }
}

/// What [`newest_review_run`] found below a run.
pub enum NewestReview {
    /// The `review-pr` run: the run itself, or its newest `review-pr` descendant.
    Found(String),
    /// No `review-pr` run: the run's own workflow name.
    Missing(String),
}

/// The run itself when it is a `review-pr` run, else its newest `review-pr` descendant
/// (by `started_at`, then id). An unknown run is [`ConductorError::WorkflowRunNotFound`].
pub fn newest_review_run(conn: &Connection, run_id: &str) -> Result<NewestReview> {
    let name: Option<String> = conn
        .query_row(
            "SELECT workflow_name FROM workflow_runs WHERE id = ?1",
            params![run_id],
            |r| r.get(0),
        )
        .optional()?;
    let name = name.ok_or_else(|| ConductorError::WorkflowRunNotFound {
        id: run_id.to_string(),
    })?;
    if name == REVIEW_WORKFLOW {
        return Ok(NewestReview::Found(run_id.to_string()));
    }
    let found: Option<String> = conn
        .query_row(
            "WITH RECURSIVE tree(id) AS (
                 SELECT id FROM workflow_runs WHERE parent_workflow_run_id = ?1
                 UNION
                 SELECT w.id FROM workflow_runs w JOIN tree t ON w.parent_workflow_run_id = t.id
             )
             SELECT w.id FROM workflow_runs w JOIN tree t ON w.id = t.id
             WHERE w.workflow_name = ?2 ORDER BY w.started_at DESC, w.id DESC LIMIT 1",
            params![run_id, REVIEW_WORKFLOW],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match found {
        Some(id) => NewestReview::Found(id),
        None => NewestReview::Missing(name),
    })
}

/// The newest `review-pr` run (any status) for a PR in one repo.
pub fn latest_review_run_for_pr(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
) -> Result<Option<String>> {
    // Inputs store the PR number as a string, so compare as text.
    let id = conn
        .query_row(
            "SELECT id FROM workflow_runs WHERE workflow_name = ?1 AND repo_id = ?2 \
             AND CAST(json_extract(inputs, '$.pr_number') AS TEXT) = ?3 \
             ORDER BY started_at DESC, id DESC LIMIT 1",
            params![REVIEW_WORKFLOW, repo_id, pr_number.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id)
}

/// Resolve a caller's selector to a `review-pr` run id: either a run id (a review, or a
/// parent run), or a repo (by id) plus a PR number. Exactly one form is accepted.
pub fn find_review_run(
    conn: &Connection,
    run_id: Option<&str>,
    repo_id: Option<&str>,
    pr_number: Option<u64>,
) -> Result<String> {
    reject_run_id_with_selector(run_id, repo_id.is_some(), pr_number)?;
    match (run_id, repo_id, pr_number) {
        (Some(id), _, _) => resolve_review_run(conn, id),
        (None, Some(repo), Some(pr)) => latest_review_run_for_pr(conn, repo, pr)?
            .ok_or_else(|| not_found(format!("no review-pr run found for PR #{pr} in that repo"))),
        (None, None, Some(_)) => Err(not_found(
            "a PR number needs a repo: PR numbers are per repo".into(),
        )),
        (None, Some(_), None) => Err(not_found("a repo needs a PR number".into())),
        (None, None, None) => Err(not_found(
            "pass a run id, or a repo with a PR number".into(),
        )),
    }
}

/// The run-id-vs-repo/PR conflict rule, shared by [`find_review_run`] and
/// [`find_review_run_by_slug`] so it is checked in one place.
fn reject_run_id_with_selector(
    run_id: Option<&str>,
    has_repo: bool,
    pr_number: Option<u64>,
) -> Result<()> {
    if run_id.is_some() && (has_repo || pr_number.is_some()) {
        return Err(not_found(
            "pass either a run id or a repo with a PR number, not both".into(),
        ));
    }
    Ok(())
}

/// Like [`find_review_run`], but the repo is given by slug. The run-id-vs-repo/PR conflict
/// is rejected before the slug is looked up.
pub fn find_review_run_by_slug(
    conn: &Connection,
    config: &crate::config::Config,
    run_id: Option<&str>,
    repo_slug: Option<&str>,
    pr_number: Option<u64>,
) -> Result<String> {
    reject_run_id_with_selector(run_id, repo_slug.is_some(), pr_number)?;
    let repo_id = match repo_slug {
        Some(slug) => Some(
            crate::repo::RepoManager::new(conn, config)
                .get_by_slug(slug)?
                .id,
        ),
        None => None,
    };
    find_review_run(conn, run_id, repo_id.as_deref(), pr_number)
}

struct StepInfo {
    status: String,
    output: Option<Value>,
}

/// Latest row per step name (highest iteration, then latest start): resume and retries
/// can leave several rows.
fn latest_steps(conn: &Connection, run_id: &str) -> Result<HashMap<String, StepInfo>> {
    let mut stmt = conn.prepare(
        "SELECT step_name, status, structured_output FROM workflow_run_steps \
         WHERE workflow_run_id = ?1 ORDER BY iteration, started_at, position",
    )?;
    let rows = stmt
        .query_map(params![run_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = HashMap::new();
    for (name, status, raw) in rows {
        let output = parse_output(raw, run_id, &name);
        out.insert(name, StepInfo { status, output });
    }
    Ok(out)
}

/// Reviewer names from the snapshot's parallel block that outputs `review-findings`.
/// `None` when the snapshot is missing, unparseable, or has no such block.
fn snapshot_reviewers(snapshot: Option<&str>) -> Option<Vec<String>> {
    let v: Value = serde_json::from_str(snapshot?).ok()?;
    let body = v.get("body")?.as_array()?;
    let block = body.iter().find(|n| {
        n.get("type").and_then(Value::as_str) == Some("parallel")
            && n.get("output").and_then(Value::as_str) == Some(REVIEWERS_OUTPUT)
    })?;
    let names: Vec<String> = block
        .get("calls")?
        .as_array()?
        .iter()
        .filter_map(|c| c.get("value").and_then(Value::as_str).map(String::from))
        .collect();
    (!names.is_empty()).then_some(names)
}

fn strip_markers(mut v: Value) -> Value {
    if let Some(o) = v.as_object_mut() {
        o.remove("markers");
        o.remove("context");
    }
    v
}

fn posted_review(output: &Value) -> Option<PostedReview> {
    let url = output
        .get("review_url")
        .and_then(Value::as_str)
        .map(String::from);
    let id = output.get("review_id").and_then(Value::as_i64);
    let event = output
        .get("event")
        .and_then(Value::as_str)
        .map(String::from);
    let overall_approved = output.get("overall_approved").and_then(Value::as_bool);
    (url.is_some() || id.is_some() || event.is_some() || overall_approved.is_some()).then_some(
        PostedReview {
            url,
            id,
            event,
            overall_approved,
        },
    )
}

/// Build the report for one `review-pr` run.
pub fn load_review_report(conn: &Connection, run_id: &str) -> Result<ReviewReport> {
    type RunCols = (
        String,
        String,
        bool,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<RunCols> = conn
        .query_row(
            "SELECT workflow_name, status, dry_run, started_at, ended_at, repo_id, \
             parent_workflow_run_id, inputs, definition_snapshot \
             FROM workflow_runs WHERE id = ?1",
            params![run_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()?;
    let (workflow_name, status, dry_run, started_at, ended_at, repo_id, parent, inputs, snapshot) =
        row.ok_or_else(|| ConductorError::WorkflowRunNotFound {
            id: run_id.to_string(),
        })?;
    if workflow_name != REVIEW_WORKFLOW {
        return Err(not_found(format!(
            "run {run_id} is a '{workflow_name}' run, not review-pr"
        )));
    }

    let mut notes = Vec::new();
    let inputs: Value = match inputs.as_deref() {
        Some(s) => serde_json::from_str(s).unwrap_or_else(|e| {
            notes.push(format!(
                "run inputs could not be parsed ({e}); scope and PR number are unknown"
            ));
            Value::Null
        }),
        None => Value::Null,
    };
    let input_str = |k: &str| {
        inputs.get(k).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    };
    let pr_number = input_str("pr_number").and_then(|s| s.parse::<u64>().ok());

    let steps = latest_steps(conn, run_id)?;

    // The resolve-scope step's output when it ran, so an `auto` run reports what it
    // actually reviewed; otherwise the inputs (older runs, dry runs).
    let resolved = steps
        .get(RESOLVE_SCOPE_STEP)
        .and_then(|s| s.output.as_ref())
        .and_then(|o| {
            let field = |a: &str, b: &str| {
                o.get(a)
                    .or_else(|| o.get(b))
                    .and_then(Value::as_str)
                    .map(String::from)
            };
            field("scope", "review_scope").map(|scope| (scope, field("since", "review_since")))
        });
    let (scope_kind, since) = match resolved {
        Some((scope, since)) => (Some(scope), since),
        None => (input_str("scope"), input_str("since")),
    };
    let since = since.filter(|s| !s.is_empty());
    let scope = if scope_kind.as_deref() == Some("incremental") && since.is_some() {
        ReviewScope {
            kind: "incremental".into(),
            since,
        }
    } else {
        ReviewScope {
            kind: "full".into(),
            since: None,
        }
    };

    let names = match snapshot_reviewers(snapshot.as_deref()) {
        Some(mut names) => {
            if steps.contains_key(VALIDATE_STEP) {
                names.push(VALIDATE_STEP.to_string());
            }
            names
        }
        None => {
            notes.push(
                "reviewer list taken from step names: the definition snapshot has no review-findings block"
                    .into(),
            );
            let mut names: Vec<String> = steps
                .keys()
                .filter(|n| {
                    (n.starts_with("review-") && !NON_REVIEWER_STEPS.contains(&n.as_str()))
                        || n.as_str() == VALIDATE_STEP
                })
                .cloned()
                .collect();
            names.sort();
            names
        }
    };
    let reviewers = names
        .into_iter()
        .map(|name| {
            let status = steps
                .get(&name)
                .map(|s| s.status.clone())
                .unwrap_or_else(|| "not_started".into());
            ReviewerStatus { name, status }
        })
        .collect();

    let agg = steps.get(AGGREGATOR_STEP);
    let aggregator_status = agg.map(|s| s.status.clone());
    let review = agg.and_then(|s| s.output.clone()).map(strip_markers);
    if review.is_none() {
        notes.push(match status.as_str() {
            "running" | "pending" | "waiting" => {
                format!("run is {status}: the review-aggregator has not produced output yet")
            }
            _ => format!("run is {status} and the review-aggregator produced no output"),
        });
    }

    let nonempty_str = |step: &str, key: &str| {
        steps
            .get(step)
            .filter(|s| step != SUBMIT_STEP || s.status == "completed")
            .and_then(|s| s.output.as_ref())
            .and_then(|o| o.get(key))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(String::from)
    };
    let commit = nonempty_str(SUBMIT_STEP, "reviewed_sha")
        .or_else(|| nonempty_str(RESOLVE_SCOPE_STEP, "review_head"));

    let posted = steps.get(SUBMIT_STEP).and_then(|s| {
        if s.status == "completed" {
            s.output.as_ref().and_then(posted_review)
        } else {
            None
        }
    });
    if posted.is_none() {
        notes.push(if dry_run {
            "dry run: no review was posted".into()
        } else {
            "posted review not recorded: the run has not submitted a review, or it predates the submit-review output (#3092)"
                .into()
        });
    } else if posted.as_ref().is_some_and(|p| p.url.is_none()) {
        notes.push("the review was posted but its URL could not be looked up".into());
    }

    let agg_approved = review
        .as_ref()
        .and_then(|v| v.get("overall_approved"))
        .and_then(Value::as_bool);
    let posted_approved = posted.as_ref().and_then(|p| p.overall_approved);
    let approved = posted_approved.or(agg_approved);
    if let (Some(p), Some(a)) = (posted_approved, agg_approved) {
        if p != a {
            let event = posted
                .as_ref()
                .and_then(|p| p.event.as_deref())
                .unwrap_or("unknown");
            notes.push(format!(
                "the posted review overrides the aggregator: submit-review posted {} (event {event}), the aggregator reported overall_approved={a}",
                if p { "approved" } else { "changes requested" }
            ));
        }
    }

    Ok(ReviewReport {
        run_id: run_id.to_string(),
        workflow_name,
        status,
        dry_run,
        started_at,
        ended_at,
        repo_id,
        pr_number,
        commit,
        parent_workflow_run_id: parent,
        scope,
        reviewers,
        approved,
        review,
        aggregator_status,
        posted_review: posted,
        notes,
    })
}

fn finding_list(review: &Value, key: &str) -> Vec<Value> {
    review
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// A finding's text: its `message`, or its `title` when the message is empty.
fn finding_text(f: &Value) -> &str {
    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("");
    if s("message").is_empty() {
        s("title")
    } else {
        s("message")
    }
}

/// One blocking finding, as a wait result gives it (#4518).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlockingFinding {
    pub file: String,
    /// `None` when the finding has no line (the aggregator writes `0` for that).
    pub line: Option<u64>,
    pub reviewer: String,
    pub text: String,
}

impl BlockingFinding {
    fn from_value(f: &Value) -> Self {
        let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let line = match f.get("line") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(l)) => l.trim().parse::<u64>().ok(),
            _ => None,
        }
        .filter(|&l| l != 0);
        Self {
            file: s("file"),
            line,
            reviewer: s("reviewer"),
            text: finding_text(f).to_string(),
        }
    }
}

/// A finished review's verdict and blocking findings, as `workflow wait` and
/// `conductor_wait_run` give it (#4518). Built from the [`ReviewReport`] `review-show`
/// prints, so the two can't disagree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WaitReview {
    /// The `review-pr` run.
    pub run_id: String,
    pub pr_number: Option<u64>,
    pub commit: Option<String>,
    /// The final verdict (the posted review's, else the aggregator's).
    pub approved: Option<bool>,
    /// `APPROVE`, `COMMENT` or `REQUEST_CHANGES`; `None` when nothing was posted (a dry run).
    pub event: Option<String>,
    pub blocking: Vec<BlockingFinding>,
}

impl From<&ReviewReport> for WaitReview {
    fn from(r: &ReviewReport) -> Self {
        let blocking = r
            .review
            .as_ref()
            .map(|v| finding_list(v, "blocking_findings"))
            .unwrap_or_default()
            .iter()
            .map(BlockingFinding::from_value)
            .collect();
        Self {
            run_id: r.run_id.clone(),
            pr_number: r.pr_number,
            commit: r.commit.clone(),
            approved: r.approved,
            event: r.posted_review.as_ref().and_then(|p| p.event.clone()),
            blocking,
        }
    }
}

/// The review a wait on `run_id` reports: the newest `review-pr` run, as
/// [`resolve_review_run`] finds it, once that run has finished. `None` when there is no
/// review below the run, or the newest one hasn't finished (an older, superseded review is
/// not reported).
pub fn review_for_wait(conn: &Connection, run_id: &str) -> Result<Option<WaitReview>> {
    let NewestReview::Found(review_id) = newest_review_run(conn, run_id)? else {
        return Ok(None);
    };
    let report = load_review_report(conn, &review_id)?;
    let finished = report
        .status
        .parse::<crate::workflow::WorkflowRunStatus>()
        .is_ok_and(|s| s.is_terminal());
    Ok(finished.then(|| WaitReview::from(&report)))
}

fn format_finding(f: &Value) -> String {
    let s = |k: &str| f.get(k).and_then(Value::as_str).unwrap_or("");
    let line = match f.get("line") {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(l)) => l.clone(),
        _ => String::new(),
    };
    let loc = if line.is_empty() {
        s("file").to_string()
    } else {
        format!("{}:{}", s("file"), line)
    };
    let msg = finding_text(f);
    format!(
        "  - {} {} ({}) — {}",
        s("severity"),
        loc,
        s("reviewer"),
        msg
    )
}

/// Human-readable form of a report.
pub fn format_review_report(r: &ReviewReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Review run:  {}", r.run_id);
    let _ = writeln!(out, "Status:      {}", r.status);
    if let Some(pr) = r.pr_number {
        let _ = writeln!(out, "PR:          #{pr}");
    }
    match &r.scope.since {
        Some(since) => {
            let _ = writeln!(out, "Scope:       {} since {since}", r.scope.kind);
        }
        None => {
            let _ = writeln!(out, "Scope:       {}", r.scope.kind);
        }
    }
    let _ = writeln!(
        out,
        "Approved:    {}",
        match r.approved {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        }
    );
    if let Some(p) = &r.posted_review {
        let _ = writeln!(
            out,
            "Posted:      {} {}",
            p.event.as_deref().unwrap_or("?"),
            p.url.as_deref().unwrap_or("(url not recorded)")
        );
    }
    let list = |status_is: bool| {
        r.reviewers
            .iter()
            .filter(|x| (x.status == "skipped") == status_is)
            .map(|x| {
                if status_is || x.status == "completed" {
                    x.name.clone()
                } else {
                    format!("{} ({})", x.name, x.status)
                }
            })
            .collect::<Vec<_>>()
    };
    let _ = writeln!(out, "Reviewers:   ran: {}", list(false).join(", "));
    let skipped = list(true);
    if !skipped.is_empty() {
        let _ = writeln!(out, "             skipped: {}", skipped.join(", "));
    }
    if let Some(review) = &r.review {
        if let Some(summary) = review.get("summary").and_then(Value::as_str) {
            let _ = writeln!(out, "\nSummary: {summary}");
        }
        // (key, title, shown only when non-empty)
        for (key, title, optional) in [
            ("blocking_findings", "Blocking findings", false),
            ("answered_findings", "Answered findings", false),
            // Previous-round findings reply-check couldn't confirm fixed (#3749).
            ("unverified_findings", "Possibly fixed, not re-raised", true),
            // Previous-round findings their reviewer ruled resolved (#4689).
            ("resolved_findings", "Resolved, says the reviewer", true),
            ("off_diff_findings", "Off-diff findings", false),
        ] {
            let items = finding_list(review, key);
            if optional && items.is_empty() {
                continue;
            }
            let _ = writeln!(out, "\n{title} ({}):", items.len());
            for f in &items {
                let _ = writeln!(out, "{}", format_finding(f));
            }
        }
    }
    if !r.notes.is_empty() {
        let _ = writeln!(out, "\nNotes:");
        for n in &r.notes {
            let _ = writeln!(out, "  - {n}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers;

    fn db() -> Connection {
        let conn = test_helpers::setup_db();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        conn: &Connection,
        id: &str,
        name: &str,
        status: &str,
        parent: Option<&str>,
        repo: Option<&str>,
        started: &str,
        inputs: Option<&str>,
        snapshot: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO workflow_runs (id, workflow_name, parent_run_id, status, dry_run, \
             trigger, started_at, iteration, parent_workflow_run_id, repo_id, inputs, \
             definition_snapshot) VALUES (?1, ?2, 'PA', ?3, 0, 'manual', ?4, 0, ?5, ?6, ?7, ?8)",
            params![id, name, status, started, parent, repo, inputs, snapshot],
        )
        .unwrap();
    }

    fn step(conn: &Connection, run: &str, name: &str, status: &str, iter: i64, out: Option<&str>) {
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration, structured_output) \
             VALUES (?1, ?2, ?3, 'actor', ?4, 0, ?5, ?6, ?7)",
            params![
                format!("{run}-{name}-{iter}"),
                run,
                name,
                status,
                format!("2026-01-01T00:0{iter}:00Z"),
                iter,
                out
            ],
        )
        .unwrap();
    }

    const SNAPSHOT: &str = r#"{"body":[{"type":"call","kind":"name","value":"resolve"},{"type":"parallel","output":"review-findings","calls":[{"kind":"name","value":"review-architecture"},{"kind":"name","value":"review-security"},{"kind":"name","value":"review-db"}]}]}"#;
    const AGG: &str = r#"{"markers":["x"],"context":"c","reviewed_by":"a","blocking_findings":[{"severity":"high","file":"a.rs","line":3,"reviewer":"Security","message":"bad"}],"answered_findings":[],"off_diff_findings":[],"summary":"s","overall_approved":false}"#;
    const SUBMIT: &str = r#"{"markers":[],"context":"c","review_id":42,"review_url":"https://github.com/o/r/pull/1#pullrequestreview-42","event":"REQUEST_CHANGES","overall_approved":false}"#;

    fn full_fixture(conn: &Connection, inputs: &str) {
        run(
            conn,
            "R",
            "review-pr",
            "completed",
            None,
            Some("repo1"),
            "2026-01-01T00:00:00Z",
            Some(inputs),
            Some(SNAPSHOT),
        );
        step(conn, "R", "review-architecture", "completed", 0, Some("{}"));
        step(conn, "R", "review-security", "completed", 0, Some("{}"));
        step(conn, "R", "review-db", "skipped", 0, None);
        step(conn, "R", "validate-workflows", "completed", 0, Some("{}"));
        step(conn, "R", "review-aggregator", "completed", 0, Some(AGG));
        step(conn, "R", "submit-review", "completed", 0, Some(SUBMIT));
    }

    #[test]
    fn full_report() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"full","since":""}"#);
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.pr_number, Some(7));
        assert_eq!(r.scope.kind, "full");
        assert_eq!(r.scope.since, None);
        let names: Vec<_> = r
            .reviewers
            .iter()
            .map(|x| (x.name.as_str(), x.status.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("review-architecture", "completed"),
                ("review-security", "completed"),
                ("review-db", "skipped"),
                ("validate-workflows", "completed"),
            ]
        );
        let review = r.review.as_ref().unwrap();
        assert!(review.get("markers").is_none() && review.get("context").is_none());
        assert_eq!(review["overall_approved"], false);
        assert_eq!(review["blocking_findings"][0]["file"], "a.rs");
        let p = r.posted_review.unwrap();
        assert_eq!(p.id, Some(42));
        assert_eq!(p.event.as_deref(), Some("REQUEST_CHANGES"));
        assert!(p.url.unwrap().ends_with("pullrequestreview-42"));
        assert_eq!(p.overall_approved, Some(false));
        assert_eq!(r.approved, Some(false));
        assert!(r.notes.is_empty(), "{:?}", r.notes);
    }

    const AGG_APPROVED: &str =
        r#"{"markers":[],"context":"c","blocking_findings":[],"overall_approved":true}"#;

    /// Make the aggregator approve and give `submit-review` the output `submit`.
    fn set_aggregator_approved_and_submit(conn: &Connection, submit: &str) {
        for (step_name, output) in [
            ("review-aggregator", AGG_APPROVED),
            ("submit-review", submit),
        ] {
            conn.execute(
                "UPDATE workflow_run_steps SET structured_output = ?1 WHERE step_name = ?2",
                [output, step_name],
            )
            .unwrap();
        }
    }

    #[test]
    fn posted_verdict_overrides_aggregator() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"full","since":""}"#);
        set_aggregator_approved_and_submit(
            &conn,
            r#"{"overall_approved":false,"event":"COMMENT","review_id":5,"review_url":"u","markers":[]}"#,
        );
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.approved, Some(false));
        assert_eq!(r.review.as_ref().unwrap()["overall_approved"], true);
        assert!(
            r.notes
                .iter()
                .any(|n| n.contains("overrides the aggregator")),
            "{:?}",
            r.notes
        );
        let text = format_review_report(&r);
        assert!(text.contains("Approved:    no"), "{text}");
    }

    #[test]
    fn posted_without_verdict_falls_back_to_aggregator() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"full","since":""}"#);
        set_aggregator_approved_and_submit(
            &conn,
            r#"{"review_id":1,"review_url":"u","event":"APPROVE"}"#,
        );
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.approved, Some(true));
        assert_eq!(r.posted_review.unwrap().overall_approved, None);
        assert!(
            !r.notes.iter().any(|n| n.contains("overrides")),
            "{:?}",
            r.notes
        );
    }

    #[test]
    fn incremental_scope_has_since() {
        let conn = db();
        full_fixture(
            &conn,
            r#"{"pr_number":7,"scope":"incremental","since":"abc123"}"#,
        );
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.pr_number, Some(7));
        assert_eq!(r.scope.kind, "incremental");
        assert_eq!(r.scope.since.as_deref(), Some("abc123"));
    }

    #[test]
    fn incremental_without_since_is_full() {
        let conn = db();
        full_fixture(&conn, r#"{"scope":"incremental","since":""}"#);
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.scope.kind, "full");
    }

    #[test]
    fn auto_scope_reports_the_resolved_scope() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"auto","since":""}"#);
        step(
            &conn,
            "R",
            "resolve-scope",
            "completed",
            0,
            Some(
                r#"{"markers":[],"context":"c","review_scope":"incremental","review_since":"abc","reuse_review_id":"","scope":"incremental","since":"abc"}"#,
            ),
        );
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.scope.kind, "incremental");
        assert_eq!(r.scope.since.as_deref(), Some("abc"));
        assert!(
            !r.reviewers.iter().any(|x| x.name == "resolve-scope"),
            "{:?}",
            r.reviewers
        );
    }

    #[test]
    fn auto_scope_without_resolve_step_is_full() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"auto","since":""}"#);
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.scope.kind, "full");
        assert_eq!(r.scope.since, None);
    }

    #[test]
    fn string_wrapped_output_is_parsed() {
        let conn = db();
        run(
            &conn,
            "R",
            "review-pr",
            "completed",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            Some(SNAPSHOT),
        );
        let wrapped = serde_json::to_string(AGG).unwrap();
        step(
            &conn,
            "R",
            "review-aggregator",
            "completed",
            0,
            Some(&wrapped),
        );
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.review.unwrap()["summary"], "s");
    }

    #[test]
    fn latest_iteration_wins() {
        let conn = db();
        run(
            &conn,
            "R",
            "review-pr",
            "completed",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            Some(SNAPSHOT),
        );
        step(
            &conn,
            "R",
            "review-aggregator",
            "completed",
            0,
            Some(r#"{"summary":"old"}"#),
        );
        step(
            &conn,
            "R",
            "review-aggregator",
            "completed",
            1,
            Some(r#"{"summary":"new"}"#),
        );
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.review.unwrap()["summary"], "new");
    }

    #[test]
    fn running_run_has_no_review_and_a_note() {
        let conn = db();
        run(
            &conn,
            "R",
            "review-pr",
            "running",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            Some(SNAPSHOT),
        );
        step(&conn, "R", "review-architecture", "running", 0, None);
        let r = load_review_report(&conn, "R").unwrap();
        assert!(r.review.is_none() && r.posted_review.is_none());
        assert!(
            r.notes.iter().any(|n| n.contains("running")),
            "{:?}",
            r.notes
        );
        let sec = r
            .reviewers
            .iter()
            .find(|x| x.name == "review-security")
            .unwrap();
        assert_eq!(sec.status, "not_started");
    }

    #[test]
    fn missing_snapshot_falls_back_to_step_names() {
        let conn = db();
        run(
            &conn,
            "R",
            "review-pr",
            "completed",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        step(&conn, "R", "review-security", "completed", 0, None);
        step(&conn, "R", "review-aggregator", "completed", 0, Some(AGG));
        step(&conn, "R", "review-reply-check", "completed", 0, None);
        step(&conn, "R", "resolve-pr-base", "completed", 0, None);
        let r = load_review_report(&conn, "R").unwrap();
        assert_eq!(r.reviewers.len(), 1);
        assert_eq!(r.reviewers[0].name, "review-security");
        assert!(r.notes.iter().any(|n| n.contains("step names")));
        // No submit-review row: the posted review is unknown, with a note.
        assert!(r.posted_review.is_none());
        assert!(r.notes.iter().any(|n| n.contains("not recorded")));
    }

    #[test]
    fn resolves_latest_review_through_parent_chain() {
        let conn = db();
        run(
            &conn,
            "T",
            "ticket-to-pr",
            "completed",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        run(
            &conn,
            "I",
            "iterate-pr",
            "completed",
            Some("T"),
            None,
            "2026-01-01T01:00:00Z",
            None,
            None,
        );
        run(
            &conn,
            "R1",
            "review-pr",
            "completed",
            Some("T"),
            None,
            "2026-01-01T02:00:00Z",
            None,
            None,
        );
        run(
            &conn,
            "R2",
            "review-pr",
            "completed",
            Some("I"),
            None,
            "2026-01-01T03:00:00Z",
            None,
            None,
        );
        assert_eq!(resolve_review_run(&conn, "T").unwrap(), "R2");
        assert_eq!(resolve_review_run(&conn, "I").unwrap(), "R2");
        assert_eq!(resolve_review_run(&conn, "R1").unwrap(), "R1");
    }

    #[test]
    fn resolve_errors_without_review_or_run() {
        let conn = db();
        run(
            &conn,
            "T",
            "ticket-to-pr",
            "completed",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        let e = resolve_review_run(&conn, "T").unwrap_err().to_string();
        assert!(e.contains("no review-pr run"), "{e}");
        assert!(matches!(
            resolve_review_run(&conn, "nope"),
            Err(ConductorError::WorkflowRunNotFound { .. })
        ));
        assert!(load_review_report(&conn, "T").is_err());
    }

    #[test]
    fn latest_review_run_for_pr_is_per_repo() {
        let conn = db();
        let inp = r#"{"pr_number":"9"}"#;
        run(
            &conn,
            "A1",
            "review-pr",
            "completed",
            None,
            Some("repoA"),
            "2026-01-01T00:00:00Z",
            Some(inp),
            None,
        );
        run(
            &conn,
            "A2",
            "review-pr",
            "failed",
            None,
            Some("repoA"),
            "2026-01-01T02:00:00Z",
            Some(inp),
            None,
        );
        run(
            &conn,
            "B1",
            "review-pr",
            "completed",
            None,
            Some("repoB"),
            "2026-01-01T03:00:00Z",
            Some(inp),
            None,
        );
        run(
            &conn,
            "A3",
            "review-pr",
            "completed",
            None,
            Some("repoA"),
            "2026-01-01T04:00:00Z",
            Some(r#"{"pr_number":"90"}"#),
            None,
        );
        assert_eq!(
            latest_review_run_for_pr(&conn, "repoA", 9)
                .unwrap()
                .as_deref(),
            Some("A2")
        );
        assert_eq!(
            latest_review_run_for_pr(&conn, "repoB", 9)
                .unwrap()
                .as_deref(),
            Some("B1")
        );
        assert_eq!(latest_review_run_for_pr(&conn, "repoA", 5).unwrap(), None);
    }

    #[test]
    fn unparseable_inputs_add_a_note() {
        let conn = db();
        full_fixture(&conn, "not json");
        let r = load_review_report(&conn, "R").unwrap();
        assert!(r.notes.iter().any(|n| n.contains("could not be parsed")));
    }

    #[test]
    fn find_review_run_validates_selector() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7"}"#);
        assert_eq!(find_review_run(&conn, Some("R"), None, None).unwrap(), "R");
        assert_eq!(
            find_review_run(&conn, None, Some("repo1"), Some(7)).unwrap(),
            "R"
        );
        assert!(find_review_run(&conn, None, None, None).is_err());
        assert!(find_review_run(&conn, Some("R"), Some("repo1"), Some(7)).is_err());
        assert!(find_review_run(&conn, None, None, Some(7)).is_err());
        assert!(find_review_run(&conn, None, Some("repo1"), None).is_err());
        assert!(find_review_run(&conn, None, Some("repo1"), Some(8)).is_err());
    }

    #[test]
    fn find_review_run_by_slug_checks_conflict_before_lookup() {
        let conn = db();
        let config = crate::config::Config::default();
        full_fixture(&conn, r#"{"pr_number":"7"}"#);
        test_helpers::insert_test_repo(&conn, "repo1", "my-repo", "/tmp/my-repo");

        // run id + unknown slug: the conflict wins over repo-not-found.
        let e = find_review_run_by_slug(&conn, &config, Some("R"), Some("nope"), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not both"), "{e}");
        // run id + PR is also a conflict.
        let e = find_review_run_by_slug(&conn, &config, Some("R"), None, Some(7))
            .unwrap_err()
            .to_string();
        assert!(e.contains("not both"), "{e}");
        // unknown slug with a PR: repo-not-found, not the conflict error.
        let e = find_review_run_by_slug(&conn, &config, None, Some("nope"), Some(7))
            .unwrap_err()
            .to_string();
        assert!(!e.contains("not both"), "{e}");
        // valid slug + PR resolves to the run.
        assert_eq!(
            find_review_run_by_slug(&conn, &config, None, Some("my-repo"), Some(7)).unwrap(),
            "R"
        );
        // run id alone.
        assert_eq!(
            find_review_run_by_slug(&conn, &config, Some("R"), None, None).unwrap(),
            "R"
        );
    }

    #[test]
    fn format_includes_findings_and_url() {
        let conn = db();
        full_fixture(
            &conn,
            r#"{"pr_number":"7","scope":"incremental","since":"abc"}"#,
        );
        let text = format_review_report(&load_review_report(&conn, "R").unwrap());
        assert!(text.contains("incremental since abc"), "{text}");
        assert!(text.contains("Approved:    no"), "{text}");
        assert!(text.contains("high a.rs:3 (Security) — bad"), "{text}");
        assert!(text.contains("skipped: review-db"), "{text}");
        assert!(text.contains("pullrequestreview-42"), "{text}");
        assert!(!text.contains("Possibly fixed, not re-raised"), "{text}");
    }

    #[test]
    fn format_lists_unverified_findings_when_present() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"full","since":""}"#);
        let mut r = load_review_report(&conn, "R").unwrap();
        r.review.as_mut().unwrap()["unverified_findings"] = serde_json::json!([{
            "severity": "warning", "file": "b.rs", "line": 9, "reviewer": "Test Coverage",
            "message": "May be fixed in abc1234; not re-raised by Test Coverage. no test"
        }]);
        let text = format_review_report(&r);
        assert!(
            text.contains("Possibly fixed, not re-raised (1):"),
            "{text}"
        );
        assert!(text.contains("b.rs:9 (Test Coverage)"), "{text}");
    }

    #[test]
    fn format_lists_resolved_findings_when_present() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7","scope":"full","since":""}"#);
        let mut r = load_review_report(&conn, "R").unwrap();
        assert!(!format_review_report(&r).contains("Resolved, says the reviewer"));
        r.review.as_mut().unwrap()["resolved_findings"] = serde_json::json!([{
            "severity": "warning", "file": "b.rs", "line": 9, "reviewer": "DRY Abstraction",
            "carried_from": "abcdef01", "reason": "one per enum stays", "message": "two copies"
        }]);
        let text = format_review_report(&r);
        assert!(text.contains("Resolved, says the reviewer (1):"), "{text}");
        assert!(
            text.contains("b.rs:9 (DRY Abstraction) — two copies"),
            "{text}"
        );
    }

    #[test]
    fn commit_is_the_reviewed_sha_else_the_review_head() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7"}"#);
        assert_eq!(load_review_report(&conn, "R").unwrap().commit, None);

        step(
            &conn,
            "R",
            "resolve-scope",
            "completed",
            0,
            Some(r#"{"scope":"full","since":"","review_head":"head111"}"#),
        );
        assert_eq!(
            load_review_report(&conn, "R").unwrap().commit.as_deref(),
            Some("head111")
        );

        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = ?1 WHERE step_name = 'submit-review'",
            [r#"{"event":"APPROVE","overall_approved":true,"reviewed_sha":"sha222"}"#],
        )
        .unwrap();
        assert_eq!(
            load_review_report(&conn, "R").unwrap().commit.as_deref(),
            Some("sha222")
        );

        // An empty reviewed_sha falls back to the review head.
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = ?1 WHERE step_name = 'submit-review'",
            [r#"{"event":"APPROVE","reviewed_sha":""}"#],
        )
        .unwrap();
        assert_eq!(
            load_review_report(&conn, "R").unwrap().commit.as_deref(),
            Some("head111")
        );
    }

    #[test]
    fn blocking_finding_maps_text_and_line() {
        let f = |v: Value| BlockingFinding::from_value(&v);
        assert_eq!(
            f(
                serde_json::json!({"file":"a.rs","line":3,"reviewer":"Security","message":"bad","title":"t"})
            ),
            BlockingFinding {
                file: "a.rs".into(),
                line: Some(3),
                reviewer: "Security".into(),
                text: "bad".into(),
            }
        );
        let b = f(
            serde_json::json!({"file":"b.rs","line":0,"reviewer":"DB","message":"","title":"the title"}),
        );
        assert_eq!((b.line, b.text.as_str()), (None, "the title"));
        assert_eq!(f(serde_json::json!({"line":"12"})).line, Some(12));
        assert_eq!(f(serde_json::json!({"line":"n/a"})).line, None);
        let empty = f(serde_json::json!({}));
        assert_eq!(
            (empty.file.as_str(), empty.line, empty.reviewer.as_str()),
            ("", None, "")
        );
    }

    #[test]
    fn review_for_wait_reports_the_finished_newest_review() {
        let conn = db();
        full_fixture(&conn, r#"{"pr_number":"7"}"#);
        let r = review_for_wait(&conn, "R").unwrap().unwrap();
        assert_eq!(r.run_id, "R");
        assert_eq!(r.pr_number, Some(7));
        assert_eq!(r.event.as_deref(), Some("REQUEST_CHANGES"));
        assert_eq!(r.approved, Some(false));
        assert_eq!(r.blocking.len(), 1);
        assert_eq!(r.blocking[0].text, "bad");

        conn.execute(
            "UPDATE workflow_runs SET status = 'running' WHERE id = 'R'",
            [],
        )
        .unwrap();
        assert_eq!(review_for_wait(&conn, "R").unwrap(), None);

        run(
            &conn,
            "T",
            "ticket-to-pr",
            "completed",
            None,
            None,
            "2026-01-01T00:00:00Z",
            None,
            None,
        );
        assert_eq!(review_for_wait(&conn, "T").unwrap(), None);
        assert!(review_for_wait(&conn, "nope").is_err());
    }
}

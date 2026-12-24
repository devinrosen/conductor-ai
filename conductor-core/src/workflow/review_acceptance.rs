//! A person's approval of `iterate-pr`'s review stop, read as an acceptance of the findings
//! the gate showed (#3853).
//!
//! Two gates count as a review stop, here and in the reasons: `human_approval`, where
//! `review-stop` stopped the loop, and `human_review`, where a re-review after a triage
//! pushback still blocked and `pushback-disputed` recorded it (#3865).
//!
//! A third one counts only in [`acceptance_for_pr`]: `prepare-merge`'s merge gate, also named
//! `human_review`, when `merge-gate` asked about removed or flipped tests (#4301).
//!
//! The proof is the gate's own step row, which only conductor writes. Reviews, PR comments and
//! agent output are text anyone or any agent can write, so nothing here reads them. The queue
//! runner and `check-pr-ready.sh` (through `conductor pipeline review-acceptance`) both ask
//! this module, so they can't disagree.
//!
//! An approval counts when all of this holds:
//!
//! - the row is one of those gates of a run of its own workflow that isn't a dry run,
//!   `completed` with `gate_approved_at` set, and a person answered it (not a gate resolver). A
//!   rejection with `on_reject = continue` is `completed` too, but has no `gate_approved_at`;
//! - the nearest row of the gate's own recording step before it, by position, is the script
//!   step that led to the gate, and it recorded the PR and the reviewed commit. The rows'
//!   `iteration` values don't match each other, so they can't be used to pair them;
//! - the review was complete.
//!
//! The newest gate of any of these kinds decides: a later rejected or unanswered gate cancels an
//! earlier approval. What it covers is the commit and the findings that step recorded, nothing newer.

use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::RUN_TREE_CTE;
use crate::error::Result;
use crate::usage::parse_time;
use runkon_flow::executors::gate::GATE_RESOLVER_ACTOR_PREFIX;

const ITERATE_WORKFLOW: &str = "iterate-pr";
const PREPARE_WORKFLOW: &str = "prepare-merge";
const REVIEW_WORKFLOW: &str = "review-pr";

/// A gate whose approval accepts findings, and the script step that recorded what it showed.
/// One iteration can have both gates, at the same commit, so a gate is only ever read with its
/// own step.
struct StopKind {
    /// The workflow whose runs have the gate. Two workflows have a `human_review`, so a gate is
    /// told apart by workflow and name.
    workflow: &'static str,
    /// The gate's step name, which is also its type.
    gate: &'static str,
    step: &'static str,
    /// The marker the step emits when it leads to the gate.
    marker: &'static str,
    /// The script step after the gate that posts the acceptance on the PR.
    record_step: &'static str,
}

static STOP_KINDS: [StopKind; 3] = [
    StopKind {
        workflow: ITERATE_WORKFLOW,
        gate: "human_approval",
        step: "review-stop",
        marker: "stop_for_review",
        record_step: "record-review-acceptance",
    },
    StopKind {
        workflow: ITERATE_WORKFLOW,
        gate: "human_review",
        step: "pushback-disputed",
        marker: "needs_human",
        record_step: "record-pushback-acceptance",
    },
    // A merge gate that asked about no findings records an empty `review_stop_pr`, so
    // `acceptance_for_pr` passes over it.
    StopKind {
        workflow: PREPARE_WORKFLOW,
        gate: "human_review",
        step: "merge-gate",
        marker: "ask_person",
        record_step: "record-approval",
    },
];

/// The marker a gate's record step emits once the acceptance is posted.
const RECORD_MARKER: &str = "acceptance_recorded";
const SCRIPT_ROLE: &str = "script";

/// A blocking finding the gate showed, as the script before it recorded it (`finding_key` in
/// `lib-findings.sh`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedFinding {
    pub reviewer: String,
    pub file: String,
    pub line: i64,
    pub severity: String,
    pub message: String,
}

/// A person's acceptance of one review's blocking findings at one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewAcceptance {
    /// The run that asked: `iterate-pr`'s, or `prepare-merge`'s for its merge gate.
    pub run_id: String,
    pub gate_step_id: String,
    pub pr_number: u64,
    /// The reviewed commit, the full SHA.
    pub head_sha: String,
    /// The accepted review (or review comment); empty when its ID wasn't found.
    pub review_id: String,
    /// Who or what answered the gate, as conductor recorded it (`devin`, `mcp`, `tui-user`).
    pub accepted_by: String,
    pub accepted_at: String,
    pub note: Option<String>,
    pub findings: Vec<AcceptedFinding>,
    /// Whether the acceptance was posted on the PR. Nothing may act on one that wasn't.
    pub recorded: bool,
}

/// What a lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptanceLookup {
    Accepted(Box<ReviewAcceptance>),
    NotAccepted {
        /// One line, for a refusal or a parked item.
        reason: String,
        /// A gate was approved, but the approval can't count.
        approved: bool,
    },
}

impl AcceptanceLookup {
    fn no(reason: impl Into<String>) -> Self {
        Self::NotAccepted {
            reason: reason.into(),
            approved: false,
        }
    }

    fn void(reason: impl Into<String>) -> Self {
        Self::NotAccepted {
            reason: reason.into(),
            approved: true,
        }
    }
}

const NO_GATE: &str = "no review stop was approved";

/// A gate row of a run of its kind's workflow.
struct GateRow {
    kind: &'static StopKind,
    id: String,
    run_id: String,
    position: i64,
    status: String,
    started_at: Option<String>,
    approved_by: Option<String>,
    approved_at: Option<String>,
    feedback: Option<String>,
}

/// The recording step's row a gate belongs to.
struct StopRow {
    role: String,
    status: String,
    markers: Option<String>,
    output: Option<String>,
}

/// The fields `review-stop.sh`, `pushback-disputed.sh` and `merge-gate.sh` record
/// (`review_record` in `lib-findings.sh`).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StopOutput {
    review_stop_pr: String,
    review_stop_head: String,
    review_stop_review_id: String,
    review_stop_incomplete: String,
    review_stop_findings: Vec<AcceptedFinding>,
}

/// The newest review stop of one `iterate-pr` run.
pub fn acceptance_in_run(conn: &Connection, run_id: &str) -> Result<AcceptanceLookup> {
    let gates = gates(
        conn,
        "",
        &[ITERATE_WORKFLOW],
        "r.id = :id",
        named_params! { ":id": run_id },
    )?;
    match gates.first() {
        Some(gate) => judge(conn, gate),
        None => Ok(AcceptanceLookup::no(NO_GATE)),
    }
}

/// The newest review stop in `repo_id`, or merge gate that asked about findings, that was about
/// this PR at this commit.
pub fn acceptance_for_pr(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
    head_sha: &str,
) -> Result<AcceptanceLookup> {
    let gates = gates(
        conn,
        "",
        &[ITERATE_WORKFLOW, PREPARE_WORKFLOW],
        "COALESCE(r.repo_id, (SELECT w.repo_id FROM worktrees w WHERE w.id = r.worktree_id)) = :id",
        named_params! { ":id": repo_id },
    )?;
    for gate in &gates {
        let Some(stop) = stop_before(conn, gate)? else {
            continue;
        };
        let out = stop_output(gate.kind, &stop).unwrap_or_default();
        if out.review_stop_pr == pr_number.to_string()
            && out.review_stop_head.eq_ignore_ascii_case(head_sha)
        {
            return judge(conn, gate);
        }
    }
    Ok(AcceptanceLookup::no(format!(
        "{NO_GATE} for PR #{pr_number} at this commit"
    )))
}

/// The newest review stop in a run tree, such as a `ticket-to-pr` run's. Void when a
/// `review-pr` run started after the gate opened: that review decides then.
pub fn acceptance_in_tree(conn: &Connection, root_run_id: &str) -> Result<AcceptanceLookup> {
    let gates = gates(
        conn,
        RUN_TREE_CTE,
        &[ITERATE_WORKFLOW],
        "r.id IN (SELECT id FROM tree)",
        named_params! { ":root": root_run_id },
    )?;
    let Some(gate) = gates.first() else {
        return Ok(AcceptanceLookup::no(NO_GATE));
    };
    let verdict = judge(conn, gate)?;
    if matches!(verdict, AcceptanceLookup::Accepted(_))
        && reviewed_after(conn, root_run_id, gate.started_at.as_deref())?
    {
        return Ok(AcceptanceLookup::void(
            "a newer review followed the approved review stop",
        ));
    }
    Ok(verdict)
}

/// `names` as a list of SQL string literals. Only for this module's own constants.
fn quoted<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The gates of [`STOP_KINDS`] in runs of `workflows` that `filter` selects, newest first. `cte`
/// goes before the query.
fn gates(
    conn: &Connection,
    cte: &str,
    workflows: &[&str],
    filter: &str,
    params: &[(&str, &dyn rusqlite::ToSql)],
) -> Result<Vec<GateRow>> {
    let names = quoted(STOP_KINDS.iter().map(|k| k.gate));
    let workflows = quoted(workflows.iter().copied());
    let mut stmt = conn.prepare(&format!(
        "{cte}
         SELECT s.id, s.workflow_run_id, s.position, s.status, s.started_at, s.gate_approved_by, \
                s.gate_approved_at, s.gate_feedback, s.step_name, r.workflow_name \
         FROM workflow_run_steps s JOIN workflow_runs r ON r.id = s.workflow_run_id \
         WHERE r.workflow_name IN ({workflows}) AND r.dry_run = 0 \
           AND s.step_name IN ({names}) AND s.gate_type = s.step_name AND s.role = 'gate' \
           AND {filter} \
         ORDER BY datetime(s.started_at) DESC, s.position DESC, s.id DESC"
    ))?;
    let rows = stmt.query_map(params, |r| {
        let name: String = r.get(8)?;
        let workflow: String = r.get(9)?;
        let Some(kind) = STOP_KINDS
            .iter()
            .find(|k| k.workflow == workflow && k.gate == name)
        else {
            return Ok(None);
        };
        Ok(Some(GateRow {
            kind,
            id: r.get(0)?,
            run_id: r.get(1)?,
            position: r.get(2)?,
            status: r.get(3)?,
            started_at: r.get(4)?,
            approved_by: r.get(5)?,
            approved_at: r.get(6)?,
            feedback: r.get(7)?,
        }))
    })?;
    Ok(rows
        .filter_map(rusqlite::Result::transpose)
        .collect::<rusqlite::Result<_>>()?)
}

/// The nearest row of the gate's recording step before it, whatever wrote it: [`judge`] refuses
/// one that isn't the script step, rather than look past it.
fn stop_before(conn: &Connection, gate: &GateRow) -> Result<Option<StopRow>> {
    Ok(conn
        .query_row(
            "SELECT role, status, markers_out, structured_output FROM workflow_run_steps \
             WHERE workflow_run_id = :run AND step_name = :step AND position < :pos \
             ORDER BY position DESC, datetime(started_at) DESC, id DESC LIMIT 1",
            named_params! { ":run": gate.run_id, ":step": gate.kind.step, ":pos": gate.position },
            |r| {
                Ok(StopRow {
                    role: r.get(0)?,
                    status: r.get(1)?,
                    markers: r.get(2)?,
                    output: r.get(3)?,
                })
            },
        )
        .optional()?)
}

fn has_marker(markers: Option<&str>, marker: &str) -> bool {
    markers
        .and_then(|m| serde_json::from_str::<Vec<String>>(m).ok())
        .is_some_and(|m| m.iter().any(|x| x == marker))
}

/// What the stop recorded, when the row is the script step that led to the gate.
fn stop_output(kind: &StopKind, stop: &StopRow) -> Option<StopOutput> {
    if stop.role != SCRIPT_ROLE
        || stop.status != "completed"
        || !has_marker(stop.markers.as_deref(), kind.marker)
    {
        return None;
    }
    serde_json::from_str(stop.output.as_deref()?).ok()
}

/// Whether `gate` is an acceptance, and of what.
fn judge(conn: &Connection, gate: &GateRow) -> Result<AcceptanceLookup> {
    let Some(approved_at) = gate.approved_at.as_deref() else {
        return Ok(AcceptanceLookup::no(if gate.status == "waiting" {
            "the review stop has not been answered"
        } else {
            "the review stop was not approved"
        }));
    };
    if gate.status != "completed" {
        return Ok(AcceptanceLookup::void(
            "the approved review stop was superseded",
        ));
    }
    let person = gate
        .approved_by
        .as_deref()
        .map(str::trim)
        .filter(|by| !by.is_empty() && !by.starts_with(GATE_RESOLVER_ACTOR_PREFIX));
    let Some(accepted_by) = person else {
        return Ok(AcceptanceLookup::void(
            "the review stop was not approved by a person",
        ));
    };
    let stop = stop_before(conn, gate)?;
    let Some(out) = stop.and_then(|stop| stop_output(gate.kind, &stop)) else {
        return Ok(AcceptanceLookup::void(
            "the run has no record of what the approved review stop showed",
        ));
    };
    match out.review_stop_incomplete.as_str() {
        "false" => {}
        "true" => {
            return Ok(AcceptanceLookup::void(
                "the approved review stop was about an incomplete review",
            ))
        }
        _ => {
            return Ok(AcceptanceLookup::void(
                "the approved review stop doesn't say whether its review was complete",
            ))
        }
    }
    let pr_number = out.review_stop_pr.parse::<u64>().ok();
    let (Some(pr_number), false) = (pr_number, out.review_stop_head.is_empty()) else {
        return Ok(AcceptanceLookup::void(
            "the approved review stop doesn't name its PR and commit",
        ));
    };
    if out.review_stop_findings.is_empty() {
        return Ok(AcceptanceLookup::void(
            "the approved review stop recorded no findings",
        ));
    }
    Ok(AcceptanceLookup::Accepted(Box::new(ReviewAcceptance {
        run_id: gate.run_id.clone(),
        gate_step_id: gate.id.clone(),
        pr_number,
        head_sha: out.review_stop_head,
        review_id: out.review_stop_review_id,
        accepted_by: accepted_by.to_string(),
        accepted_at: approved_at.to_string(),
        note: gate.feedback.clone().filter(|note| !note.trim().is_empty()),
        findings: out.review_stop_findings,
        recorded: recorded(conn, gate)?,
    })))
}

/// `+status`: the unary `+` keeps SQLite off the status index, which would read every completed
/// step in the database (#4339).
const RECORDED_SQL: &str = "SELECT markers_out FROM workflow_run_steps \
     WHERE workflow_run_id = :run AND step_name = :step AND position > :pos \
       AND role = :role AND +status = 'completed' \
       AND datetime(started_at) >= datetime(:since)";

/// Did the run post this acceptance on the PR?
fn recorded(conn: &Connection, gate: &GateRow) -> Result<bool> {
    let mut stmt = conn.prepare(RECORDED_SQL)?;
    let rows = stmt.query_map(
        named_params! {
            ":run": gate.run_id,
            ":step": gate.kind.record_step,
            ":pos": gate.position,
            ":role": SCRIPT_ROLE,
            ":since": gate.approved_at,
        },
        |r| r.get::<_, Option<String>>(0),
    )?;
    for markers in rows {
        if has_marker(markers?.as_deref(), RECORD_MARKER) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Did a `review-pr` run of the tree start after `since`? A time that can't be read counts as
/// yes, so a review is never overlooked.
fn reviewed_after(conn: &Connection, root_run_id: &str, since: Option<&str>) -> Result<bool> {
    let Some(since) = since.and_then(parse_time) else {
        return Ok(true);
    };
    // `+workflow_name`: look the runs up by id, not by the workflow's name (#4339).
    let mut stmt = conn.prepare(&format!(
        "{RUN_TREE_CTE}
         SELECT started_at FROM workflow_runs \
         WHERE +workflow_name = :wf AND id IN (SELECT id FROM tree)"
    ))?;
    let rows = stmt.query_map(
        named_params! { ":root": root_run_id, ":wf": REVIEW_WORKFLOW },
        |r| r.get::<_, String>(0),
    )?;
    for started in rows {
        if parse_time(&started?).is_none_or(|t| t > since) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{
        insert_test_acceptance_record, insert_test_approval_gate, insert_test_merge_gate_stop,
        insert_test_merge_record, insert_test_pushback_gate, insert_test_pushback_record,
        insert_test_pushback_stop, insert_test_repo, insert_test_review_stop,
        insert_test_step_output, insert_test_wf_run, insert_test_worktree, setup_db,
        test_review_stop_output,
    };

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn stop_json(head: &str, incomplete: &str) -> String {
        test_review_stop_output(7, head, incomplete)
    }

    /// An `iterate-pr` run `id` of repo `r1`.
    fn iterate_run(conn: &Connection, id: &str) {
        repo_run(conn, id, "iterate-pr");
    }

    fn repo_run(conn: &Connection, id: &str, workflow: &str) {
        insert_test_wf_run(conn, id, workflow, "completed", None);
        conn.execute(
            "UPDATE workflow_runs SET repo_id = 'r1' WHERE id = ?1",
            [id],
        )
        .unwrap();
    }

    /// The row ID and start time of `run`'s step at `position`, a minute each.
    fn at(run: &str, position: i64) -> (String, String) {
        (
            format!("{run}-{position}"),
            format!("2026-01-01T00:{position:02}:00Z"),
        )
    }

    fn stop(conn: &Connection, run: &str, position: i64, head: &str, incomplete: &str) {
        let (id, started) = at(run, position);
        let output = stop_json(head, incomplete);
        insert_test_review_stop(conn, &id, run, position, &started, &output);
    }

    /// A gate row; `approved` sets `gate_approved_at`, as only an approval does.
    fn gate(
        conn: &Connection,
        run: &str,
        position: i64,
        status: &str,
        by: Option<&str>,
        approved: bool,
        note: Option<&str>,
    ) {
        let (id, started) = at(run, position);
        let approved_at = approved.then(|| format!("2026-01-01T00:{position:02}:30Z"));
        insert_test_approval_gate(
            conn,
            &id,
            run,
            position,
            &started,
            status,
            by,
            approved_at.as_deref(),
            note,
        );
    }

    /// The `pushback-disputed` step before the pushback gate (#3865).
    fn pushback(conn: &Connection, run: &str, position: i64, head: &str, incomplete: &str) {
        let (id, started) = at(run, position);
        let output = stop_json(head, incomplete);
        insert_test_pushback_stop(conn, &id, run, position, &started, &output);
    }

    /// A pushback gate row, as [`gate`].
    fn pushback_gate(
        conn: &Connection,
        run: &str,
        position: i64,
        status: &str,
        by: Option<&str>,
        approved: bool,
    ) {
        let (id, started) = at(run, position);
        let approved_at = approved.then(|| format!("2026-01-01T00:{position:02}:30Z"));
        insert_test_pushback_gate(
            conn,
            &id,
            run,
            position,
            &started,
            status,
            by,
            approved_at.as_deref(),
            Some("ok"),
        );
    }

    fn record(conn: &Connection, run: &str, position: i64) {
        let (id, started) = at(run, position);
        insert_test_acceptance_record(conn, &id, run, position, &started);
    }

    fn pushback_record(conn: &Connection, run: &str, position: i64) {
        let (id, started) = at(run, position);
        insert_test_pushback_record(conn, &id, run, position, &started);
    }

    /// Run `i1`, stopped on PR #7 at [`HEAD`], approved by `devin` with a note and recorded.
    fn accepted() -> Connection {
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, HEAD, "false");
        gate(&conn, "i1", 5, "completed", Some("devin"), true, Some("ok"));
        record(&conn, "i1", 6);
        conn
    }

    /// As [`accepted`], at the pushback gate.
    fn pushback_accepted() -> Connection {
        let conn = setup_db();
        iterate_run(&conn, "i1");
        pushback(&conn, "i1", 4, HEAD, "false");
        pushback_gate(&conn, "i1", 5, "completed", Some("devin"), true);
        pushback_record(&conn, "i1", 6);
        conn
    }

    /// The `merge-gate` step of run `run`, with `output`.
    fn merge_stop(conn: &Connection, run: &str, position: i64, output: &str) {
        let (id, started) = at(run, position);
        insert_test_merge_gate_stop(conn, &id, run, position, &started, output);
    }

    fn merge_record(conn: &Connection, run: &str, position: i64) {
        let (id, started) = at(run, position);
        insert_test_merge_record(conn, &id, run, position, &started);
    }

    /// The `prepare-merge` run `p1`, whose merge gate asked about the finding of PR #7 at
    /// [`HEAD`] and was approved and recorded.
    fn merge_accepted() -> Connection {
        let conn = setup_db();
        repo_run(&conn, "p1", "prepare-merge");
        merge_stop(&conn, "p1", 14, &stop_json(HEAD, "false"));
        pushback_gate(&conn, "p1", 15, "completed", Some("devin"), true);
        merge_record(&conn, "p1", 16);
        conn
    }

    /// What merge-gate records when it asked about no findings.
    const NO_FINDINGS: &str = r#"{"markers":["ask_person"],"review_stop_pr":"","review_stop_head":"","review_stop_review_id":"","review_stop_incomplete":"","review_stop_findings":[]}"#;

    fn for_pr(conn: &Connection) -> AcceptanceLookup {
        acceptance_for_pr(conn, "r1", 7, HEAD).unwrap()
    }

    #[track_caller]
    fn is_accepted(lookup: AcceptanceLookup) -> ReviewAcceptance {
        match lookup {
            AcceptanceLookup::Accepted(a) => *a,
            other => panic!("not accepted: {other:?}"),
        }
    }

    /// The reason, after checking whether the lookup says a gate was approved.
    #[track_caller]
    fn is_refused(lookup: AcceptanceLookup, approved_gate: bool) -> String {
        match lookup {
            AcceptanceLookup::NotAccepted { reason, approved } => {
                assert_eq!(approved, approved_gate, "{reason}");
                reason
            }
            other => panic!("accepted: {other:?}"),
        }
    }

    #[test]
    fn an_approved_stop_accepts_what_it_showed() {
        let conn = accepted();
        let a = is_accepted(acceptance_in_run(&conn, "i1").unwrap());
        assert_eq!(a.run_id, "i1");
        assert_eq!(a.gate_step_id, "i1-5");
        assert_eq!((a.pr_number, a.head_sha.as_str()), (7, HEAD));
        assert_eq!(a.review_id, "55");
        assert_eq!(a.accepted_by, "devin");
        assert_eq!(a.note.as_deref(), Some("ok"));
        assert_eq!(a.findings.len(), 1);
        assert_eq!(a.findings[0].file, "src/a.rs");
        assert!(a.recorded);
        assert_eq!(is_accepted(for_pr(&conn)), a);
        assert_eq!(is_accepted(acceptance_in_tree(&conn, "i1").unwrap()), a);
    }

    #[test]
    fn it_is_recorded_only_by_the_script_step_after_the_gate() {
        let conn = accepted();
        let recorded = || is_accepted(for_pr(&conn)).recorded;
        let set = |sql: &str| conn.execute(sql, []).unwrap();
        set("UPDATE workflow_run_steps SET status = 'failed' WHERE id = 'i1-6'");
        assert!(!recorded());
        set("UPDATE workflow_run_steps SET status = 'completed', role = 'actor' WHERE id = 'i1-6'");
        assert!(!recorded());
        set("UPDATE workflow_run_steps SET role = 'script', markers_out = '[]' WHERE id = 'i1-6'");
        assert!(!recorded());
        set("DELETE FROM workflow_run_steps WHERE id = 'i1-6'");
        assert!(!recorded());
        record(&conn, "i1", 3);
        assert!(!recorded(), "a step before the gate");
    }

    #[test]
    fn a_rejection_is_not_an_acceptance() {
        for note in [None, Some("no, fix it")] {
            let conn = setup_db();
            iterate_run(&conn, "i1");
            stop(&conn, "i1", 4, HEAD, "false");
            // on_reject = continue completes the row.
            gate(&conn, "i1", 5, "completed", Some("devin"), false, note);
            is_refused(for_pr(&conn), false);
            is_refused(acceptance_in_run(&conn, "i1").unwrap(), false);
        }
    }

    #[test]
    fn only_a_persons_approval_counts() {
        for by in [
            Some("gate_resolver:human_approval"),
            Some("  "),
            Some(""),
            None,
        ] {
            let conn = setup_db();
            iterate_run(&conn, "i1");
            stop(&conn, "i1", 4, HEAD, "false");
            gate(&conn, "i1", 5, "completed", by, true, None);
            assert!(is_refused(for_pr(&conn), true).contains("by a person"));
        }
    }

    #[test]
    fn a_waiting_or_superseded_gate_is_not_an_acceptance() {
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, HEAD, "false");
        gate(&conn, "i1", 5, "waiting", None, false, None);
        assert!(is_refused(for_pr(&conn), false).contains("not been answered"));

        // A resume from an earlier step marks the old rows skipped.
        let conn = accepted();
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'skipped' WHERE id = 'i1-5'",
            [],
        )
        .unwrap();
        assert!(is_refused(for_pr(&conn), true).contains("superseded"));
    }

    #[test]
    fn a_dry_run_or_another_workflow_never_counts() {
        for change in ["dry_run = 1", "workflow_name = 'my-iterate'"] {
            let conn = accepted();
            conn.execute(&format!("UPDATE workflow_runs SET {change}"), [])
                .unwrap();
            is_refused(for_pr(&conn), false);
            is_refused(acceptance_in_run(&conn, "i1").unwrap(), false);
            is_refused(acceptance_in_tree(&conn, "i1").unwrap(), false);
        }
    }

    #[test]
    fn an_incomplete_or_unknown_review_is_not_covered() {
        for (incomplete, says) in [("true", "incomplete"), ("", "doesn't say")] {
            let conn = setup_db();
            iterate_run(&conn, "i1");
            stop(&conn, "i1", 4, HEAD, incomplete);
            gate(&conn, "i1", 5, "completed", Some("devin"), true, None);
            assert!(is_refused(for_pr(&conn), true).contains(says));
        }
    }

    #[test]
    fn it_covers_only_its_own_pr_commit_and_repo() {
        let conn = accepted();
        insert_test_repo(&conn, "r2", "other", "/tmp/other");
        is_refused(acceptance_for_pr(&conn, "r1", 8, HEAD).unwrap(), false);
        is_refused(
            acceptance_for_pr(&conn, "r1", 7, OTHER_HEAD).unwrap(),
            false,
        );
        is_refused(acceptance_for_pr(&conn, "r2", 7, HEAD).unwrap(), false);
    }

    #[test]
    fn a_run_with_only_a_worktree_belongs_to_the_worktrees_repo() {
        let conn = accepted();
        insert_test_repo(&conn, "r2", "other", "/tmp/other");
        insert_test_worktree(&conn, "wt1", "r1", "feat-x", "/tmp/wt1");
        conn.execute(
            "UPDATE workflow_runs SET repo_id = NULL, worktree_id = 'wt1' WHERE id = 'i1'",
            [],
        )
        .unwrap();
        is_accepted(for_pr(&conn));
        is_refused(acceptance_for_pr(&conn, "r2", 7, HEAD).unwrap(), false);
    }

    #[test]
    fn a_later_answer_at_the_same_commit_decides() {
        let conn = accepted();
        // Another run asked again about the same commit, and the person rejected it.
        iterate_run(&conn, "i2");
        stop(&conn, "i2", 10, HEAD, "false");
        gate(&conn, "i2", 11, "completed", Some("mcp"), false, None);
        is_refused(for_pr(&conn), false);
        // The first run's own answer is unchanged.
        is_accepted(acceptance_in_run(&conn, "i1").unwrap());
        // A later stop at another commit doesn't touch this one.
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 'i2-10'",
            [stop_json(OTHER_HEAD, "false")],
        )
        .unwrap();
        is_accepted(for_pr(&conn));
    }

    #[test]
    fn the_stop_is_matched_by_position_not_iteration() {
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, OTHER_HEAD, "false");
        gate(&conn, "i1", 5, "completed", Some("mcp"), false, None);
        stop(&conn, "i1", 14, HEAD, "false");
        gate(&conn, "i1", 15, "completed", Some("mcp"), true, None);
        conn.execute(
            "UPDATE workflow_run_steps SET iteration = 1 WHERE id = 'i1-14'",
            [],
        )
        .unwrap();
        assert_eq!(is_accepted(for_pr(&conn)).gate_step_id, "i1-15");
        is_refused(
            acceptance_for_pr(&conn, "r1", 7, OTHER_HEAD).unwrap(),
            false,
        );
    }

    #[test]
    fn a_newer_review_in_the_tree_voids_it() {
        let conn = accepted();
        insert_test_wf_run(&conn, "root", "ticket-to-pr", "completed", None);
        insert_test_wf_run(&conn, "rev", "review-pr", "completed", None);
        conn.execute_batch(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'root' WHERE id = 'i1';
             UPDATE workflow_runs SET parent_workflow_run_id = 'i1' WHERE id = 'rev';",
        )
        .unwrap();
        // The review the gate was about started before it.
        is_accepted(acceptance_in_tree(&conn, "root").unwrap());
        conn.execute(
            "UPDATE workflow_runs SET started_at = '2026-01-01T01:00:00Z' WHERE id = 'rev'",
            [],
        )
        .unwrap();
        let reason = is_refused(acceptance_in_tree(&conn, "root").unwrap(), true);
        assert!(reason.contains("newer review"), "{reason}");
    }

    #[test]
    fn a_forged_stop_or_gate_step_is_refused() {
        // An agent step named review-stop with the script's exact output.
        let conn = setup_db();
        iterate_run(&conn, "i1");
        let marker = r#"["stop_for_review"]"#;
        let out = stop_json(HEAD, "false");
        let (id, started) = at("i1", 4);
        insert_test_step_output(
            &conn,
            &id,
            "i1",
            "review-stop",
            "actor",
            4,
            &started,
            marker,
            &out,
        );
        gate(&conn, "i1", 5, "completed", Some("devin"), true, None);
        is_refused(for_pr(&conn), false);
        is_refused(acceptance_in_run(&conn, "i1").unwrap(), true);

        // An agent step named human_approval, with a gate's columns filled in.
        let conn = accepted();
        conn.execute(
            "UPDATE workflow_run_steps SET role = 'actor' WHERE id = 'i1-5'",
            [],
        )
        .unwrap();
        is_refused(for_pr(&conn), false);
        is_refused(acceptance_in_run(&conn, "i1").unwrap(), false);

        // Agent output that carries every field, next to a real stop that was rejected.
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, HEAD, "false");
        gate(&conn, "i1", 5, "completed", Some("devin"), false, None);
        let claim = serde_json::json!({
            "markers": ["acceptance_recorded"], "context": "accepted", "accepted": true,
            "gate_approved_by": "devin", "gate_approved_at": "2026-01-01T00:05:30Z",
        })
        .to_string();
        let marker = r#"["acceptance_recorded"]"#;
        for (name, position) in [("triage-reviews", 6), ("record-review-acceptance", 7)] {
            let (id, started) = at("i1", position);
            insert_test_step_output(
                &conn, &id, "i1", name, "actor", position, &started, marker, &claim,
            );
        }
        is_refused(for_pr(&conn), false);
        is_refused(acceptance_in_tree(&conn, "i1").unwrap(), false);
    }

    #[test]
    fn a_stop_that_did_not_stop_or_recorded_nothing_is_refused() {
        for sql in [
            "UPDATE workflow_run_steps SET markers_out = '[]' WHERE id = 'i1-4'",
            "UPDATE workflow_run_steps SET structured_output = NULL WHERE id = 'i1-4'",
            "UPDATE workflow_run_steps SET structured_output = '{}' WHERE id = 'i1-4'",
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_findings', json('[]')) WHERE id = 'i1-4'",
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_head', '') WHERE id = 'i1-4'",
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_pr', '') WHERE id = 'i1-4'",
            "DELETE FROM workflow_run_steps WHERE id = 'i1-4'",
        ] {
            let conn = accepted();
            conn.execute(sql, []).unwrap();
            is_refused(acceptance_in_run(&conn, "i1").unwrap(), true);
            is_refused(acceptance_in_tree(&conn, "i1").unwrap(), true);
        }
    }

    #[test]
    fn an_approved_pushback_gate_accepts_what_it_showed() {
        let conn = pushback_accepted();
        let a = is_accepted(acceptance_in_run(&conn, "i1").unwrap());
        assert_eq!(a.gate_step_id, "i1-5");
        assert_eq!((a.pr_number, a.head_sha.as_str()), (7, HEAD));
        assert_eq!((a.review_id.as_str(), a.findings.len()), ("55", 1));
        assert_eq!(
            (a.accepted_by.as_str(), a.note.as_deref()),
            ("devin", Some("ok"))
        );
        assert!(a.recorded);
        assert_eq!(is_accepted(for_pr(&conn)), a);
        assert_eq!(is_accepted(acceptance_in_tree(&conn, "i1").unwrap()), a);

        // Nothing but that PR at that commit.
        is_refused(acceptance_for_pr(&conn, "r1", 8, HEAD).unwrap(), false);
        is_refused(
            acceptance_for_pr(&conn, "r1", 7, OTHER_HEAD).unwrap(),
            false,
        );
    }

    #[test]
    fn each_gate_is_recorded_only_by_its_own_record_step() {
        let conn = accepted();
        conn.execute("DELETE FROM workflow_run_steps WHERE id = 'i1-6'", [])
            .unwrap();
        pushback_record(&conn, "i1", 6);
        assert!(!is_accepted(for_pr(&conn)).recorded);

        let conn = pushback_accepted();
        conn.execute("DELETE FROM workflow_run_steps WHERE id = 'i1-6'", [])
            .unwrap();
        record(&conn, "i1", 6);
        assert!(!is_accepted(for_pr(&conn)).recorded);
    }

    #[test]
    fn a_pushback_gate_without_a_persons_approval_is_refused() {
        // (status, answered by, approved, what the reason says). Without on_reject a rejection
        // fails the row.
        for (status, by, approved, says) in [
            ("failed", Some("devin"), false, "was not approved"),
            ("waiting", None, false, "not been answered"),
            ("skipped", Some("devin"), true, "superseded"),
            (
                "completed",
                Some("gate_resolver:human_review"),
                true,
                "by a person",
            ),
            ("completed", None, true, "by a person"),
        ] {
            let conn = setup_db();
            iterate_run(&conn, "i1");
            pushback(&conn, "i1", 4, HEAD, "false");
            pushback_gate(&conn, "i1", 5, status, by, approved);
            let reason = is_refused(for_pr(&conn), approved);
            assert!(reason.contains(says), "{status}: {reason}");
            is_refused(acceptance_in_run(&conn, "i1").unwrap(), approved);
            is_refused(acceptance_in_tree(&conn, "i1").unwrap(), approved);
        }
    }

    #[test]
    fn a_pushback_gate_whose_record_is_not_whole_is_refused() {
        let set = |field: &str, value: &str| {
            format!(
                "UPDATE workflow_run_steps SET structured_output = \
                 json_set(structured_output, '$.{field}', json('{value}')) WHERE id = 'i1-4'"
            )
        };
        for (sql, says) in [
            (set("review_stop_incomplete", "\"true\""), "incomplete"),
            (set("review_stop_incomplete", "\"\""), "doesn't say"),
            (set("review_stop_pr", "\"\""), "PR and commit"),
            (set("review_stop_head", "\"\""), "PR and commit"),
            (set("review_stop_findings", "[]"), "no findings"),
            (
                // What the script emitted before #3865.
                "UPDATE workflow_run_steps SET structured_output = \
                 '{\"markers\":[\"needs_human\"],\"context\":\"c\"}' WHERE id = 'i1-4'"
                    .to_string(),
                "doesn't say",
            ),
            (
                "UPDATE workflow_run_steps SET markers_out = '[]' WHERE id = 'i1-4'".to_string(),
                "no record",
            ),
        ] {
            let conn = pushback_accepted();
            conn.execute(&sql, []).unwrap();
            let reason = is_refused(acceptance_in_run(&conn, "i1").unwrap(), true);
            assert!(reason.contains(says), "{sql}: {reason}");
            is_refused(acceptance_in_tree(&conn, "i1").unwrap(), true);
        }
    }

    #[test]
    fn a_newer_review_in_the_tree_voids_a_pushback_approval() {
        let conn = pushback_accepted();
        insert_test_wf_run(&conn, "rev", "review-pr", "completed", None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = 'i1', \
             started_at = '2026-01-01T01:00:00Z' WHERE id = 'rev'",
            [],
        )
        .unwrap();
        let reason = is_refused(acceptance_in_tree(&conn, "i1").unwrap(), true);
        assert!(reason.contains("newer review"), "{reason}");
    }

    #[test]
    fn the_newest_gate_of_either_kind_decides() {
        // The review stop rejected, then triage pushed back and its gate was approved.
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, HEAD, "false");
        gate(&conn, "i1", 5, "completed", Some("devin"), false, None);
        pushback(&conn, "i1", 8, HEAD, "false");
        pushback_gate(&conn, "i1", 9, "completed", Some("devin"), true);
        record(&conn, "i1", 10);
        let a = is_accepted(for_pr(&conn));
        assert_eq!(a.gate_step_id, "i1-9");
        assert_eq!(is_accepted(acceptance_in_tree(&conn, "i1").unwrap()), a);

        // The review stop approved, then the pushback gate rejected.
        let conn = accepted();
        pushback(&conn, "i1", 8, HEAD, "false");
        pushback_gate(&conn, "i1", 9, "failed", Some("devin"), false);
        is_refused(for_pr(&conn), false);
        is_refused(acceptance_in_run(&conn, "i1").unwrap(), false);
        is_refused(acceptance_in_tree(&conn, "i1").unwrap(), false);
    }

    #[test]
    fn a_gate_is_read_only_with_its_own_step() {
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, HEAD, "false");
        pushback_gate(&conn, "i1", 5, "completed", Some("devin"), true);
        is_refused(for_pr(&conn), false);
        let reason = is_refused(acceptance_in_run(&conn, "i1").unwrap(), true);
        assert!(reason.contains("no record"), "{reason}");

        let conn = setup_db();
        iterate_run(&conn, "i1");
        pushback(&conn, "i1", 4, HEAD, "false");
        gate(&conn, "i1", 5, "completed", Some("devin"), true, None);
        is_refused(for_pr(&conn), false);
        let reason = is_refused(acceptance_in_run(&conn, "i1").unwrap(), true);
        assert!(reason.contains("no record"), "{reason}");
    }

    #[test]
    fn a_forged_pushback_step_or_gate_is_refused() {
        // An agent step with the script's name and exact output.
        let conn = pushback_accepted();
        conn.execute(
            "UPDATE workflow_run_steps SET role = 'actor' WHERE id = 'i1-4'",
            [],
        )
        .unwrap();
        is_refused(for_pr(&conn), false);
        is_refused(acceptance_in_run(&conn, "i1").unwrap(), true);

        // A row that is not a gate, or a gate of another type, under the gate's name.
        for change in ["role = 'actor'", "gate_type = 'human_approval'"] {
            let conn = pushback_accepted();
            conn.execute(
                &format!("UPDATE workflow_run_steps SET {change} WHERE id = 'i1-5'"),
                [],
            )
            .unwrap();
            is_refused(for_pr(&conn), false);
            is_refused(acceptance_in_run(&conn, "i1").unwrap(), false);
        }

        // Agent output that carries every field, after a rejected gate.
        let conn = setup_db();
        iterate_run(&conn, "i1");
        pushback(&conn, "i1", 4, HEAD, "false");
        pushback_gate(&conn, "i1", 5, "failed", Some("devin"), false);
        let (id, started) = at("i1", 6);
        insert_test_step_output(
            &conn,
            &id,
            "i1",
            "triage-reviews",
            "actor",
            6,
            &started,
            r#"["needs_human", "acceptance_recorded"]"#,
            &stop_json(HEAD, "false"),
        );
        is_refused(for_pr(&conn), false);
        is_refused(acceptance_in_tree(&conn, "i1").unwrap(), false);
    }

    #[test]
    fn a_human_review_gate_of_another_workflow_is_ignored() {
        for workflow in ["ticket-to-pr", "quick-fix-pr"] {
            let conn = pushback_accepted();
            conn.execute("UPDATE workflow_runs SET workflow_name = ?1", [workflow])
                .unwrap();
            is_refused(for_pr(&conn), false);
            assert_eq!(
                is_refused(acceptance_in_run(&conn, "i1").unwrap(), false),
                NO_GATE
            );
            is_refused(acceptance_in_tree(&conn, "i1").unwrap(), false);
        }
    }

    #[test]
    fn an_approved_merge_gate_accepts_what_it_showed() {
        let conn = merge_accepted();
        let a = is_accepted(for_pr(&conn));
        assert_eq!(
            (a.run_id.as_str(), a.gate_step_id.as_str()),
            ("p1", "p1-15")
        );
        assert_eq!((a.pr_number, a.head_sha.as_str()), (7, HEAD));
        assert_eq!((a.findings.len(), a.accepted_by.as_str()), (1, "devin"));
        assert!(a.recorded);
        is_refused(
            acceptance_for_pr(&conn, "r1", 7, OTHER_HEAD).unwrap(),
            false,
        );
        // iterate-pr's record step and the queue read review stops only.
        is_refused(acceptance_in_run(&conn, "p1").unwrap(), false);
        is_refused(acceptance_in_tree(&conn, "p1").unwrap(), false);
    }

    #[test]
    fn a_merge_gate_is_recorded_only_by_its_own_record_step() {
        let conn = merge_accepted();
        conn.execute("DELETE FROM workflow_run_steps WHERE id = 'p1-16'", [])
            .unwrap();
        assert!(!is_accepted(for_pr(&conn)).recorded);
        pushback_record(&conn, "p1", 16);
        assert!(!is_accepted(for_pr(&conn)).recorded);
    }

    #[test]
    fn a_rejected_or_forged_merge_gate_is_not_an_acceptance() {
        let conn = setup_db();
        repo_run(&conn, "p1", "prepare-merge");
        merge_stop(&conn, "p1", 14, &stop_json(HEAD, "false"));
        // on_reject = continue completes the row.
        pushback_gate(&conn, "p1", 15, "completed", Some("devin"), false);
        assert!(is_refused(for_pr(&conn), false).contains("was not approved"));

        let conn = merge_accepted();
        conn.execute(
            "UPDATE workflow_run_steps SET role = 'actor' WHERE id = 'p1-14'",
            [],
        )
        .unwrap();
        is_refused(for_pr(&conn), false);
    }

    #[test]
    fn a_merge_gate_about_no_findings_cancels_nothing() {
        let conn = accepted();
        repo_run(&conn, "p1", "prepare-merge");
        merge_stop(&conn, "p1", 14, NO_FINDINGS);
        pushback_gate(&conn, "p1", 15, "completed", Some("devin"), false);
        assert_eq!(is_accepted(for_pr(&conn)).run_id, "i1");
    }

    #[test]
    fn the_newest_of_a_review_stop_and_a_merge_gate_decides() {
        let conn = accepted();
        repo_run(&conn, "p1", "prepare-merge");
        merge_stop(&conn, "p1", 14, &stop_json(HEAD, "false"));
        pushback_gate(&conn, "p1", 15, "completed", Some("devin"), false);
        is_refused(for_pr(&conn), false);
        // The review stop's own answer is unchanged.
        is_accepted(acceptance_in_run(&conn, "i1").unwrap());
    }

    #[test]
    fn a_human_review_gate_is_read_only_with_its_own_workflows_step() {
        // merge-gate's record in an iterate-pr run, and pushback-disputed's in a prepare-merge run.
        let conn = setup_db();
        iterate_run(&conn, "i1");
        merge_stop(&conn, "i1", 4, &stop_json(HEAD, "false"));
        pushback_gate(&conn, "i1", 5, "completed", Some("devin"), true);
        is_refused(for_pr(&conn), false);

        let conn = setup_db();
        repo_run(&conn, "p1", "prepare-merge");
        pushback(&conn, "p1", 4, HEAD, "false");
        pushback_gate(&conn, "p1", 5, "completed", Some("devin"), true);
        is_refused(for_pr(&conn), false);
    }

    #[test]
    fn a_run_without_a_review_stop_has_none() {
        let conn = setup_db();
        assert_eq!(
            is_refused(acceptance_in_run(&conn, "nope").unwrap(), false),
            NO_GATE
        );
        assert_eq!(
            is_refused(acceptance_in_tree(&conn, "nope").unwrap(), false),
            NO_GATE
        );
    }

    #[test]
    fn the_record_step_is_looked_up_by_run() {
        crate::test_helpers::assert_steps_looked_up_by_run(&setup_db(), RECORDED_SQL);
    }
}

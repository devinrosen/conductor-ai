//! A person's approval of `iterate-pr`'s review stop, read as an acceptance of the findings
//! the gate showed (#3853).
//!
//! Two gates count as a review stop, here and in the reasons: `human_approval`, where
//! `review-stop` stopped the loop, and `human_review`, where a re-review after a triage
//! pushback still blocked and `pushback-disputed` recorded it (#3865).
//!
//! A third one counts only in [`acceptance_for_pr`], [`gate_acceptance_in_run`],
//! [`accepted_tests_for_pr`] and [`accepted_findings_for_pr`]: `prepare-merge`'s merge gate, also
//! named `human_review`, when `merge-gate` asked about removed or flipped tests (#4301) or about
//! findings accepted before (#4520).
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
//!
//! The decision about a removed or flipped test holds longer, for the rest of the PR (#4312).
//! [`accepted_tests_for_pr`] reads those records, one per test, from two kinds of script step
//! row, never from a comment: the gate's record step, when the gate's approval counts as above
//! and was posted, and review-pr's `accepted-tests` step, for a person's reply. Whether a record
//! still holds is `pipeline::accepted_tests`' question.
//!
//! Any other accepted finding holds while its file, and every file its text names, stays the same
//! (#4520). [`accepted_findings_for_pr`] reads those records, and for each finding the newest gate
//! that showed it decides. `pipeline::accepted_findings` compares the files.
//!
//! The merge gate has another use, in [`withheld_sign_off_for_pr`] (#4649): its answer about a
//! withheld review, when `merge-gate` asked a person to sign off a PR that changes the review
//! pipeline. A later `prepare-merge` run of the same PR reads it, so that a sign-off holds for its
//! head and the clean base merges after it (the merge check's rules decide that) and isn't asked
//! again. Only a gate whose `merge-gate` row recorded `asked_sign_off`, `sign_off_pr` and
//! `sign_off_head` counts; one that asked only about a criterion is passed over.

use std::collections::BTreeSet;

use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::RUN_TREE_CTE;
use crate::error::{ConductorError, Result};
use crate::pipeline::{same_finding, AcceptedTest, AcceptedVia};
use crate::usage::parse_time;
use runkon_flow::executors::gate::GATE_RESOLVER_ACTOR_PREFIX;

/// SQL for the repo of a run `r`: its own, else its worktree's.
const REPO_OF_RUN_SQL: &str =
    "COALESCE(r.repo_id, (SELECT w.repo_id FROM worktrees w WHERE w.id = r.worktree_id))";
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
    via: AcceptedVia,
}

static STOP_KINDS: [StopKind; 3] = [
    StopKind {
        workflow: ITERATE_WORKFLOW,
        gate: "human_approval",
        step: "review-stop",
        marker: "stop_for_review",
        record_step: "record-review-acceptance",
        via: AcceptedVia::ReviewStop,
    },
    StopKind {
        workflow: ITERATE_WORKFLOW,
        gate: "human_review",
        step: "pushback-disputed",
        marker: "needs_human",
        record_step: "record-pushback-acceptance",
        via: AcceptedVia::Pushback,
    },
    // A merge gate that asked about no findings records an empty `review_stop_pr`, so
    // `acceptance_for_pr` passes over it.
    StopKind {
        workflow: PREPARE_WORKFLOW,
        gate: "human_review",
        step: "merge-gate",
        marker: "ask_person",
        record_step: "record-approval",
        via: AcceptedVia::MergeGate,
    },
];

/// The marker a gate's record step emits once the acceptance is posted.
const RECORD_MARKER: &str = "acceptance_recorded";
const SCRIPT_ROLE: &str = "script";
/// review-pr's step that records the tests a person's reply accepted (#4312).
const REPLY_STEP: &str = "accepted-tests";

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

impl AcceptedFinding {
    /// The finding as the gate records it: every text trimmed, the line whole. The one place that
    /// builds the key, for a typed finding and a JSON one alike.
    pub fn new(reviewer: &str, file: &str, line: f64, severity: &str, message: &str) -> Self {
        Self {
            reviewer: reviewer.trim().to_string(),
            file: file.trim().to_string(),
            line: line.floor() as i64,
            severity: severity.trim().to_string(),
            message: message.trim().to_string(),
        }
    }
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
    /// Those of `findings` that are about a removed or flipped test. Empty from a run whose
    /// pipeline base predates #4312.
    pub sign_offs: Vec<AcceptedFinding>,
    /// Which gate it was.
    pub via: AcceptedVia,
    /// Whether the acceptance was posted on the PR. Nothing may act on one that wasn't.
    pub recorded: bool,
}

/// A person's acceptance of one finding that isn't about a removed or flipped test (#4520).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingAcceptance {
    #[serde(flatten)]
    pub finding: AcceptedFinding,
    pub accepted_by: String,
    pub accepted_at: String,
    /// The reviewed commit it was accepted at, the full SHA.
    pub commit: String,
    pub via: AcceptedVia,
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
    review_stop_sign_offs: Vec<AcceptedFinding>,
}

/// What a gate's record step says about tests.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RecordOutput {
    accepted_tests: Vec<AcceptedTest>,
}

/// What review-pr's `accepted-tests` step records.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ReplyOutput {
    accepted_tests_pr: String,
    reply_acceptances: Vec<AcceptedTest>,
}

/// The newest review stop of one `iterate-pr` run.
pub fn acceptance_in_run(conn: &Connection, run_id: &str) -> Result<AcceptanceLookup> {
    newest_in_run(conn, &[ITERATE_WORKFLOW], run_id)
}

/// The newest review stop of one `iterate-pr` run, or merge gate of one `prepare-merge` run, for
/// the step that records which tests its approval accepts (#4381).
pub fn gate_acceptance_in_run(conn: &Connection, run_id: &str) -> Result<AcceptanceLookup> {
    newest_in_run(conn, &[ITERATE_WORKFLOW, PREPARE_WORKFLOW], run_id)
}

fn newest_in_run(conn: &Connection, workflows: &[&str], run_id: &str) -> Result<AcceptanceLookup> {
    let gates = gates(
        conn,
        "",
        workflows,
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
    let mut lookups = acceptances_for_pr(conn, repo_id, pr_number, &[head_sha])?;
    Ok(lookups.remove(0))
}

/// [`acceptance_for_pr`] for several commits, in one walk of the repo's gates: one lookup for each
/// commit of `head_shas`, in its order.
pub fn acceptances_for_pr(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
    head_shas: &[&str],
) -> Result<Vec<AcceptanceLookup>> {
    if head_shas.is_empty() {
        return Ok(Vec::new());
    }
    let mut found: Vec<Option<AcceptanceLookup>> = head_shas.iter().map(|_| None).collect();
    scan_pr_gates(conn, repo_id, pr_number, |gate, out| {
        // The newest gate of a commit decides it; the ones after it are about the same commit.
        let at = head_shas
            .iter()
            .zip(&found)
            .position(|(sha, got)| got.is_none() && out.review_stop_head.eq_ignore_ascii_case(sha));
        if let Some(at) = at {
            found[at] = Some(judge(conn, &gate)?);
        }
        Ok(found.iter().all(Option::is_some).then_some(()))
    })?;
    Ok(found
        .into_iter()
        .map(|got| {
            got.unwrap_or_else(|| {
                AcceptanceLookup::no(format!("{NO_GATE} for PR #{pr_number} at this commit"))
            })
        })
        .collect())
}

/// Walks the repo's review-stop gates that were about this PR, newest first, with the output of
/// the step that recorded each one's stop, and stops at the first one `visit` returns `Some` for.
/// Gates without a readable stop are skipped.
///
/// The gates query already leaves out the gates whose recording step names another PR (#4759), so
/// that the step's row is read only for this PR's gates. The checks here still decide.
fn scan_pr_gates<T>(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
    mut visit: impl FnMut(GateRow, StopOutput) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let pr = pr_number.to_string();
    let gates = gates(
        conn,
        "",
        &[ITERATE_WORKFLOW, PREPARE_WORKFLOW],
        &format!(
            "{REPO_OF_RUN_SQL} = :id AND {} = :pr",
            nearest_stop_sql(STOP_PR_SQL)
        ),
        named_params! { ":id": repo_id, ":pr": pr },
    )?;
    for gate in gates {
        let Some(stop) = stop_before(conn, &gate)? else {
            continue;
        };
        let out = stop_output(gate.kind, &stop).unwrap_or_default();
        if out.review_stop_pr == pr {
            if let Some(found) = visit(gate, out)? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// The repo of a run: its own, else its worktree's.
pub fn repo_of_run(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            &format!("SELECT {REPO_OF_RUN_SQL} FROM workflow_runs r WHERE r.id = :id"),
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// Every removed or flipped test a person accepted on this PR (#4312), at any commit. For each
/// commit only the newest gate counts, as in [`acceptance_for_pr`], so a later rejection there
/// voids an earlier approval. A row without the fields, from before #4312, covers nothing.
pub fn accepted_tests_for_pr(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
) -> Result<Vec<AcceptedTest>> {
    let mut tests = Vec::new();
    let mut heads = BTreeSet::new();
    scan_pr_gates(conn, repo_id, pr_number, |gate, out| {
        if !heads.insert(out.review_stop_head.to_ascii_lowercase()) {
            return Ok(None::<()>);
        }
        let (lookup, outputs) = judge_with_records(conn, &gate)?;
        let AcceptanceLookup::Accepted(acceptance) = lookup else {
            return Ok(None);
        };
        for output in outputs {
            let record: RecordOutput = output
                .and_then(|o| serde_json::from_str(&o).ok())
                .unwrap_or_default();
            // A later round's record step also follows this gate; its commit tells it apart.
            tests.extend(record.accepted_tests.into_iter().filter(|t| {
                t.via == acceptance.via && t.commit.eq_ignore_ascii_case(&acceptance.head_sha)
            }));
        }
        Ok(None)
    })?;
    tests.extend(reply_acceptances(conn, repo_id, pr_number)?);
    Ok(tests)
}

/// Every finding of this PR that a person accepted (#4520), at any commit, other than those about a
/// removed or flipped test, which [`accepted_tests_for_pr`] reads. For each finding the newest gate
/// that showed it decides: one that was rejected, not answered or not posted voids an older
/// acceptance of it.
pub fn accepted_findings_for_pr(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
) -> Result<Vec<FindingAcceptance>> {
    let mut accepted = Vec::new();
    let mut decided: Vec<AcceptedFinding> = Vec::new();
    scan_pr_gates(conn, repo_id, pr_number, |gate, out| {
        let mut shown = Vec::new();
        for finding in out.review_stop_findings {
            if !decided.iter().any(|d| same_finding(d, &finding)) {
                decided.push(finding.clone());
                shown.push(finding);
            }
        }
        if shown.is_empty() {
            return Ok(None::<()>);
        }
        if let AcceptanceLookup::Accepted(a) = judge(conn, &gate)? {
            if a.recorded {
                let ordinary = shown.into_iter().filter(|f| !a.sign_offs.contains(f));
                accepted.extend(ordinary.map(|finding| FindingAcceptance {
                    finding,
                    accepted_by: a.accepted_by.clone(),
                    accepted_at: a.accepted_at.clone(),
                    commit: a.head_sha.clone(),
                    via: a.via,
                }));
            }
        }
        Ok(None)
    })?;
    Ok(accepted)
}

/// The tests accepted by replies on this PR, from the `accepted-tests` rows of its reviews.
fn reply_acceptances(
    conn: &Connection,
    repo_id: &str,
    pr_number: u64,
) -> Result<Vec<AcceptedTest>> {
    // `+status`: as in `RECORDED_SQL`.
    let mut stmt = conn.prepare(&format!(
        "SELECT s.structured_output \
         FROM workflow_run_steps s JOIN workflow_runs r ON r.id = s.workflow_run_id \
         WHERE r.workflow_name = :wf AND r.dry_run = 0 \
           AND s.step_name = :step AND s.role = :role AND +s.status = 'completed' \
           AND s.structured_output IS NOT NULL \
           AND {REPO_OF_RUN_SQL} = :id \
         ORDER BY s.id"
    ))?;
    let rows = stmt.query_map(
        named_params! {
            ":wf": REVIEW_WORKFLOW,
            ":step": REPLY_STEP,
            ":role": SCRIPT_ROLE,
            ":id": repo_id,
        },
        |r| r.get::<_, String>(0),
    )?;
    let mut tests = Vec::new();
    for output in rows {
        let out: ReplyOutput = serde_json::from_str(&output?).unwrap_or_default();
        if out.accepted_tests_pr == pr_number.to_string() {
            let replies = out.reply_acceptances.into_iter();
            tests.extend(replies.filter(|t| t.via == AcceptedVia::Reply));
        }
    }
    Ok(tests)
}

/// A person's sign-off of a withheld review at an earlier `prepare-merge` merge gate (#4649).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WithheldSignOff {
    /// The `prepare-merge` run that asked.
    pub run_id: String,
    pub gate_step_id: String,
    pub pr_number: u64,
    /// The head the gate asked about, the full SHA.
    pub head_sha: String,
    /// Who answered the gate, as conductor recorded it.
    pub accepted_by: String,
    pub accepted_at: String,
    pub note: Option<String>,
    /// Always the merge gate.
    pub via: AcceptedVia,
}

/// What [`withheld_sign_off_for_pr`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WithheldLookup {
    SignedOff(Box<WithheldSignOff>),
    NotSignedOff {
        /// One line, for a note on stderr.
        reason: String,
    },
}

impl WithheldLookup {
    /// A lookup that found no standing sign-off, for `reason`.
    pub fn no(reason: &str) -> Self {
        Self::NotSignedOff {
            reason: reason.to_string(),
        }
    }
}

pub const WITHHELD_REJECTED: &str = "the newest answer about the withheld review is a rejection";
pub const WITHHELD_NOT_ASKED: &str =
    "no earlier prepare-merge run asked about the withheld review of this PR";

/// Defines [`SignOffOutput`] and [`SIGN_OFF_KEYS`], its field names, from one list, so that the SQL
/// of [`passed_over_sign_off_sql`] can't miss a field the struct gains.
macro_rules! sign_off_output {
    ($($field:ident),+) => {
        /// What `merge-gate.sh` records about the withheld review it asked about (#4649).
        #[derive(Debug, Default, Deserialize)]
        #[serde(default)]
        struct SignOffOutput {
            $($field: String,)+
        }

        /// The field names of [`SignOffOutput`].
        const SIGN_OFF_KEYS: &[&str] = &[$(stringify!($field)),+];
    };
}

sign_off_output!(asked_sign_off, sign_off_pr, sign_off_head);

/// 1 when [`withheld_sign_off_for_pr`] would pass over the gate whose `merge-gate` row is `p`,
/// else 0: the row has no output, or its output is an object that [`SignOffOutput`] reads without
/// an error and it didn't ask about the withheld review of PR `:pr`. It must stay no stricter than
/// that struct's serde reading: output that isn't valid JSON, isn't an object, or has one of the
/// struct's fields twice or of another type than a string is kept, so that it is still the error it
/// is today. The field list comes from [`SIGN_OFF_KEYS`], which the struct is defined with.
///
/// `CASE` runs its branches in order, so the JSON functions only ever see valid JSON.
fn passed_over_sign_off_sql() -> String {
    let keys = SIGN_OFF_KEYS
        .iter()
        .map(|k| format!("'{k}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CASE \
         WHEN p.structured_output IS NULL THEN 1 \
         WHEN NOT json_valid(p.structured_output) THEN 0 \
         WHEN json_type(p.structured_output) <> 'object' THEN 0 \
         WHEN EXISTS (SELECT 1 FROM json_each(p.structured_output) e \
                      WHERE e.key IN ({keys}) \
                        AND (e.type <> 'text' \
                             OR (SELECT COUNT(*) FROM json_each(p.structured_output) f \
                                 WHERE f.key = e.key) > 1)) THEN 0 \
         ELSE json_extract(p.structured_output, '$.sign_off_pr') IS NOT :pr \
              OR json_extract(p.structured_output, '$.asked_sign_off') IS NOT 'true' \
         END"
    )
}

/// What `record-gate-answer.sh` records for an approval.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AnswerOutput {
    signed_off_sha: String,
}

/// The marker the merge gate's record step emits once a person's answer is posted.
const ANSWER_MARKER: &str = "answer_recorded";

fn unreadable(gate: &GateRow, why: &str) -> ConductorError {
    ConductorError::Workflow(format!(
        "the answer about the withheld review at gate {} of run {} can't be read: {why}",
        gate.id, gate.run_id
    ))
}

/// The newest answer about the withheld review of PR `pr_number` at the merge gate of an earlier
/// `prepare-merge` run in `repo_id`, other than `calling_run_id` and not a dry run (#4649, module
/// doc). A gate that didn't ask about the withheld review of this PR, or has no answer yet, is
/// passed over. A completed gate without an approval is a rejection. An approval that can't be
/// trusted or read (superseded, answered by a gate resolver, no commit, no recorded answer for that
/// commit) is an error, so the caller asks again.
pub fn withheld_sign_off_for_pr(
    conn: &Connection,
    repo_id: &str,
    calling_run_id: &str,
    pr_number: u64,
) -> Result<WithheldLookup> {
    let pr = pr_number.to_string();
    // Leaves out the gates this loop would pass over for their output alone (#4759); a missing
    // row is one of them.
    let gates = gates(
        conn,
        "",
        &[PREPARE_WORKFLOW],
        &format!(
            "{REPO_OF_RUN_SQL} = :id AND r.id <> :run AND COALESCE({}, 1) = 0",
            nearest_stop_sql(&passed_over_sign_off_sql())
        ),
        named_params! { ":id": repo_id, ":run": calling_run_id, ":pr": pr },
    )?;
    for gate in gates {
        let Some(stop) = stop_before(conn, &gate)? else {
            continue;
        };
        if stop.role != SCRIPT_ROLE
            || stop.status != "completed"
            || !has_marker(stop.markers.as_deref(), gate.kind.marker)
        {
            continue;
        }
        let out: SignOffOutput = match stop.output.as_deref().map(str::trim) {
            None | Some("") => SignOffOutput::default(),
            Some(o) => serde_json::from_str(o).map_err(|e| {
                unreadable(&gate, &format!("the merge gate's output is corrupt: {e}"))
            })?,
        };
        if out.asked_sign_off != "true" || out.sign_off_pr != pr {
            continue;
        }
        let Some(approved_at) = gate.approved_at.as_deref() else {
            if gate.status == "completed" {
                return Ok(WithheldLookup::no(WITHHELD_REJECTED));
            }
            continue;
        };
        if gate.status != "completed" {
            return Err(unreadable(&gate, "the approved gate was superseded"));
        }
        let accepted_by = gate
            .approved_by
            .as_deref()
            .map(str::trim)
            .filter(|by| !by.is_empty() && !by.starts_with(GATE_RESOLVER_ACTOR_PREFIX))
            .ok_or_else(|| unreadable(&gate, "a person didn't answer it"))?
            .to_string();
        let head = out.sign_off_head;
        if head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(unreadable(&gate, "the gate's row has no commit"));
        }
        let recorded = answer_records(conn, &gate)?
            .into_iter()
            .any(|(markers, output)| {
                has_marker(markers.as_deref(), ANSWER_MARKER)
                    && output
                        .and_then(|o| serde_json::from_str::<AnswerOutput>(&o).ok())
                        .is_some_and(|a| a.signed_off_sha.eq_ignore_ascii_case(&head))
            });
        if !recorded {
            return Err(unreadable(
                &gate,
                "no recorded answer signs off the commit it asked about",
            ));
        }
        return Ok(WithheldLookup::SignedOff(Box::new(WithheldSignOff {
            run_id: gate.run_id.clone(),
            gate_step_id: gate.id.clone(),
            pr_number,
            head_sha: head.to_ascii_lowercase(),
            accepted_by,
            accepted_at: approved_at.to_string(),
            note: gate.feedback.clone().filter(|note| !note.trim().is_empty()),
            via: gate.kind.via,
        })));
    }
    Ok(WithheldLookup::no(WITHHELD_NOT_ASKED))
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

/// The order in which the nearest row before a gate comes first, for the columns of `table`
/// (`""`, or an alias with its dot). [`stop_before`] and [`nearest_stop_sql`] both use it, so they
/// pick the same row.
fn nearest_first(table: &str) -> String {
    format!("{table}position DESC, datetime({table}started_at) DESC, {table}id DESC")
}

/// A subquery of [`gates`]' query: `expr` over the row `p` that [`stop_before`] reads for the gate
/// `s` of run `r`, or NULL when there is none. Like it, it doesn't look at who wrote the row.
fn nearest_stop_sql(expr: &str) -> String {
    let step = STOP_KINDS
        .iter()
        .map(|k| {
            let (wf, gate, step) = (k.workflow, k.gate, k.step);
            format!("WHEN r.workflow_name = '{wf}' AND s.step_name = '{gate}' THEN '{step}'")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let order = nearest_first("p.");
    format!(
        "(SELECT {expr} FROM workflow_run_steps p \
          WHERE p.workflow_run_id = s.workflow_run_id AND p.step_name = CASE {step} END \
            AND p.position < s.position \
          ORDER BY {order} LIMIT 1)"
    )
}

/// The PR a recording step's output `p` names, as [`StopOutput`] reads it: its `review_stop_pr`,
/// or the first item of an array, which serde reads as that field. NULL when the output isn't
/// valid JSON, so that such output never fails the query.
const STOP_PR_SQL: &str = "CASE WHEN json_valid(p.structured_output) THEN \
     CASE json_type(p.structured_output) \
       WHEN 'array' THEN json_extract(p.structured_output, '$[0]') \
       ELSE json_extract(p.structured_output, '$.review_stop_pr') END END";

/// The nearest row of the gate's recording step before it, whatever wrote it: [`judge`] refuses
/// one that isn't the script step, rather than look past it.
fn stop_before(conn: &Connection, gate: &GateRow) -> Result<Option<StopRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT role, status, markers_out, structured_output FROM workflow_run_steps \
                 WHERE workflow_run_id = :run AND step_name = :step AND position < :pos \
                 ORDER BY {} LIMIT 1",
                nearest_first("")
            ),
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
    judge_with_records(conn, gate).map(|(lookup, _)| lookup)
}

/// [`judge`], and the outputs of the gate's record steps it read, empty unless it accepted.
fn judge_with_records(
    conn: &Connection,
    gate: &GateRow,
) -> Result<(AcceptanceLookup, Vec<Option<String>>)> {
    let mut records = Vec::new();
    let lookup = judge_into(conn, gate, &mut records)?;
    Ok((lookup, records))
}

fn judge_into(
    conn: &Connection,
    gate: &GateRow,
    records: &mut Vec<Option<String>>,
) -> Result<AcceptanceLookup> {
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
    *records = record_outputs(conn, gate)?;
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
        sign_offs: out.review_stop_sign_offs,
        via: gate.kind.via,
        recorded: !records.is_empty(),
    })))
}

/// `+status`: the unary `+` keeps SQLite off the status index, which would read every completed
/// step in the database (#4339).
const RECORDED_SQL: &str = "SELECT markers_out, structured_output FROM workflow_run_steps \
     WHERE workflow_run_id = :run AND step_name = :step AND position > :pos \
       AND role = :role AND +status = 'completed' \
       AND datetime(started_at) >= datetime(:since)";

/// The outputs of the steps after the gate that posted its acceptance on the PR; empty when none
/// did.
fn record_outputs(conn: &Connection, gate: &GateRow) -> Result<Vec<Option<String>>> {
    Ok(answer_records(conn, gate)?
        .into_iter()
        .filter(|(markers, _)| has_marker(markers.as_deref(), RECORD_MARKER))
        .map(|(_, output)| output)
        .collect())
}

/// The markers and outputs of the gate's completed record steps after its answer.
fn answer_records(
    conn: &Connection,
    gate: &GateRow,
) -> Result<Vec<(Option<String>, Option<String>)>> {
    let mut stmt = conn.prepare(RECORDED_SQL)?;
    let rows = stmt.query_map(
        named_params! {
            ":run": gate.run_id,
            ":step": gate.kind.record_step,
            ":pos": gate.position,
            ":role": SCRIPT_ROLE,
            ":since": gate.approved_at,
        },
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
            ))
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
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
    #[test]
    fn sign_off_sql_lists_every_field_of_the_struct() {
        // A field the struct gains is in SIGN_OFF_KEYS (one macro defines both), so the SQL names it.
        let sql = passed_over_sign_off_sql();
        for key in SIGN_OFF_KEYS {
            assert!(sql.contains(&format!("'{key}'")), "{key}");
        }
        // And each listed key is a field serde reads as a string.
        for key in SIGN_OFF_KEYS {
            let err = serde_json::from_str::<SignOffOutput>(&format!("{{\"{key}\": 1}}"));
            assert!(err.is_err(), "{key}");
        }
    }

    use super::*;
    use crate::test_helpers::{
        insert_test_acceptance_record, insert_test_approval_gate, insert_test_merge_answer,
        insert_test_merge_gate_stop, insert_test_merge_record, insert_test_pushback_gate,
        insert_test_pushback_record, insert_test_pushback_stop, insert_test_reply_acceptances,
        insert_test_repo, insert_test_review_stop, insert_test_step_output, insert_test_wf_run,
        insert_test_worktree, set_test_accepted_tests, setup_db, test_accepted_test,
        test_review_stop_output, test_withheld_gate_output,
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
    fn one_walk_answers_for_each_commit_as_a_walk_of_its_own_does() {
        let conn = setup_db();
        iterate_run(&conn, "i1");
        stop(&conn, "i1", 4, OTHER_HEAD, "false");
        gate(&conn, "i1", 5, "completed", Some("mcp"), false, None);
        stop(&conn, "i1", 14, HEAD, "false");
        gate(&conn, "i1", 15, "completed", Some("mcp"), true, None);
        let never = "c".repeat(40);
        let commits = [HEAD, never.as_str(), OTHER_HEAD];
        let together = acceptances_for_pr(&conn, "r1", 7, &commits).unwrap();
        let apart: Vec<AcceptanceLookup> = commits
            .iter()
            .map(|commit| acceptance_for_pr(&conn, "r1", 7, commit).unwrap())
            .collect();
        assert_eq!(together, apart);
        assert!(matches!(together[0], AcceptanceLookup::Accepted(_)));
        is_refused(together[1].clone(), false);
        is_refused(together[2].clone(), false);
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

    /// A `prepare-merge` run `run` whose merge gate, at `position`, asked about the withheld review
    /// of PR #7 at `head` (or, with `asked` false, about something else), answered by `by` with
    /// `status`; `signed` adds the record step with the head it signed off.
    #[allow(clippy::too_many_arguments)]
    fn withheld_gate(
        conn: &Connection,
        run: &str,
        position: i64,
        head: &str,
        asked: bool,
        status: &str,
        approved: bool,
        signed: Option<&str>,
    ) {
        repo_run(conn, run, "prepare-merge");
        merge_stop(
            conn,
            run,
            position,
            &test_withheld_gate_output(7, head, asked),
        );
        pushback_gate(conn, run, position + 1, status, Some("devin"), approved);
        if let Some(sha) = signed {
            let (id, started) = at(run, position + 2);
            insert_test_merge_answer(conn, &id, run, position + 2, &started, sha);
        }
    }

    /// Run `p1` signed off PR #7 at [`HEAD`].
    fn signed_off() -> Connection {
        let conn = setup_db();
        withheld_gate(&conn, "p1", 14, HEAD, true, "completed", true, Some(HEAD));
        conn
    }

    /// The lookup a new `prepare-merge` run `p9` of repo `r1` makes for PR #7.
    fn withheld(conn: &Connection) -> Result<WithheldLookup> {
        withheld_sign_off_for_pr(conn, "r1", "p9", 7)
    }

    #[track_caller]
    fn not_signed_off(lookup: Result<WithheldLookup>) -> String {
        match lookup.unwrap() {
            WithheldLookup::NotSignedOff { reason } => reason,
            other => panic!("signed off: {other:?}"),
        }
    }

    #[track_caller]
    fn signed_off_by(lookup: Result<WithheldLookup>) -> WithheldSignOff {
        match lookup.unwrap() {
            WithheldLookup::SignedOff(s) => *s,
            other => panic!("not signed off: {other:?}"),
        }
    }

    #[test]
    fn an_approved_withheld_review_is_a_sign_off_of_its_head() {
        let conn = signed_off();
        let s = signed_off_by(withheld(&conn));
        assert_eq!(
            s,
            WithheldSignOff {
                run_id: "p1".into(),
                gate_step_id: "p1-15".into(),
                pr_number: 7,
                head_sha: HEAD.into(),
                accepted_by: "devin".into(),
                accepted_at: "2026-01-01T00:15:30Z".into(),
                note: Some("ok".into()),
                via: AcceptedVia::MergeGate,
            }
        );
        // The findings lookups don't read it: it accepted no finding.
        is_refused(for_pr(&conn), false);
    }

    #[test]
    fn the_newest_answer_decides_and_a_rejection_is_not_a_sign_off() {
        let conn = signed_off();
        // on_reject = continue completes the row, without an approval time.
        withheld_gate(&conn, "p2", 24, OTHER_HEAD, true, "completed", false, None);
        assert_eq!(not_signed_off(withheld(&conn)), WITHHELD_REJECTED);
        // A newer approval after the rejection decides again.
        withheld_gate(
            &conn,
            "p3",
            34,
            OTHER_HEAD,
            true,
            "completed",
            true,
            Some(OTHER_HEAD),
        );
        assert_eq!(signed_off_by(withheld(&conn)).head_sha, OTHER_HEAD);
    }

    #[test]
    fn without_an_earlier_gate_that_asked_there_is_no_sign_off() {
        let conn = setup_db();
        assert_eq!(not_signed_off(withheld(&conn)), WITHHELD_NOT_ASKED);
        let conn = signed_off();
        // Another PR, another repo, the calling run itself, a dry run, another workflow.
        assert_eq!(
            not_signed_off(withheld_sign_off_for_pr(&conn, "r1", "p9", 8)),
            WITHHELD_NOT_ASKED
        );
        assert_eq!(
            not_signed_off(withheld_sign_off_for_pr(&conn, "r2", "p9", 7)),
            WITHHELD_NOT_ASKED
        );
        assert_eq!(
            not_signed_off(withheld_sign_off_for_pr(&conn, "r1", "p1", 7)),
            WITHHELD_NOT_ASKED
        );
        for change in ["dry_run = 1", "workflow_name = 'iterate-pr'"] {
            let conn = signed_off();
            conn.execute(&format!("UPDATE workflow_runs SET {change}"), [])
                .unwrap();
            assert_eq!(not_signed_off(withheld(&conn)), WITHHELD_NOT_ASKED);
        }
    }

    #[test]
    fn a_gate_that_asked_only_about_a_criterion_is_skipped() {
        let conn = setup_db();
        withheld_gate(&conn, "p1", 14, HEAD, false, "completed", true, Some(""));
        assert_eq!(not_signed_off(withheld(&conn)), WITHHELD_NOT_ASKED);
        // Behind it, an older answer about the withheld review still decides.
        let conn = signed_off();
        withheld_gate(&conn, "p2", 24, OTHER_HEAD, false, "completed", false, None);
        assert_eq!(signed_off_by(withheld(&conn)).run_id, "p1");
        // So does a gate from before #4649, which recorded no PR.
        let conn = signed_off();
        repo_run(&conn, "p2", "prepare-merge");
        merge_stop(&conn, "p2", 24, NO_FINDINGS);
        pushback_gate(&conn, "p2", 25, "completed", Some("devin"), false);
        assert_eq!(signed_off_by(withheld(&conn)).run_id, "p1");
    }

    #[test]
    fn a_corrupt_merge_gate_output_in_front_of_an_older_approval_is_an_error() {
        let conn = signed_off();
        repo_run(&conn, "p2", "prepare-merge");
        merge_stop(&conn, "p2", 24, "{not json");
        pushback_gate(&conn, "p2", 25, "completed", Some("devin"), false);
        let err = withheld(&conn).unwrap_err().to_string();
        assert!(err.contains("corrupt"), "{err}");
        assert!(err.contains("p2"), "{err}");
    }

    #[test]
    fn a_gate_without_an_answer_is_skipped() {
        for status in ["waiting", "timed_out", "failed"] {
            let conn = signed_off();
            withheld_gate(&conn, "p2", 24, OTHER_HEAD, true, status, false, None);
            assert_eq!(signed_off_by(withheld(&conn)).run_id, "p1", "{status}");
        }
    }

    #[test]
    fn an_approval_that_cant_be_read_is_an_error() {
        type Corrupt = fn(&Connection);
        let cases: [(&str, Corrupt); 6] = [
            ("no commit", |conn| {
                conn.execute(
                    "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 'p1-14'",
                    [test_withheld_gate_output(7, "", true)],
                )
                .unwrap();
            }),
            ("a resolver answered", |conn| {
                conn.execute(
                    "UPDATE workflow_run_steps SET gate_approved_by = 'gate_resolver:human_review' WHERE id = 'p1-15'",
                    [],
                )
                .unwrap();
            }),
            ("superseded", |conn| {
                conn.execute(
                    "UPDATE workflow_run_steps SET status = 'failed' WHERE id = 'p1-15'",
                    [],
                )
                .unwrap();
            }),
            ("no record", |conn| {
                conn.execute("DELETE FROM workflow_run_steps WHERE id = 'p1-16'", [])
                    .unwrap();
            }),
            ("a record for another commit", |conn| {
                conn.execute("DELETE FROM workflow_run_steps WHERE id = 'p1-16'", [])
                    .unwrap();
                let (id, started) = at("p1", 16);
                insert_test_merge_answer(conn, &id, "p1", 16, &started, OTHER_HEAD);
            }),
            ("a record that wasn't posted", |conn| {
                conn.execute(
                    "UPDATE workflow_run_steps SET markers_out = '[]' WHERE id = 'p1-16'",
                    [],
                )
                .unwrap();
            }),
        ];
        for (what, change) in cases {
            let conn = signed_off();
            change(&conn);
            let err = withheld(&conn).expect_err(what).to_string();
            assert!(err.contains("can't be read"), "{what}: {err}");
        }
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

    /// The names of the tests accepted on PR #7 of `r1`.
    fn tests_on_pr(conn: &Connection) -> Vec<String> {
        let tests = accepted_tests_for_pr(conn, "r1", 7).unwrap();
        tests.into_iter().map(|t| t.name).collect()
    }

    /// As [`accepted`], with a record of the accepted test `gone`.
    fn accepted_with_a_test() -> Connection {
        let conn = accepted();
        set_test_accepted_tests(
            &conn,
            "i1-6",
            &[test_accepted_test("gone", "review_stop", HEAD)],
        );
        conn
    }

    /// A review-pr run `id` of repo `r1`, whose replies on PR #7 accepted `gone_by_reply`.
    fn review_with_a_reply(conn: &Connection, id: &str) {
        insert_test_wf_run(conn, id, "review-pr", "completed", None);
        conn.execute(
            "UPDATE workflow_runs SET repo_id = 'r1' WHERE id = ?1",
            [id],
        )
        .unwrap();
        insert_test_reply_acceptances(
            conn,
            &format!("{id}-9"),
            id,
            7,
            "2026-01-01T00:09:00Z",
            &[test_accepted_test("gone_by_reply", "reply", HEAD)],
        );
    }

    #[test]
    fn an_acceptance_says_which_findings_are_sign_offs_and_which_gate_it_was() {
        let conn = accepted();
        let a = is_accepted(for_pr(&conn));
        assert!(a.sign_offs.is_empty(), "a run from before #4312");
        assert_eq!(a.via, AcceptedVia::ReviewStop);
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = json_set(structured_output, \
             '$.review_stop_sign_offs', json_extract(structured_output, '$.review_stop_findings')) \
             WHERE id = 'i1-4'",
            [],
        )
        .unwrap();
        let a = is_accepted(for_pr(&conn));
        assert_eq!(a.sign_offs, a.findings);
        assert_eq!(
            is_accepted(for_pr(&pushback_accepted())).via,
            AcceptedVia::Pushback
        );
    }

    #[test]
    fn the_tests_accepted_on_a_pr_come_from_its_gates_and_replies() {
        let conn = accepted_with_a_test();
        review_with_a_reply(&conn, "rev");
        // A pushback gate of a later round, at another commit.
        iterate_run(&conn, "i2");
        pushback(&conn, "i2", 14, OTHER_HEAD, "false");
        pushback_gate(&conn, "i2", 15, "completed", Some("devin"), true);
        pushback_record(&conn, "i2", 16);
        let later = test_accepted_test("gone_later", "pushback", OTHER_HEAD);
        set_test_accepted_tests(&conn, "i2-16", &[later]);
        let mut names = tests_on_pr(&conn);
        names.sort();
        assert_eq!(names, ["gone", "gone_by_reply", "gone_later"]);

        // Nothing of another PR or repo.
        insert_test_repo(&conn, "r2", "other", "/tmp/other");
        assert!(accepted_tests_for_pr(&conn, "r1", 8).unwrap().is_empty());
        assert!(accepted_tests_for_pr(&conn, "r2", 7).unwrap().is_empty());
        assert_eq!(repo_of_run(&conn, "rev").unwrap().as_deref(), Some("r1"));
        assert_eq!(repo_of_run(&conn, "nope").unwrap(), None);
    }

    #[test]
    fn a_later_rejection_at_the_same_commit_voids_the_accepted_tests() {
        let conn = accepted_with_a_test();
        iterate_run(&conn, "i2");
        stop(&conn, "i2", 10, HEAD, "false");
        gate(&conn, "i2", 11, "completed", Some("devin"), false, None);
        assert!(tests_on_pr(&conn).is_empty());
        // At another commit it decides nothing about this one.
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 'i2-10'",
            [stop_json(OTHER_HEAD, "false")],
        )
        .unwrap();
        assert_eq!(tests_on_pr(&conn), ["gone"]);
    }

    #[test]
    fn only_a_scripts_own_completed_row_records_an_accepted_test() {
        for sql in [
            // An agent step with the script's name and output.
            "UPDATE workflow_run_steps SET role = 'actor' WHERE id IN ('i1-6', 'rev-9')",
            "UPDATE workflow_run_steps SET status = 'failed' WHERE id IN ('i1-6', 'rev-9')",
            "UPDATE workflow_runs SET dry_run = 1",
            "UPDATE workflow_runs SET workflow_name = 'my-' || workflow_name",
            // An output from before #4312.
            "UPDATE workflow_run_steps SET structured_output = '{}' WHERE id IN ('i1-6', 'rev-9')",
            "UPDATE workflow_run_steps SET structured_output = 'x' WHERE id IN ('i1-6', 'rev-9')",
        ] {
            let conn = accepted_with_a_test();
            review_with_a_reply(&conn, "rev");
            assert_eq!(tests_on_pr(&conn).len(), 2);
            conn.execute(sql, []).unwrap();
            assert!(tests_on_pr(&conn).is_empty(), "{sql}");
        }
    }

    #[test]
    fn a_gates_record_counts_only_for_its_own_gate_and_commit() {
        for test in [
            test_accepted_test("gone", "review_stop", OTHER_HEAD),
            test_accepted_test("gone", "reply", HEAD),
        ] {
            let conn = accepted();
            set_test_accepted_tests(&conn, "i1-6", std::slice::from_ref(&test));
            assert!(tests_on_pr(&conn).is_empty(), "{test}");
        }
        // The gate's approval must be a person's, and posted on the PR.
        for sql in [
            "UPDATE workflow_run_steps SET gate_approved_by = 'gate_resolver:human_approval' WHERE id = 'i1-5'",
            "UPDATE workflow_run_steps SET markers_out = '[]' WHERE id = 'i1-6'",
        ] {
            let conn = accepted_with_a_test();
            conn.execute(sql, []).unwrap();
            assert!(tests_on_pr(&conn).is_empty(), "{sql}");
        }
    }

    /// As [`merge_accepted`], with a record of the accepted test `gone`.
    fn merge_accepted_with_a_test() -> Connection {
        let conn = merge_accepted();
        set_test_accepted_tests(
            &conn,
            "p1-16",
            &[test_accepted_test("gone", "merge_gate", HEAD)],
        );
        conn
    }

    #[test]
    fn a_tests_acceptance_is_read_from_a_run_of_either_workflow() {
        let a = is_accepted(gate_acceptance_in_run(&merge_accepted(), "p1").unwrap());
        assert_eq!((a.run_id.as_str(), a.via), ("p1", AcceptedVia::MergeGate));
        let a = is_accepted(gate_acceptance_in_run(&accepted(), "i1").unwrap());
        assert_eq!((a.run_id.as_str(), a.via), ("i1", AcceptedVia::ReviewStop));
        assert_eq!(
            is_refused(gate_acceptance_in_run(&accepted(), "nope").unwrap(), false),
            NO_GATE
        );
    }

    #[test]
    fn a_test_accepted_at_the_merge_gate_is_read_from_its_record() {
        assert_eq!(tests_on_pr(&merge_accepted_with_a_test()), ["gone"]);
        // Only a record of this gate, at the commit it was about.
        for test in [
            test_accepted_test("gone", "review_stop", HEAD),
            test_accepted_test("gone", "merge_gate", OTHER_HEAD),
        ] {
            let conn = merge_accepted();
            set_test_accepted_tests(&conn, "p1-16", std::slice::from_ref(&test));
            assert!(tests_on_pr(&conn).is_empty(), "{test}");
        }
    }

    #[test]
    fn a_rejected_merge_gate_or_one_about_no_findings_accepts_no_test() {
        // Even with a record behind it.
        let conn = merge_accepted_with_a_test();
        conn.execute(
            "UPDATE workflow_run_steps SET gate_approved_at = NULL WHERE id = 'p1-15'",
            [],
        )
        .unwrap();
        assert!(tests_on_pr(&conn).is_empty());
        is_refused(gate_acceptance_in_run(&conn, "p1").unwrap(), false);

        let conn = merge_accepted_with_a_test();
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 'p1-14'",
            [NO_FINDINGS],
        )
        .unwrap();
        assert!(tests_on_pr(&conn).is_empty());
        is_refused(gate_acceptance_in_run(&conn, "p1").unwrap(), true);
    }

    #[test]
    fn the_record_step_is_looked_up_by_run() {
        crate::test_helpers::assert_steps_looked_up_by_run(&setup_db(), RECORDED_SQL);
    }

    /// The findings accepted on PR #7 of `r1`: message, commit and who.
    fn findings_on_pr(conn: &Connection) -> Vec<(String, String, String)> {
        accepted_findings_for_pr(conn, "r1", 7)
            .unwrap()
            .into_iter()
            .map(|a| (a.finding.message, a.commit, a.accepted_by))
            .collect()
    }

    fn by_devin(message: &str, commit: &str) -> (String, String, String) {
        (message.to_string(), commit.to_string(), "devin".to_string())
    }

    #[test]
    fn an_accepted_finding_is_read_from_a_gate_of_any_kind() {
        for (conn, via) in [
            (accepted(), AcceptedVia::ReviewStop),
            (pushback_accepted(), AcceptedVia::Pushback),
            (merge_accepted(), AcceptedVia::MergeGate),
        ] {
            assert_eq!(findings_on_pr(&conn), [by_devin("allocates", HEAD)]);
            let found = accepted_findings_for_pr(&conn, "r1", 7).unwrap();
            assert_eq!(found[0].via, via);
            assert!(accepted_findings_for_pr(&conn, "r1", 8).unwrap().is_empty());
        }
    }

    #[test]
    fn the_newest_gate_that_showed_a_finding_decides_at_whatever_commit() {
        // Shown again at a later commit, as a carried finding, and rejected there.
        let conn = accepted();
        iterate_run(&conn, "i2");
        let carried = stop_json(OTHER_HEAD, "false").replace(
            "allocates",
            "Still open from the previous review (aaaaaaaa): neither fixed nor answered. allocates",
        );
        let (id, started) = at("i2", 14);
        insert_test_review_stop(&conn, &id, "i2", 14, &started, &carried);
        gate(&conn, "i2", 15, "completed", Some("devin"), false, None);
        assert!(findings_on_pr(&conn).is_empty());

        // A gate that showed another finding doesn't touch this one.
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = ?1 WHERE id = 'i2-14'",
            [stop_json(OTHER_HEAD, "false").replace("allocates", "leaks")],
        )
        .unwrap();
        assert_eq!(findings_on_pr(&conn), [by_devin("allocates", HEAD)]);
    }

    #[test]
    fn a_finding_accepted_again_has_the_newest_commit() {
        let conn = accepted();
        iterate_run(&conn, "i2");
        stop(&conn, "i2", 14, OTHER_HEAD, "false");
        gate(&conn, "i2", 15, "completed", Some("devin"), true, None);
        record(&conn, "i2", 16);
        assert_eq!(findings_on_pr(&conn), [by_devin("allocates", OTHER_HEAD)]);
    }

    #[test]
    fn an_acceptance_that_was_not_posted_or_is_about_a_test_is_no_accepted_finding() {
        let conn = accepted();
        conn.execute("DELETE FROM workflow_run_steps WHERE id = 'i1-6'", [])
            .unwrap();
        assert!(findings_on_pr(&conn).is_empty(), "not posted");

        let conn = accepted();
        conn.execute(
            "UPDATE workflow_run_steps SET structured_output = json_set(structured_output, \
             '$.review_stop_sign_offs', json_extract(structured_output, '$.review_stop_findings')) \
             WHERE id = 'i1-4'",
            [],
        )
        .unwrap();
        assert!(findings_on_pr(&conn).is_empty(), "a removed test");
    }

    thread_local! {
        static STATEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// What `lookup` answers on `conn`, and how many SQL statements it ran.
    fn counted<T>(conn: &mut Connection, lookup: impl FnOnce(&Connection) -> T) -> (T, usize) {
        STATEMENTS.set(0);
        conn.trace(Some(|_| STATEMENTS.set(STATEMENTS.get() + 1)));
        let answer = lookup(conn);
        conn.trace(None);
        (answer, STATEMENTS.get())
    }

    /// `lookup`'s answer on `build`'s database, after asserting that it is the same with 1 and
    /// with 50 gates of other PRs added by `others`, in the same number of SQL statements (#4759).
    #[track_caller]
    fn same_with_other_prs<T: PartialEq + std::fmt::Debug>(
        build: fn() -> Connection,
        others: fn(&Connection, usize),
        lookup: fn(&Connection) -> T,
    ) -> T {
        let [(alone, _), (with_one, one), (with_fifty, fifty)] = [0, 1, 50].map(|n| {
            let mut conn = build();
            others(&conn, n);
            counted(&mut conn, lookup)
        });
        assert_eq!(
            one, fifty,
            "statements with 1 and with 50 gates of other PRs"
        );
        assert_eq!(with_one, alone);
        assert_eq!(with_fifty, alone);
        alone
    }

    /// `n` `iterate-pr` runs of repo `r1`, newer than [`accepted`]'s, each stopped on PR #8 at
    /// [`HEAD`] with an approved and recorded gate.
    fn other_pr_gates(conn: &Connection, n: usize) {
        for i in 0..n {
            let run = format!("o{i:02}");
            iterate_run(conn, &run);
            let (id, started) = at(&run, 30);
            let output = test_review_stop_output(8, HEAD, "false");
            insert_test_review_stop(conn, &id, &run, 30, &started, &output);
            gate(conn, &run, 31, "completed", Some("devin"), true, None);
            record(conn, &run, 32);
        }
    }

    /// `n` `prepare-merge` runs of repo `r1`, newer than [`signed_off`]'s, each signing off the
    /// withheld review of PR #8.
    fn other_pr_sign_offs(conn: &Connection, n: usize) {
        for i in 0..n {
            let run = format!("q{i:02}");
            repo_run(conn, &run, "prepare-merge");
            merge_stop(
                conn,
                &run,
                24,
                &test_withheld_gate_output(8, OTHER_HEAD, true),
            );
            pushback_gate(conn, &run, 25, "completed", Some("devin"), true);
            let (id, started) = at(&run, 26);
            insert_test_merge_answer(conn, &id, &run, 26, &started, OTHER_HEAD);
        }
    }

    fn acceptances_at_head(conn: &Connection) -> Vec<AcceptanceLookup> {
        acceptances_for_pr(conn, "r1", 7, &[HEAD]).unwrap()
    }

    fn withheld_answer(conn: &Connection) -> WithheldLookup {
        withheld(conn).unwrap()
    }

    #[test]
    fn acceptances_for_pr_reads_no_more_for_other_prs_gates() {
        let found = same_with_other_prs(accepted, other_pr_gates, acceptances_at_head);
        assert_eq!(is_accepted(found[0].clone()).gate_step_id, "i1-5");
    }

    #[test]
    fn accepted_tests_for_pr_reads_no_more_for_other_prs_gates() {
        let found = same_with_other_prs(accepted_with_a_test, other_pr_gates, tests_on_pr);
        assert_eq!(found, ["gone"]);
    }

    #[test]
    fn accepted_findings_for_pr_reads_no_more_for_other_prs_gates() {
        let found = same_with_other_prs(accepted, other_pr_gates, findings_on_pr);
        assert_eq!(found, [by_devin("allocates", HEAD)]);
    }

    #[test]
    fn withheld_sign_off_for_pr_reads_no_more_for_other_prs_gates() {
        let found = same_with_other_prs(signed_off, other_pr_sign_offs, withheld_answer);
        assert_eq!(signed_off_by(Ok(found)).run_id, "p1");
    }

    type FindingsAnswers = (
        Vec<AcceptanceLookup>,
        Vec<AcceptedTest>,
        Vec<FindingAcceptance>,
    );

    /// The answers of the three findings lookups for PR #7 at [`HEAD`].
    fn findings_answers(conn: &Connection) -> FindingsAnswers {
        (
            acceptances_at_head(conn),
            accepted_tests_for_pr(conn, "r1", 7).unwrap(),
            accepted_findings_for_pr(conn, "r1", 7).unwrap(),
        )
    }

    /// Run `i2` of repo `r1`, newer than [`accepted`]'s, whose stop recorded `output` and whose
    /// gate was rejected: if it were read as this PR's, it would void the acceptance at [`HEAD`].
    fn rejected_stop_with(conn: &Connection, output: &str) {
        iterate_run(conn, "i2");
        let (id, started) = at("i2", 14);
        insert_test_review_stop(conn, &id, "i2", 14, &started, output);
        gate(conn, "i2", 15, "completed", Some("devin"), false, None);
    }

    #[test]
    fn a_newer_gate_whose_output_is_not_json_changes_nothing_in_the_findings_lookups() {
        let conn = accepted_with_a_test();
        let before = findings_answers(&conn);
        is_accepted(before.0[0].clone());
        assert_eq!(before.1.len(), 1);
        assert_eq!(before.2.len(), 1);
        rejected_stop_with(&conn, "{not json");
        assert_eq!(findings_answers(&conn), before);
    }

    #[test]
    fn this_prs_stop_output_that_cant_be_read_is_passed_over_as_before() {
        let conn = accepted_with_a_test();
        let before = findings_answers(&conn);
        is_accepted(before.0[0].clone());
        let mut output: serde_json::Value =
            serde_json::from_str(&stop_json(HEAD, "false")).unwrap();
        output["review_stop_findings"] = "x".into();
        assert_eq!(output["review_stop_pr"], "7");
        rejected_stop_with(&conn, &output.to_string());
        assert_eq!(findings_answers(&conn), before);
    }

    #[test]
    fn a_merge_gate_output_that_cant_be_read_is_an_error_whichever_pr_it_names() {
        let wrong_type = |pr: u64| {
            let mut output: serde_json::Value =
                serde_json::from_str(&test_withheld_gate_output(pr, OTHER_HEAD, true)).unwrap();
            output["asked_sign_off"] = 1.into();
            output.to_string()
        };
        // serde refuses a field it reads twice, whichever value SQL would read.
        let once = r#""sign_off_pr":"8""#;
        let both = format!("{once},{once}");
        let twice = test_withheld_gate_output(8, OTHER_HEAD, true).replacen(once, &both, 1);
        assert!(twice.contains(&both), "{twice}");
        for output in [wrong_type(7), wrong_type(8), twice] {
            let conn = signed_off();
            repo_run(&conn, "p2", "prepare-merge");
            merge_stop(&conn, "p2", 24, &output);
            pushback_gate(&conn, "p2", 25, "completed", Some("devin"), false);
            let err = withheld(&conn).unwrap_err().to_string();
            assert!(err.contains("corrupt"), "{output}: {err}");
            assert!(err.contains("p2"), "{output}: {err}");
        }
    }
}

//! "attempt x of up to y" labels for step rows that can run more than once in a run (#3735).
//!
//! A step can repeat in three ways:
//!
//! - **Written-out repeats:** the definition names the same step more than once (verify.wf's
//!   three `verify` scripts). `x` counts the distinct positions this run has reached with
//!   that name in the same iteration, `y` the number of nodes with that name.
//! - **Loop iterations:** the step sits in a `while` / `do … while` body. `x` is
//!   `iteration + 1`, `y` the innermost loop's `max_iterations`.
//! - **Retries:** the step has `retries = N`. `x` is `retry_count + 1`, `y` is `N + 1`.
//!
//! `y` is a maximum, not a promise: conditional repeats may never run. A step that can run
//! only once gets no entry. Every run, child runs included, is labelled from its own
//! `definition_snapshot` and its own rows, so a child workflow is counted separately from
//! its caller. The TUI, the server, `conductor workflow wait` and the MCP tools all read
//! labels from here so they agree.

use std::collections::{BTreeSet, HashMap};

use runkon_flow::dsl::{WorkflowDef, WorkflowNode};
use runkon_flow::types::WorkflowRunStep;
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Which kind of repeat `StepAttempt::attempt` / `max_attempts` count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptKind {
    /// The definition writes the step out more than once under the same name.
    Repeat,
    /// The step runs in a loop body.
    Iteration,
    /// The step has `retries = N`.
    Retry,
}

/// A retry shown beside a repeat or loop attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryAttempt {
    pub attempt: u32,
    pub max_attempts: u32,
}

/// Which attempt a step row is, out of the most it can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepAttempt {
    pub attempt: u32,
    pub max_attempts: u32,
    pub kind: AttemptKind,
    /// Set when the row is a retry (`retry_count > 0`) of a repeat or loop attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryAttempt>,
}

impl StepAttempt {
    /// The attempt alone: `"2/3"`.
    pub fn base_label(&self) -> String {
        format!("{}/{}", self.attempt, self.max_attempts)
    }

    /// The retry part of a retried row, with its separator: `" · retry 2/2"`.
    pub fn retry_suffix(&self) -> Option<String> {
        self.retry
            .map(|r| format!(" · retry {}/{}", r.attempt, r.max_attempts))
    }

    /// Compact label: `"2/3"`, or `"1/2 · retry 2/2"` for a retried row.
    pub fn short_label(&self) -> String {
        let mut s = self.base_label();
        if let Some(suffix) = self.retry_suffix() {
            s.push_str(&suffix);
        }
        s
    }

    /// Long label: `"attempt 2 of up to 3"`, or `"attempt 1 of up to 2, retry 2 of 2"`.
    pub fn label(&self) -> String {
        let mut s = format!("attempt {} of up to {}", self.attempt, self.max_attempts);
        if let Some(r) = self.retry {
            s.push_str(&format!(", retry {} of {}", r.attempt, r.max_attempts));
        }
        s
    }
}

/// What the definition says about one row step name.
#[derive(Debug, Default, Clone, Copy)]
struct NameInfo {
    /// Number of definition nodes that produce rows with this name.
    occurrences: u32,
    /// Largest `retries` over those nodes.
    retries: u32,
    /// Innermost enclosing loop's `max_iterations` (largest over the nodes).
    max_iterations: Option<u32>,
}

impl NameInfo {
    fn add(&mut self, retries: u32, loop_max: Option<u32>) {
        self.occurrences += 1;
        self.retries = self.retries.max(retries);
        self.max_iterations = match (self.max_iterations, loop_max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
}

/// Walk the definition, keyed by the step name its rows carry.
fn collect_names(def: &WorkflowDef) -> HashMap<String, NameInfo> {
    fn walk(nodes: &[WorkflowNode], loop_max: Option<u32>, out: &mut HashMap<String, NameInfo>) {
        for node in nodes {
            match node {
                WorkflowNode::Script(n) => out
                    .entry(n.name.clone())
                    .or_default()
                    .add(n.retries, loop_max),
                WorkflowNode::Call(n) => out
                    .entry(n.agent.label().to_string())
                    .or_default()
                    .add(n.retries, loop_max),
                WorkflowNode::CallWorkflow(n) => out
                    .entry(format!("workflow:{}", n.workflow))
                    .or_default()
                    .add(n.retries, loop_max),
                WorkflowNode::Gate(n) => out.entry(n.name.clone()).or_default().add(0, loop_max),
                WorkflowNode::Parallel(n) => {
                    for (i, agent) in n.calls.iter().enumerate() {
                        let retries = n.call_retries.get(&i.to_string()).copied().unwrap_or(0);
                        out.entry(agent.label().to_string())
                            .or_default()
                            .add(retries, loop_max);
                    }
                }
                // A foreach fans out child runs; its own row isn't a repeat.
                WorkflowNode::ForEach(n) => out.entry(n.name.clone()).or_default().add(0, loop_max),
                WorkflowNode::While(n) => walk(&n.body, Some(n.max_iterations), out),
                WorkflowNode::DoWhile(n) => walk(&n.body, Some(n.max_iterations), out),
                // A DSL `stop` records no step row.
                WorkflowNode::Stop(_) => {}
                WorkflowNode::If(_)
                | WorkflowNode::Unless(_)
                | WorkflowNode::Do(_)
                | WorkflowNode::Always(_) => {
                    if let Some(body) = node.body() {
                        walk(body, loop_max, out);
                    }
                }
            }
        }
    }
    let mut out = HashMap::new();
    walk(&def.body, None, &mut out);
    walk(&def.always, None, &mut out);
    out
}

fn to_u32(v: i64) -> u32 {
    u32::try_from(v.max(0)).unwrap_or(u32::MAX)
}

/// Label each of `steps` (one run's rows) with its attempt, from the run's definition.
///
/// Returns a map from step id to attempt. Rows whose step can run only once are absent.
/// Rows are assumed to belong to one run; pass each run's rows with its own definition.
pub fn compute_step_attempts<'a, I>(def: &WorkflowDef, steps: I) -> HashMap<String, StepAttempt>
where
    I: IntoIterator<Item = &'a WorkflowRunStep> + Clone,
{
    let names = collect_names(def);

    // Distinct positions per (name, iteration), sorted, for written-out repeats. Counting
    // positions rather than rows keeps a retry or a resumed re-run (same position) from
    // advancing the count.
    let mut positions: HashMap<(&str, i64), BTreeSet<i64>> = HashMap::new();
    for s in steps.clone() {
        if names
            .get(&s.step_name)
            .is_some_and(|info| info.occurrences > 1)
        {
            positions
                .entry((s.step_name.as_str(), s.iteration))
                .or_default()
                .insert(s.position);
        }
    }

    let mut out = HashMap::new();
    for s in steps {
        let Some(info) = names.get(&s.step_name) else {
            continue;
        };
        let retry = (info.retries > 0 && s.retry_count > 0).then(|| RetryAttempt {
            attempt: to_u32(s.retry_count).saturating_add(1),
            max_attempts: info.retries + 1,
        });
        let attempt = if info.occurrences > 1 {
            let seen = positions
                .get(&(s.step_name.as_str(), s.iteration))
                .map(|set| set.range(..=s.position).count())
                .unwrap_or(1);
            let x = u32::try_from(seen)
                .unwrap_or(u32::MAX)
                .clamp(1, info.occurrences);
            Some(StepAttempt {
                attempt: x,
                max_attempts: info.occurrences,
                kind: AttemptKind::Repeat,
                retry,
            })
        } else if let Some(max) = info.max_iterations.filter(|m| *m > 1) {
            Some(StepAttempt {
                attempt: to_u32(s.iteration).saturating_add(1),
                max_attempts: max,
                kind: AttemptKind::Iteration,
                retry,
            })
        } else if info.retries > 0 {
            Some(StepAttempt {
                attempt: to_u32(s.retry_count).saturating_add(1),
                max_attempts: info.retries + 1,
                kind: AttemptKind::Retry,
                retry: None,
            })
        } else {
            None
        };
        if let Some(a) = attempt {
            out.insert(s.id.clone(), a);
        }
    }
    out
}

/// The run's recorded `definition_snapshot` JSON, if it has one. Cheap: no parsing, so a
/// caller holding a lock can read it, release the lock, then label with
/// [`step_attempts_from_snapshot`].
pub fn run_definition_snapshot(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT definition_snapshot FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Parse a run's snapshot, or `None` when it doesn't parse.
fn parse_definition(run_id: &str, snapshot: &str) -> Option<WorkflowDef> {
    match serde_json::from_str::<WorkflowDef>(snapshot) {
        Ok(def) => Some(def),
        Err(e) => {
            tracing::debug!(
                "run {run_id}: definition_snapshot doesn't parse, no attempt labels: {e}"
            );
            None
        }
    }
}

/// Label `run_id`'s rows from its snapshot JSON (see [`run_definition_snapshot`]). A snapshot
/// that doesn't parse gives no labels. Needs no connection, so it can run outside a DB lock.
pub fn step_attempts_from_snapshot(
    run_id: &str,
    snapshot: &str,
    steps: &[WorkflowRunStep],
) -> HashMap<String, StepAttempt> {
    match parse_definition(run_id, snapshot) {
        Some(def) => {
            compute_step_attempts(&def, steps.iter().filter(|s| s.workflow_run_id == run_id))
        }
        None => HashMap::new(),
    }
}

/// The run's recorded definition, or `None` when it has none or it doesn't parse.
pub(crate) fn load_run_definition(conn: &Connection, run_id: &str) -> Result<Option<WorkflowDef>> {
    Ok(run_definition_snapshot(conn, run_id)?.and_then(|snap| parse_definition(run_id, &snap)))
}

/// Attempt labels for already-loaded rows of `run_id`, from the run's `definition_snapshot`.
/// A run without a snapshot, or with one that doesn't parse, gets an empty map.
pub fn step_attempts_for_steps(
    conn: &Connection,
    run_id: &str,
    steps: &[WorkflowRunStep],
) -> Result<HashMap<String, StepAttempt>> {
    let Some(def) = load_run_definition(conn, run_id)? else {
        return Ok(HashMap::new());
    };
    Ok(compute_step_attempts(
        &def,
        steps.iter().filter(|s| s.workflow_run_id == run_id),
    ))
}

/// [`step_attempts_for_steps`] for surfaces that must not fail on a broken lookup: logs a
/// warning naming the run and returns no labels. Every surface goes through here so the
/// failure policy is set in one place.
pub fn step_attempts_or_empty(
    conn: &Connection,
    run_id: &str,
    steps: &[WorkflowRunStep],
) -> HashMap<String, StepAttempt> {
    step_attempts_for_steps(conn, run_id, steps).unwrap_or_else(|e| {
        tracing::warn!("run {run_id}: step attempt labels failed: {e}");
        HashMap::new()
    })
}

/// Attempt labels for every step row of `run_id`, keyed by step id.
pub fn step_attempts_for_run(
    conn: &Connection,
    run_id: &str,
) -> Result<HashMap<String, StepAttempt>> {
    let Some(def) = load_run_definition(conn, run_id)? else {
        return Ok(HashMap::new());
    };
    let steps = crate::workflow::get_workflow_steps(conn, run_id)?;
    Ok(compute_step_attempts(&def, &steps))
}

/// [`step_attempts_for_run`] with the failure policy of [`step_attempts_or_empty`]: logs a
/// warning naming the run and returns no labels.
pub fn step_attempts_for_run_or_empty(
    conn: &Connection,
    run_id: &str,
) -> HashMap<String, StepAttempt> {
    step_attempts_for_run(conn, run_id).unwrap_or_else(|e| {
        tracing::warn!("run {run_id}: step attempt labels failed: {e}");
        HashMap::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use runkon_flow::dsl::parse_workflow_str;
    use runkon_flow::status::WorkflowStepStatus;

    const VERIFY_WF: &str = r#"
workflow verify {
  meta {
    description = "verify"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  script verify {
    run = "verify.sh"
  }
  if verify.has_failures {
    call fix-verify {
      retries = 1
    }
    script fmt-fix-pre-reverify {
      run = "fmt.sh"
    }
    script verify {
      run = "verify.sh"
    }
    if verify.has_failures {
      script verify-progress {
        run = "progress.sh"
      }
      if verify-progress.failures_shrank {
        call fix-verify {
          retries = 1
        }
        script verify {
          run = "verify.sh"
        }
      }
    }
  }
}
"#;

    fn def(src: &str) -> WorkflowDef {
        parse_workflow_str(src, "test.wf").expect("test workflow parses")
    }

    fn row(id: &str, run: &str, name: &str, position: i64) -> WorkflowRunStep {
        WorkflowRunStep {
            id: id.into(),
            workflow_run_id: run.into(),
            step_name: name.into(),
            role: "actor".into(),
            status: WorkflowStepStatus::Completed,
            position,
            ..Default::default()
        }
    }

    fn short(map: &HashMap<String, StepAttempt>, id: &str) -> Option<String> {
        map.get(id).map(StepAttempt::short_label)
    }

    fn verify_rows(run: &str) -> Vec<WorkflowRunStep> {
        vec![
            row("v1", run, "verify", 0),
            row("f1", run, "fix-verify", 1),
            row("fmt", run, "fmt-fix-pre-reverify", 2),
            row("v2", run, "verify", 3),
            row("p", run, "verify-progress", 4),
            row("f2", run, "fix-verify", 5),
            row("v3", run, "verify", 6),
        ]
    }

    #[test]
    fn written_out_repeats_count_up_to_the_definition() {
        let m = compute_step_attempts(&def(VERIFY_WF), &verify_rows("r"));
        assert_eq!(short(&m, "v1").as_deref(), Some("1/3"));
        assert_eq!(short(&m, "v2").as_deref(), Some("2/3"));
        assert_eq!(short(&m, "v3").as_deref(), Some("3/3"));
        assert_eq!(short(&m, "f1").as_deref(), Some("1/2"));
        assert_eq!(short(&m, "f2").as_deref(), Some("2/2"));
        assert_eq!(m["v2"].kind, AttemptKind::Repeat);
        assert_eq!(m["v2"].label(), "attempt 2 of up to 3");
        assert!(!m.contains_key("fmt"), "run-once step has no label");
        assert!(!m.contains_key("p"), "run-once step has no label");
    }

    #[test]
    fn run_that_stops_early_ends_below_the_maximum() {
        let rows: Vec<_> = verify_rows("r").into_iter().take(4).collect();
        let m = compute_step_attempts(&def(VERIFY_WF), &rows);
        assert_eq!(short(&m, "v1").as_deref(), Some("1/3"));
        assert_eq!(short(&m, "v2").as_deref(), Some("2/3"));
    }

    #[test]
    fn retry_inside_a_repeat_is_secondary_and_does_not_advance_the_count() {
        let mut rows = verify_rows("r");
        let mut retried = row("f1b", "r", "fix-verify", 1);
        retried.retry_count = 1;
        rows.insert(2, retried);
        let m = compute_step_attempts(&def(VERIFY_WF), &rows);
        assert_eq!(short(&m, "f1").as_deref(), Some("1/2"));
        assert_eq!(short(&m, "f1b").as_deref(), Some("1/2 · retry 2/2"));
        assert_eq!(m["f1b"].label(), "attempt 1 of up to 2, retry 2 of 2");
        assert_eq!(short(&m, "f2").as_deref(), Some("2/2"));
    }

    #[test]
    fn resumed_rerun_at_the_same_position_does_not_advance_the_count() {
        let mut rows = verify_rows("r");
        rows.insert(4, row("v2-resumed", "r", "verify", 3));
        let m = compute_step_attempts(&def(VERIFY_WF), &rows);
        assert_eq!(short(&m, "v2").as_deref(), Some("2/3"));
        assert_eq!(short(&m, "v2-resumed").as_deref(), Some("2/3"));
        assert_eq!(short(&m, "v3").as_deref(), Some("3/3"));
    }

    #[test]
    fn loop_iterations_count_up_to_max_iterations() {
        let d = def(r#"
workflow loop {
  meta {
    description = "loop"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  do {
    max_iterations = 5
    call review
  } while review.has_issues
  call finish
}
"#);
        let rows: Vec<_> = (0..3)
            .map(|i| {
                let mut r = row(&format!("i{i}"), "r", "review", i);
                r.iteration = i;
                r
            })
            .chain([row("fin", "r", "finish", 3)])
            .collect();
        let m = compute_step_attempts(&d, &rows);
        assert_eq!(short(&m, "i0").as_deref(), Some("1/5"));
        assert_eq!(short(&m, "i1").as_deref(), Some("2/5"));
        assert_eq!(short(&m, "i2").as_deref(), Some("3/5"));
        assert_eq!(m["i2"].kind, AttemptKind::Iteration);
        assert!(!m.contains_key("fin"));
    }

    #[test]
    fn retries_count_up_to_retries_plus_one() {
        let d = def(r#"
workflow retry {
  meta {
    description = "retry"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  script build {
    run     = "build.sh"
    retries = 2
  }
}
"#);
        let first = row("a", "r", "build", 0);
        let mut second = row("b", "r", "build", 0);
        second.retry_count = 1;
        let m = compute_step_attempts(&d, &[first, second]);
        assert_eq!(short(&m, "a").as_deref(), Some("1/3"));
        assert_eq!(short(&m, "b").as_deref(), Some("2/3"));
        assert_eq!(m["b"].kind, AttemptKind::Retry);
        assert_eq!(m["b"].retry, None);
    }

    #[test]
    fn child_workflow_is_counted_separately_from_its_caller() {
        let parent = def(r#"
workflow parent {
  meta {
    description = "parent"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  script verify {
    run = "verify.sh"
  }
  call workflow verify
}
"#);
        let parent_rows = vec![
            row("pv", "parent", "verify", 0),
            row("pw", "parent", "workflow:verify", 1),
        ];
        let pm = compute_step_attempts(&parent, &parent_rows);
        assert!(
            pm.is_empty(),
            "parent's verify and workflow:verify run once"
        );

        let cm = compute_step_attempts(&def(VERIFY_WF), &verify_rows("child"));
        assert_eq!(short(&cm, "v1").as_deref(), Some("1/3"));
        assert_eq!(short(&cm, "v3").as_deref(), Some("3/3"));
    }

    fn insert_run(conn: &Connection, id: &str, parent: Option<&str>, snapshot: Option<&str>) {
        let agent = crate::agent::AgentManager::new(conn)
            .create_run(None, "workflow", None)
            .unwrap();
        conn.execute(
            "INSERT INTO workflow_runs \
             (id, workflow_name, parent_run_id, status, dry_run, trigger, started_at, \
              parent_workflow_run_id, definition_snapshot) \
             VALUES (:id, 'wf', :agent, 'running', 0, 'manual', '2025-01-01T00:00:00Z', \
                     :parent, :snap)",
            named_params! {
                ":id": id, ":agent": agent.id, ":parent": parent, ":snap": snapshot,
            },
        )
        .unwrap();
    }

    fn insert_step(conn: &Connection, id: &str, run: &str, name: &str, position: i64) {
        conn.execute(
            "INSERT INTO workflow_run_steps \
             (id, workflow_run_id, step_name, role, position, status, iteration) \
             VALUES (:id, :run, :name, 'actor', :pos, 'completed', 0)",
            named_params! { ":id": id, ":run": run, ":name": name, ":pos": position },
        )
        .unwrap();
    }

    #[test]
    fn step_attempts_for_run_reads_each_runs_own_snapshot() {
        let conn = crate::test_helpers::create_test_conn();
        let parent_def = r#"
workflow parent {
  meta {
    description = "parent"
    trigger     = "manual"
    targets     = ["worktree"]
  }
  script verify {
    run = "verify.sh"
  }
  call workflow verify
}
"#;
        let parent_snap = serde_json::to_string(&def(parent_def)).unwrap();
        let child_snap = serde_json::to_string(&def(VERIFY_WF)).unwrap();
        insert_run(&conn, "parent", None, Some(&parent_snap));
        insert_run(&conn, "child", Some("parent"), Some(&child_snap));
        insert_step(&conn, "pv", "parent", "verify", 0);
        insert_step(&conn, "pw", "parent", "workflow:verify", 1);
        for (id, name, pos) in [
            ("cv1", "verify", 0),
            ("cf1", "fix-verify", 1),
            ("cv2", "verify", 3),
        ] {
            insert_step(&conn, id, "child", name, pos);
        }

        let pm = step_attempts_for_run(&conn, "parent").unwrap();
        assert!(pm.is_empty());
        let cm = step_attempts_for_run(&conn, "child").unwrap();
        assert_eq!(short(&cm, "cv1").as_deref(), Some("1/3"));
        assert_eq!(short(&cm, "cv2").as_deref(), Some("2/3"));
        assert_eq!(short(&cm, "cf1").as_deref(), Some("1/2"));
    }

    #[test]
    fn missing_or_bad_snapshot_gives_no_labels() {
        let conn = crate::test_helpers::create_test_conn();
        insert_run(&conn, "none", None, None);
        insert_run(&conn, "bad", None, Some("{not json"));
        insert_step(&conn, "a", "none", "verify", 0);
        insert_step(&conn, "b", "none", "verify", 1);
        insert_step(&conn, "c", "bad", "verify", 0);
        assert!(step_attempts_for_run(&conn, "none").unwrap().is_empty());
        assert!(step_attempts_for_run(&conn, "bad").unwrap().is_empty());
        assert!(step_attempts_for_run(&conn, "missing").unwrap().is_empty());
    }

    #[test]
    fn from_snapshot_labels_only_the_runs_own_rows_and_tolerates_a_bad_snapshot() {
        let snapshot = serde_json::to_string(&def(VERIFY_WF)).unwrap();
        let mut rows = verify_rows("r");
        rows.push(row("other", "elsewhere", "verify", 0));
        let m = step_attempts_from_snapshot("r", &snapshot, &rows);
        assert_eq!(short(&m, "v3").as_deref(), Some("3/3"));
        assert!(
            !m.contains_key("other"),
            "another run's row is not labelled"
        );
        assert!(step_attempts_from_snapshot("r", "{not json", &rows).is_empty());
    }

    #[test]
    fn or_empty_matches_the_labels_and_is_empty_without_a_snapshot() {
        let conn = crate::test_helpers::create_test_conn();
        let snapshot = serde_json::to_string(&def(VERIFY_WF)).unwrap();
        insert_run(&conn, "r", None, Some(&snapshot));
        insert_run(&conn, "none", None, None);
        let rows = verify_rows("r");
        assert_eq!(
            step_attempts_or_empty(&conn, "r", &rows),
            step_attempts_for_steps(&conn, "r", &rows).unwrap()
        );
        assert!(step_attempts_or_empty(&conn, "none", &verify_rows("none")).is_empty());
    }

    #[test]
    fn label_parts_compose_the_short_label() {
        let a = StepAttempt {
            attempt: 1,
            max_attempts: 2,
            kind: AttemptKind::Repeat,
            retry: Some(RetryAttempt {
                attempt: 2,
                max_attempts: 2,
            }),
        };
        assert_eq!(a.base_label(), "1/2");
        assert_eq!(a.retry_suffix().as_deref(), Some(" · retry 2/2"));
        assert_eq!(a.short_label(), "1/2 · retry 2/2");
        let plain = StepAttempt { retry: None, ..a };
        assert_eq!(plain.retry_suffix(), None);
        assert_eq!(plain.short_label(), "1/2");
    }
}

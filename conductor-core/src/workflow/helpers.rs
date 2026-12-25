use runkon_flow::dsl::QUALITY_GATE_TYPE;

use super::constants::TERMINAL_RUN_STATUSES_SQL;
use super::{GateKind, WaitingOn};

/// Whether a step is a gate. Rows written before runkon-flow 0.8.0 (conductor
/// < 0.18.0) have NULL `gate_type`, so a `gate` role also counts. Quality gates complete immediately and
/// never wait, so they are excluded when the type is unset.
///
/// Rust counterpart of [`gate_step_sql`]; keep the two in sync.
pub fn is_gate_step(step: &super::WorkflowRunStep) -> bool {
    step.gate_type.is_some() || (step.role == "gate" && step.step_name != QUALITY_GATE_TYPE)
}

/// Whether a step is a gate that is currently waiting for approval.
pub fn is_waiting_gate(step: &super::WorkflowRunStep) -> bool {
    step.status == super::WorkflowStepStatus::Waiting && is_gate_step(step)
}

/// The step's gate type, falling back to the step name (the DSL guarantees they
/// match) when `gate_type` was never recorded (rows written before runkon-flow
/// 0.8.0 / conductor 0.18.0).
pub fn gate_type_or_name(step: &super::WorkflowRunStep) -> &str {
    step.gate_type.as_deref().unwrap_or(step.step_name.as_str())
}

/// SQL predicate matching gate rows for a `workflow_run_steps` table aliased as
/// `alias`. SQL counterpart of [`is_gate_step`].
pub(crate) fn gate_step_sql(alias: &str) -> String {
    format!(
        "({alias}.gate_type IS NOT NULL OR ({alias}.role = 'gate' AND {alias}.step_name != '{QUALITY_GATE_TYPE}'))"
    )
}

// ── The shared gate predicates (#3925) ──────────────────────────────────────
//
// Two questions about a gate, each answered in one place, as an SQL fragment and a Rust
// helper that stay in sync (the tests run both against the same rows):
//
// - **Waits for a person** ([`waits_for_person_sql`], [`waits_for_person`]): a person gate
//   that is `waiting`, has no answer and is in a run that hasn't ended. Used by
//   `waiting_gates_in_tree` (and so `workflow wait`, `open_gates`, the queue's gated state),
//   the wait model's `GateSource` and notify's `gate.waiting` (`list_person_waiting_gates`).
// - **Can still take an answer** ([`takes_answer_sql`], [`takes_answer`]): a gate of any type
//   that is `running` or `waiting` and has no answer. Gate approve/reject, `answer_target`,
//   `find_waiting_gate(s)` use it, so a person can still approve a `pr_checks` gate by hand
//   to override CI. Callers that need a person's gate combine it with [`person_gate_sql`].
//
// `list_all_waiting_gate_steps` lists every `waiting` gate for `gate.pending_too_long` and
// the web's `WorkflowGateWaiting` event.

/// The gate types a person decides. The other types are decided by a resolver inside the
/// engine.
const PERSON_GATE_TYPES: [super::GateType; 2] =
    [super::GateType::HumanApproval, super::GateType::HumanReview];

/// Whether a step is a gate that a person decides: `human_approval` or `human_review`.
///
/// Rust counterpart of [`person_gate_sql`]; keep the two in sync.
pub fn is_person_gate(step: &super::WorkflowRunStep) -> bool {
    is_gate_step(step)
        && PERSON_GATE_TYPES.contains(&super::GateType::from(gate_type_or_name(step)))
}

/// SQL predicate matching gates that a person decides, for a `workflow_run_steps` table
/// aliased as `alias`. SQL counterpart of [`is_person_gate`].
pub(crate) fn person_gate_sql(alias: &str) -> String {
    let types = PERSON_GATE_TYPES
        .iter()
        .map(|t| format!("'{}'", t.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "({gate} AND COALESCE({alias}.gate_type, {alias}.step_name) IN ({types}))",
        gate = gate_step_sql(alias),
    )
}

/// Whether `step`, in a run with status `run_status`, waits for a person: a person gate that
/// is `waiting`, has no answer, in a run that hasn't ended.
///
/// Rust counterpart of [`waits_for_person_sql`]; keep the two in sync.
pub fn waits_for_person(
    step: &super::WorkflowRunStep,
    run_status: &super::WorkflowRunStatus,
) -> bool {
    is_person_gate(step)
        && step.status == super::WorkflowStepStatus::Waiting
        && step.gate_approved_at.is_none()
        && !run_status.is_terminal()
}

/// SQL predicate matching gates that wait for a person, for a `workflow_run_steps` table
/// aliased as `step_alias` joined to its `workflow_runs` row aliased as `run_alias`. SQL
/// counterpart of [`waits_for_person`].
pub(crate) fn waits_for_person_sql(step_alias: &str, run_alias: &str) -> String {
    format!(
        "({person} AND {step_alias}.status = 'waiting' AND {step_alias}.gate_approved_at IS NULL \
          AND {run_alias}.status NOT IN ({TERMINAL_RUN_STATUSES_SQL}))",
        person = person_gate_sql(step_alias),
    )
}

/// Whether `step` is a gate that can still take an answer: any gate type, `running` or
/// `waiting`, with no answer.
///
/// Rust counterpart of [`takes_answer_sql`]; keep the two in sync.
pub fn takes_answer(step: &super::WorkflowRunStep) -> bool {
    is_gate_step(step)
        && step.gate_approved_at.is_none()
        && matches!(
            step.status,
            super::WorkflowStepStatus::Running | super::WorkflowStepStatus::Waiting
        )
}

/// SQL predicate matching the gates that can still take an answer, for a `workflow_run_steps`
/// table aliased as `alias`. SQL counterpart of [`takes_answer`].
pub(crate) fn takes_answer_sql(alias: &str) -> String {
    format!(
        "({gate} AND {alias}.gate_approved_at IS NULL AND {alias}.status IN ('running', 'waiting'))",
        gate = gate_step_sql(alias),
    )
}

/// Fill a missing `gate_type` from the step name (the DSL guarantees they match).
pub(crate) fn backfill_gate_type(mut step: super::WorkflowRunStep) -> super::WorkflowRunStep {
    if step.gate_type.is_none() && is_gate_step(&step) {
        step.gate_type = Some(gate_type_or_name(&step).to_string());
    }
    step
}

/// Parse a gate timeout string (e.g. `"1h"`, `"30m"`) into seconds.
///
/// Wraps `runkon_flow::dsl::parse_duration_str` so callers outside the bridge
/// layer do not import runkon-flow directly.
pub(crate) fn parse_gate_timeout_secs(s: &str) -> Option<i64> {
    match runkon_flow::dsl::parse_duration_str(s) {
        Ok(n) => i64::try_from(n).ok(),
        Err(_) => None,
    }
}

/// Format a list of gate selections into a human-readable context string.
pub(crate) fn format_gate_selection_context(items: &[String]) -> String {
    let mut out = String::from("User selected the following items:\n");
    for item in items {
        out.push_str("- ");
        out.push_str(item);
        out.push('\n');
    }
    out
}

/// Serialize an optional slice of gate selection strings to a JSON string.
///
/// Returns `Ok(None)` when `selections` is `None`, `Ok(Some(json))` on success,
/// or `Err(ConductorError::Workflow(...))` if serialization fails (should never
/// happen for `Vec<String>` but we propagate rather than panic).
pub(crate) fn serialize_gate_selections(
    selections: Option<&[String]>,
) -> crate::error::Result<Option<String>> {
    match selections {
        None => Ok(None),
        Some(s) => serde_json::to_string(s).map(Some).map_err(|e| {
            crate::error::ConductorError::Workflow(format!(
                "gate selections serialization failed: {e}"
            ))
        }),
    }
}

/// Parse a gate's stored `gate_options` JSON blob into a list of option strings.
///
/// The stored format is a JSON array of objects with a `"value"` key:
/// `[{"value": "opt1"}, {"value": "opt2"}]`
pub fn parse_gate_options(json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<serde_json::Value>>(json)
        .ok()
        .map(|arr| {
            arr.into_iter()
                .filter_map(|v| v.get("value").and_then(|s| s.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// One-line description of what a `waiting` run waits on, plus the gate's prompt (if any).
/// The text is the one conductor 0.33 printed for the same gate. The match is exhaustive so a
/// new `WaitingOn` case fails to compile here instead of going unshown.
pub fn format_waiting_on(waiting_on: &WaitingOn) -> (String, Option<String>) {
    fn with_options(base: String, options: &[String]) -> String {
        if options.is_empty() {
            base
        } else {
            format!("{base} (options: {})", options.join(", "))
        }
    }
    let wait = match waiting_on {
        WaitingOn::Person(wait) | WaitingOn::Automatic(wait) => wait,
        WaitingOn::Resource { pool, step, .. } => {
            return (format!("pool '{pool}' (step '{step}')"), None)
        }
        WaitingOn::Paused {
            by,
            reason,
            step,
            since,
            ..
        } => {
            let why = reason
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            return (
                format!("paused by {by} since {since}, before step '{step}'{why}"),
                None,
            );
        }
    };
    let gate_name = &wait.gate_name;
    match &wait.kind {
        GateKind::PrApproval => (
            format!(
                "pr_approval gate '{gate_name}' ({} approval(s) needed)",
                wait.approvals_needed.unwrap_or(1)
            ),
            None,
        ),
        GateKind::PrChecks => (format!("pr_checks gate '{gate_name}'"), None),
        kind @ (GateKind::HumanApproval
        | GateKind::HumanReview
        | GateKind::Quality
        | GateKind::Custom(_)) => (
            with_options(
                format!("{} gate '{gate_name}'", kind.as_str()),
                &wait.options,
            ),
            wait.prompt.clone(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{WorkflowRunStep, WorkflowStepStatus};

    fn step(name: &str, role: &str, gate_type: Option<&str>) -> WorkflowRunStep {
        WorkflowRunStep {
            step_name: name.into(),
            role: role.into(),
            gate_type: gate_type.map(String::from),
            ..Default::default()
        }
    }

    fn gate_wait(gate_name: &str, kind: GateKind) -> crate::workflow::GateWait {
        crate::workflow::GateWait {
            run_id: "run1".into(),
            step_id: None,
            gate_name: gate_name.into(),
            kind,
            prompt: None,
            options: vec![],
            approvals_needed: None,
            since: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn format_waiting_on_gate_and_pr_approval() {
        let (line, prompt) = format_waiting_on(&WaitingOn::Person(crate::workflow::GateWait {
            prompt: Some("go?".into()),
            options: vec!["yes".into(), "no".into()],
            ..gate_wait("ack", GateKind::Custom("slack_ack".into()))
        }));
        assert_eq!(line, "slack_ack gate 'ack' (options: yes, no)");
        assert_eq!(prompt.as_deref(), Some("go?"));
        let (line, prompt) = format_waiting_on(&WaitingOn::Automatic(crate::workflow::GateWait {
            approvals_needed: Some(2),
            ..gate_wait("pr", GateKind::PrApproval)
        }));
        assert_eq!(line, "pr_approval gate 'pr' (2 approval(s) needed)");
        assert!(prompt.is_none());
        let (line, _) =
            format_waiting_on(&WaitingOn::Automatic(gate_wait("ci", GateKind::PrChecks)));
        assert_eq!(line, "pr_checks gate 'ci'");
        let (line, _) = format_waiting_on(&WaitingOn::Person(gate_wait(
            "plan-review",
            GateKind::HumanReview,
        )));
        assert_eq!(line, "human_review gate 'plan-review'");
        let (line, prompt) = format_waiting_on(&WaitingOn::Resource {
            run_id: "run1".into(),
            pool: "merge".into(),
            step: "merge".into(),
            since: String::new(),
        });
        assert_eq!(line, "pool 'merge' (step 'merge')");
        assert!(prompt.is_none());
        let (line, prompt) = format_waiting_on(&WaitingOn::Paused {
            run_id: "run1".into(),
            by: "devin".into(),
            reason: Some("an upgrade".into()),
            step: "review".into(),
            since: "2026-12-24T10:00:00Z".into(),
        });
        assert_eq!(
            line,
            "paused by devin since 2026-12-24T10:00:00Z, before step 'review': an upgrade"
        );
        assert!(prompt.is_none());
    }

    #[test]
    fn is_gate_step_cases() {
        assert!(is_gate_step(&step("a", "reviewer", Some("human_approval"))));
        assert!(is_gate_step(&step("human_approval", "gate", None)));
        assert!(!is_gate_step(&step("quality_gate", "gate", None)));
        assert!(!is_gate_step(&step("x", "actor", None)));
    }

    #[test]
    fn backfill_gate_type_cases() {
        let b = backfill_gate_type(step("human_approval", "gate", None));
        assert_eq!(b.gate_type.as_deref(), Some("human_approval"));
        let b = backfill_gate_type(step("n", "gate", Some("human_review")));
        assert_eq!(b.gate_type.as_deref(), Some("human_review"));
        assert_eq!(
            backfill_gate_type(step("quality_gate", "gate", None)).gate_type,
            None
        );
        assert_eq!(backfill_gate_type(step("x", "actor", None)).gate_type, None);
    }

    #[test]
    fn is_waiting_gate_requires_waiting_status() {
        let mut s = step("human_approval", "gate", None);
        s.status = WorkflowStepStatus::Waiting;
        assert!(is_waiting_gate(&s));
        s.status = WorkflowStepStatus::Completed;
        assert!(!is_waiting_gate(&s));
    }

    fn gate(gate_type: &str, status: WorkflowStepStatus, approved: bool) -> WorkflowRunStep {
        WorkflowRunStep {
            status,
            gate_approved_at: approved.then(|| "2026-12-16T10:00:00Z".to_string()),
            ..step(gate_type, "gate", Some(gate_type))
        }
    }

    #[test]
    fn is_person_gate_cases() {
        assert!(is_person_gate(&step("a", "gate", Some("human_approval"))));
        assert!(is_person_gate(&step("b", "gate", Some("human_review"))));
        // Rows from before gate_type was recorded fall back to the step name.
        assert!(is_person_gate(&step("human_review", "gate", None)));
        assert!(!is_person_gate(&step("ci", "gate", Some("pr_checks"))));
        assert!(!is_person_gate(&step("pr", "gate", Some("pr_approval"))));
        assert!(!is_person_gate(&step("quality_gate", "gate", None)));
        assert!(!is_person_gate(&step("human_review", "actor", None)));
    }

    #[test]
    fn waits_for_person_cases() {
        use crate::workflow::WorkflowRunStatus as R;
        use WorkflowStepStatus as S;
        let waiting = gate("human_review", S::Waiting, false);
        assert!(waits_for_person(&waiting, &R::Running));
        assert!(waits_for_person(&waiting, &R::Waiting));
        for ended in [R::Completed, R::Failed, R::Cancelled, R::Stopped] {
            assert!(!waits_for_person(&waiting, &ended), "{ended:?}");
        }
        let running = R::Running;
        assert!(!waits_for_person(
            &gate("human_review", S::Running, false),
            &running
        ));
        assert!(!waits_for_person(
            &gate("human_review", S::Waiting, true),
            &running
        ));
        assert!(!waits_for_person(
            &gate("pr_checks", S::Waiting, false),
            &running
        ));
    }

    #[test]
    fn takes_answer_cases() {
        use WorkflowStepStatus as S;
        assert!(takes_answer(&gate("human_review", S::Waiting, false)));
        assert!(takes_answer(&gate("human_approval", S::Running, false)));
        // Any gate type: a person can approve a pr_checks gate by hand to override CI.
        assert!(takes_answer(&gate("pr_checks", S::Waiting, false)));
        assert!(!takes_answer(&gate("human_review", S::Waiting, true)));
        assert!(!takes_answer(&gate("human_review", S::Completed, false)));
        assert!(!takes_answer(&step("x", "actor", None)));
    }

    /// Each SQL fragment gives the same answer as its Rust helper on the same rows.
    #[test]
    fn sql_predicates_match_their_rust_helpers() {
        use crate::test_helpers::{create_test_conn, insert_test_wf_run, insert_test_wf_step};
        let conn = create_test_conn();
        let runs = [
            ("run-live", "running"),
            ("run-waiting", "waiting"),
            ("run-done", "completed"),
            ("run-cancelled", "cancelled"),
        ];
        // (name, role, gate_type, status, approved)
        let steps = [
            (
                "human_review",
                "gate",
                Some("human_review"),
                "waiting",
                false,
            ),
            ("plan", "gate", Some("human_approval"), "running", false),
            ("answered", "gate", Some("human_review"), "waiting", true),
            ("human_approval", "gate", None, "waiting", false),
            ("ci", "gate", Some("pr_checks"), "waiting", false),
            ("pr", "gate", Some("pr_approval"), "running", false),
            ("quality_gate", "gate", None, "waiting", false),
            ("done", "gate", Some("human_review"), "completed", false),
            ("work", "actor", None, "running", false),
        ];
        let mut ids = Vec::new();
        for (run_id, run_status) in runs {
            insert_test_wf_run(&conn, run_id, "wf", run_status, None);
            for (i, (name, role, gate_type, status, approved)) in steps.iter().enumerate() {
                let id = format!("{run_id}-{name}");
                insert_test_wf_step(
                    &conn,
                    &id,
                    run_id,
                    name,
                    role,
                    status,
                    i as i64,
                    "2026-12-16T10:00:00Z",
                    None,
                    None,
                );
                conn.execute(
                    "UPDATE workflow_run_steps SET gate_type = ?2, \
                     gate_approved_at = CASE WHEN ?3 THEN '2026-12-16T11:00:00Z' END WHERE id = ?1",
                    rusqlite::params![id, gate_type, approved],
                )
                .unwrap();
                ids.push(id);
            }
        }
        let sql = format!(
            "SELECT {person}, {waits}, {takes} FROM workflow_run_steps s \
             JOIN workflow_runs r ON r.id = s.workflow_run_id WHERE s.id = ?1",
            person = person_gate_sql("s"),
            waits = waits_for_person_sql("s", "r"),
            takes = takes_answer_sql("s"),
        );
        let mut seen = [false; 3];
        for id in &ids {
            let (person, waits, takes): (bool, bool, bool) = conn
                .query_row(&sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap();
            let step = crate::workflow::get_step_by_id(&conn, id).unwrap().unwrap();
            let run = crate::workflow::get_workflow_run(&conn, &step.workflow_run_id)
                .unwrap()
                .unwrap();
            assert_eq!(person, is_person_gate(&step), "person gate: {id}");
            assert_eq!(waits, waits_for_person(&step, &run.status), "waits: {id}");
            assert_eq!(takes, takes_answer(&step), "takes answer: {id}");
            seen[0] |= person;
            seen[1] |= waits;
            seen[2] |= takes;
        }
        assert_eq!(seen, [true; 3], "every predicate matched some row");
    }

    #[test]
    fn gate_type_or_name_falls_back_to_name() {
        assert_eq!(gate_type_or_name(&step("n", "gate", None)), "n");
        assert_eq!(gate_type_or_name(&step("n", "gate", Some("t"))), "t");
    }

    #[test]
    fn parse_gate_options_valid_array_returns_values() {
        let json = r#"[{"value": "opt1"}, {"value": "opt2"}, {"value": "opt3"}]"#;
        let result = parse_gate_options(json);
        assert_eq!(result, vec!["opt1", "opt2", "opt3"]);
    }

    #[test]
    fn parse_gate_options_invalid_json_returns_empty() {
        let result = parse_gate_options("not valid json at all");
        assert!(result.is_empty(), "invalid JSON should yield empty Vec");
    }

    #[test]
    fn parse_gate_options_drops_objects_missing_value_key() {
        let json = r#"[{"value": "keep"}, {"label": "no-value"}, {"value": "also-keep"}]"#;
        let result = parse_gate_options(json);
        assert_eq!(result, vec!["keep", "also-keep"]);
    }

    #[test]
    fn parse_gate_options_empty_array_returns_empty() {
        let result = parse_gate_options("[]");
        assert!(result.is_empty(), "empty array should yield empty Vec");
    }

    #[test]
    fn parse_gate_options_extra_fields_ignored() {
        let json = r#"[{"value": "a", "label": "A label", "extra": 42}]"#;
        let result = parse_gate_options(json);
        assert_eq!(result, vec!["a"]);
    }

    // ── format_gate_selection_context ────────────────────────────────────────

    #[test]
    fn format_gate_selection_context_empty_input() {
        let result = format_gate_selection_context(&[]);
        assert_eq!(result, "User selected the following items:\n");
    }

    #[test]
    fn format_gate_selection_context_single_item() {
        let result = format_gate_selection_context(&["alpha".to_string()]);
        assert_eq!(result, "User selected the following items:\n- alpha\n");
    }

    #[test]
    fn format_gate_selection_context_item_with_special_characters() {
        let result = format_gate_selection_context(&["say \"hello\"\nworld".to_string()]);
        assert_eq!(
            result,
            "User selected the following items:\n- say \"hello\"\nworld\n"
        );
    }

    #[test]
    fn format_gate_selection_context_multi_item_golden() {
        let items = vec!["foo".to_string(), "bar".to_string(), "baz qux".to_string()];
        let result = format_gate_selection_context(&items);
        assert_eq!(
            result,
            "User selected the following items:\n- foo\n- bar\n- baz qux\n"
        );
    }
}

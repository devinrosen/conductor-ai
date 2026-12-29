use std::sync::Arc;

use runkon_notify::DedupStore;

use super::*;
use crate::config::{hooks_as_runkon, HookConfig, NotificationConfig, WorkflowNotificationConfig};
use crate::notify::dedup::SqliteDedupStore;
use crate::notify::event::{build_synthetic_event, build_synthetic_for_pattern};
use crate::test_helpers::TestDb;
use crate::workflow::GateType;

fn config(enabled: bool, on_success: bool, on_failure: bool) -> NotificationConfig {
    NotificationConfig {
        enabled,
        workflows: Some(WorkflowNotificationConfig {
            on_success,
            on_failure,
            on_gate_human: true,
            on_gate_ci: false,
            on_gate_pr_review: true,
            on_stale: true,
        }),
        web_url: None,
        session_idle: Default::default(),
        idle_after_secs: 180,
        apns: None,
    }
}

fn open_test_db(path: &std::path::Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE notification_log (
            entity_id  TEXT NOT NULL,
            event_type TEXT NOT NULL,
            fired_at   TEXT NOT NULL,
            PRIMARY KEY (entity_id, event_type)
        );",
    )
    .unwrap();
    conn
}

// --- should_notify: master enabled guard ---

#[test]
fn should_notify_disabled_suppresses_success() {
    assert!(!should_notify(&config(false, true, true), true));
}

#[test]
fn should_notify_disabled_suppresses_failure() {
    assert!(!should_notify(&config(false, true, true), false));
}

// --- should_notify: per-event guards ---

#[test]
fn should_notify_on_success_false_suppresses_success() {
    assert!(!should_notify(&config(true, false, true), true));
}

#[test]
fn should_notify_on_success_false_allows_failure() {
    assert!(should_notify(&config(true, false, true), false));
}

#[test]
fn should_notify_on_failure_false_suppresses_failure() {
    assert!(!should_notify(&config(true, true, false), false));
}

#[test]
fn should_notify_on_failure_false_allows_success() {
    assert!(should_notify(&config(true, true, false), true));
}

#[test]
fn should_notify_all_enabled_passes_both() {
    assert!(should_notify(&config(true, true, true), true));
    assert!(should_notify(&config(true, true, true), false));
}

// --- notification_body: body-formatting branches ---

#[test]
fn notification_body_with_label() {
    assert_eq!(
        notification_body("my-workflow", Some("main")),
        "my-workflow on main"
    );
}

#[test]
fn notification_body_without_label() {
    assert_eq!(notification_body("my-workflow", None), "my-workflow");
}

// --- SqliteDedupStore ---

#[test]
fn dedup_store_first_claim_wins() {
    let tmp = TestDb::new();
    open_test_db(tmp.path()); // create schema
    let store = SqliteDedupStore::new(tmp.path().to_path_buf());
    assert!(store.try_claim("entity-1", "completed").unwrap());
}

#[test]
fn dedup_store_duplicate_returns_false() {
    let tmp = TestDb::new();
    open_test_db(tmp.path());
    let store = SqliteDedupStore::new(tmp.path().to_path_buf());
    assert!(store.try_claim("entity-1", "completed").unwrap());
    assert!(!store.try_claim("entity-1", "completed").unwrap());
}

#[test]
fn dedup_store_different_event_types_independent() {
    let tmp = TestDb::new();
    open_test_db(tmp.path());
    let store = SqliteDedupStore::new(tmp.path().to_path_buf());
    assert!(store.try_claim("entity-1", "completed").unwrap());
    assert!(store.try_claim("entity-1", "failed").unwrap());
}

#[test]
fn dedup_store_different_entities_independent() {
    let tmp = TestDb::new();
    open_test_db(tmp.path());
    let store = SqliteDedupStore::new(tmp.path().to_path_buf());
    assert!(store.try_claim("entity-1", "completed").unwrap());
    assert!(store.try_claim("entity-2", "completed").unwrap());
}

// --- HookConfig.to_runkon_hook_config() translation ---

#[test]
fn hook_config_translation_basic() {
    let hook = HookConfig {
        on: "workflow_run.*".into(),
        run: Some("echo hello".into()),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    assert_eq!(rk.on, "workflow_run.*");
    assert_eq!(rk.run.as_deref(), Some("echo hello"));
    assert!(rk.when_field_eq.is_none());
    assert!(rk.when_field_in.is_none());
    assert!(rk.when_field_glob.is_none());
    assert!(rk.when_field_gte.is_none());
    assert!(rk.when_field_lte.is_none());
}

#[test]
fn hook_config_translation_workflow_filter() {
    let hook = HookConfig {
        on: "*".into(),
        workflow: Some("my-workflow".into()),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    let eq = rk.when_field_eq.unwrap();
    assert_eq!(
        eq.get("workflow_name").map(String::as_str),
        Some("my-workflow")
    );
}

#[test]
fn hook_config_translation_repo_and_step_filters() {
    let hook = HookConfig {
        on: "*".into(),
        repo: Some("my-repo".into()),
        step: Some("deploy".into()),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    let in_map = rk.when_field_in.unwrap();
    assert_eq!(
        in_map.get("repo_slug").map(|v| v.as_slice()),
        Some(["my-repo".to_string()].as_slice())
    );
    assert_eq!(
        in_map.get("step_name").map(|v| v.as_slice()),
        Some(["deploy".to_string()].as_slice())
    );
}

#[test]
fn hook_config_translation_branch_glob() {
    let hook = HookConfig {
        on: "*".into(),
        branch: Some("release/*".into()),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    let glob = rk.when_field_glob.unwrap();
    assert_eq!(glob.get("branch").map(String::as_str), Some("release/*"));
}

#[test]
fn hook_config_translation_threshold_multiple() {
    let hook = HookConfig {
        on: "workflow_run.cost_spike".into(),
        threshold_multiple: Some(3.0),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    let gte = rk.when_field_gte.unwrap();
    assert_eq!(gte.get("multiple").copied(), Some(3.0));
}

#[test]
fn hook_config_translation_gate_pending_ms() {
    let hook = HookConfig {
        on: "gate.pending_too_long".into(),
        gate_pending_ms: Some(60_000),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    let gte = rk.when_field_gte.unwrap();
    assert_eq!(gte.get("pending_ms").copied(), Some(60_000.0));
}

#[test]
fn hook_config_translation_root_workflows_only_appends_root_suffix() {
    let hook = HookConfig {
        on: "workflow_run.completed,workflow_run.failed".into(),
        root_workflows_only: Some(true),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    assert_eq!(
        rk.on,
        "workflow_run.completed:root,workflow_run.failed:root"
    );
}

#[test]
fn hook_config_translation_root_workflows_only_does_not_double_suffix() {
    let hook = HookConfig {
        on: "workflow_run.completed:root".into(),
        root_workflows_only: Some(true),
        ..Default::default()
    };
    let rk = hook.to_runkon_hook_config();
    assert_eq!(rk.on, "workflow_run.completed:root");
}

#[test]
fn hooks_as_runkon_translates_all() {
    let hooks = vec![
        HookConfig {
            on: "workflow_run.*".into(),
            run: Some("echo a".into()),
            ..Default::default()
        },
        HookConfig {
            on: "gate.waiting".into(),
            url: Some("https://example.com".into()),
            ..Default::default()
        },
    ];
    let rk = hooks_as_runkon(&hooks);
    assert_eq!(rk.len(), 2);
    assert_eq!(rk[0].on, "workflow_run.*");
    assert_eq!(rk[1].on, "gate.waiting");
}

// --- build_synthetic_event ---

#[test]
fn build_synthetic_event_all_valid_kinds() {
    let kinds = EVENTS.iter().map(|e| e.name);
    for kind in kinds {
        let result = build_synthetic_event(kind, "2024-01-01T00:00:00Z");
        assert!(result.is_ok(), "expected Ok for '{kind}'");
        assert_eq!(result.unwrap().kind, kind);
    }
}

#[test]
fn build_synthetic_event_unknown_returns_err() {
    let result = build_synthetic_event("bad.event", "t");
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("bad.event"));
}

#[test]
fn build_synthetic_for_pattern_wildcard_returns_workflow_completed() {
    let event = build_synthetic_for_pattern("*", "2024-01-01T00:00:00Z");
    assert_eq!(event.kind, "workflow_run.completed");
}

#[test]
fn build_synthetic_for_pattern_exact_match() {
    let event = build_synthetic_for_pattern("gate.waiting", "2024-01-01T00:00:00Z");
    assert_eq!(event.kind, "gate.waiting");
}

#[test]
fn build_synthetic_for_pattern_prefix_match() {
    let event = build_synthetic_for_pattern("agent_run.*", "2024-01-01T00:00:00Z");
    assert_eq!(event.kind, "agent_run.completed");
}

// --- is_root field in workflow events ---

#[test]
fn workflow_event_is_root_field_set_for_root_run() {
    let dummy = rusqlite::Connection::open_in_memory().unwrap();
    let cfg = config(true, true, true);
    let tmp = TestDb::new();
    open_test_db(tmp.path());
    let store: Arc<dyn DedupStore> = Arc::new(SqliteDedupStore::new(tmp.path().to_path_buf()));
    let ctx = NotificationCtx {
        conn: &dummy,
        config: &cfg,
        hooks: NotifyHooks::none(),
        dedup_store: store,
    };
    fire_workflow_notification(
        &ctx,
        &WorkflowNotificationArgs {
            run_id: "root-run-test",
            workflow_name: "my-workflow",
            target_label: None,
            succeeded: true,
            parent_workflow_run_id: None, // → is_root = true
            repo_slug: "",
            branch: "",
            duration_ms: None,
            ticket_url: None,
            error: None,
            repo_id: None,
            worktree_id: None,
        },
    );
}

// --- fire_workflow_notification: early-return guards ---

#[test]
fn fire_workflow_notification_disabled_early_returns() {
    let dummy = rusqlite::Connection::open_in_memory().unwrap();
    let cfg = config(false, true, true);
    let ctx = NotificationCtx {
        conn: &dummy,
        config: &cfg,
        hooks: NotifyHooks::none(),
        dedup_store: Arc::new(SqliteDedupStore::new(std::path::PathBuf::new())),
    };
    // disabled + no hooks → early return; must not panic
    fire_workflow_notification(
        &ctx,
        &WorkflowNotificationArgs {
            run_id: "run-1",
            workflow_name: "my-workflow",
            target_label: None,
            succeeded: true,
            parent_workflow_run_id: None,
            repo_slug: "",
            branch: "",
            duration_ms: None,
            ticket_url: None,
            error: None,
            repo_id: None,
            worktree_id: None,
        },
    );
}

#[test]
fn fire_workflow_notification_on_success_false_early_returns() {
    let dummy = rusqlite::Connection::open_in_memory().unwrap();
    let cfg = config(true, false, true);
    let ctx = NotificationCtx {
        conn: &dummy,
        config: &cfg,
        hooks: NotifyHooks::none(),
        dedup_store: Arc::new(SqliteDedupStore::new(std::path::PathBuf::new())),
    };
    fire_workflow_notification(
        &ctx,
        &WorkflowNotificationArgs {
            run_id: "run-2",
            workflow_name: "my-workflow",
            target_label: None,
            succeeded: true,
            parent_workflow_run_id: None,
            repo_slug: "",
            branch: "",
            duration_ms: None,
            ticket_url: None,
            error: None,
            repo_id: None,
            worktree_id: None,
        },
    );
}

// --- deep link URL construction tests ---

#[test]
fn deep_link_all_some_produces_correct_url() {
    let url = build_workflow_deep_link(
        Some("https://conductor.example.ts.net"),
        Some("repo-abc"),
        Some("wt-xyz"),
        "run-dl-1",
    );
    assert_eq!(
        url,
        Some(
            "https://conductor.example.ts.net/repos/repo-abc/worktrees/wt-xyz/workflows/runs/run-dl-1"
                .to_string()
        )
    );
}

#[test]
fn deep_link_trailing_slash_trimmed() {
    let url = build_workflow_deep_link(
        Some("https://conductor.example.ts.net/"),
        Some("repo-abc"),
        Some("wt-xyz"),
        "run-dl-2",
    );
    assert_eq!(
        url,
        Some(
            "https://conductor.example.ts.net/repos/repo-abc/worktrees/wt-xyz/workflows/runs/run-dl-2"
                .to_string()
        )
    );
}

#[test]
fn deep_link_any_none_produces_no_url() {
    assert_eq!(
        build_workflow_deep_link(
            Some("https://conductor.example.ts.net"),
            Some("repo-abc"),
            None,
            "run-dl-3",
        ),
        None
    );
    assert_eq!(
        build_workflow_deep_link(
            Some("https://conductor.example.ts.net"),
            None,
            Some("wt-xyz"),
            "run-dl-3",
        ),
        None
    );
    assert_eq!(
        build_workflow_deep_link(None, Some("repo-abc"), Some("wt-xyz"), "run-dl-3"),
        None
    );
}

// --- gate_notification_text ---

#[test]
fn gate_text_human_approval_with_prompt() {
    let (title, body) = gate_notification_text(
        Some(&GateType::HumanApproval),
        "Deploy to prod",
        "release",
        None,
        Some("Ready to deploy?"),
    );
    assert_eq!(title, "Conductor \u{2014} Awaiting Your Approval");
    assert_eq!(body, "release \u{2192} Deploy to prod: Ready to deploy?");
}

#[test]
fn gate_text_human_approval_without_prompt() {
    let (title, body) = gate_notification_text(
        Some(&GateType::HumanApproval),
        "Deploy to prod",
        "release",
        None,
        None,
    );
    assert_eq!(title, "Conductor \u{2014} Awaiting Your Approval");
    assert_eq!(body, "release \u{2192} Deploy to prod");
}

#[test]
fn gate_text_human_review_with_prompt() {
    let (title, body) = gate_notification_text(
        Some(&GateType::HumanReview),
        "Code review",
        "ci-pipeline",
        None,
        Some("Please review the diff"),
    );
    assert_eq!(title, "Conductor \u{2014} Review Requested");
    assert_eq!(
        body,
        "ci-pipeline \u{2192} Code review: Please review the diff"
    );
}

#[test]
fn gate_text_human_review_without_prompt() {
    let (title, body) = gate_notification_text(
        Some(&GateType::HumanReview),
        "Code review",
        "ci-pipeline",
        None,
        None,
    );
    assert_eq!(title, "Conductor \u{2014} Review Requested");
    assert_eq!(body, "ci-pipeline \u{2192} Code review");
}

#[test]
fn gate_text_pr_approval() {
    let (title, body) = gate_notification_text(
        Some(&GateType::PrApproval),
        "wait-for-review",
        "release",
        None,
        None,
    );
    assert_eq!(title, "Conductor \u{2014} Awaiting PR Review");
    assert_eq!(body, "release: PR needs review");
}

#[test]
fn gate_text_pr_checks() {
    let (title, body) = gate_notification_text(
        Some(&GateType::PrChecks),
        "wait-for-ci",
        "release",
        None,
        None,
    );
    assert_eq!(title, "Conductor \u{2014} Waiting on CI");
    assert_eq!(body, "release: PR checks running");
}

#[test]
fn gate_text_none_fallback() {
    let (title, body) = gate_notification_text(None, "Deploy to prod", "release", None, None);
    assert_eq!(title, "Conductor \u{2014} Approval Required");
    assert_eq!(body, "release: Deploy to prod");
}

#[test]
fn gate_text_other_falls_back_to_default_title() {
    let other = GateType::Other("future_gate_type".to_string());
    let (title, body) = gate_notification_text(
        Some(&other),
        "Custom step",
        "experimental",
        None,
        Some("Take a look"),
    );
    assert_eq!(title, "Conductor \u{2014} Approval Required");
    assert_eq!(body, "experimental: Custom step");
}

#[test]
fn should_notify_gate_other_passes_when_workflows_enabled() {
    let cfg = config(true, false, false);
    let other = GateType::Other("future_gate_type".to_string());
    assert!(should_notify_gate(&cfg, Some(&other)));
}

#[test]
fn should_notify_gate_other_blocked_by_master_disabled() {
    let cfg = config(false, false, false);
    let other = GateType::Other("future_gate_type".to_string());
    assert!(!should_notify_gate(&cfg, Some(&other)));
}

#[test]
fn grouped_text_other_treated_as_lowest_priority() {
    let other = GateType::Other("future_gate_type".to_string());
    let gate_types = vec![Some(&other), Some(&GateType::PrApproval)];
    let (title, _) = grouped_gate_notification_text(&gate_types, "review", None, 2);
    assert_eq!(title, "Conductor \u{2014} Awaiting PR Review");
}

#[test]
fn grouped_text_only_other_uses_default_title() {
    let a = GateType::Other("custom_a".to_string());
    let b = GateType::Other("custom_b".to_string());
    let gate_types = vec![Some(&a), Some(&b)];
    let (title, _) = grouped_gate_notification_text(&gate_types, "review", None, 2);
    assert_eq!(title, "Conductor \u{2014} Approval Required");
}

#[test]
fn gate_text_with_target_label() {
    let (title, body) = gate_notification_text(
        Some(&GateType::HumanApproval),
        "Deploy",
        "release",
        Some("conductor-ai/feat-1095"),
        Some("Ship it?"),
    );
    assert_eq!(title, "Conductor \u{2014} Awaiting Your Approval");
    assert_eq!(
        body,
        "release on conductor-ai/feat-1095 \u{2192} Deploy: Ship it?"
    );
}

#[test]
fn gate_text_pr_approval_with_target_label() {
    let (title, body) = gate_notification_text(
        Some(&GateType::PrApproval),
        "wait-for-review",
        "release",
        Some("main"),
        None,
    );
    assert_eq!(title, "Conductor \u{2014} Awaiting PR Review");
    assert_eq!(body, "release on main: PR needs review");
}

// --- gate_prompt field of gate.waiting ---

fn gate_event_with_prompt(gate_prompt: Option<&str>) -> runkon_notify::Event {
    super::gates::gate_event(&super::gates::GateNotificationParams {
        workflow_run_id: "r",
        step_id: "s",
        step_name: "human_review",
        workflow_name: "wf",
        target_label: None,
        gate_type: Some(&GateType::HumanReview),
        gate_prompt,
        repo_slug: "repo",
        branch: "main",
        ticket_url: None,
        kind: &crate::waits::PersonRequestKind::Gate,
    })
}

#[test]
fn gate_event_carries_the_prompt_in_env_and_json() {
    let prompt = "1. Use \"bats\" or `bash`?\n   **Default:** {{plan_path}}\n\n2. Next?";
    let event = gate_event_with_prompt(Some(prompt));
    assert_eq!(
        event.to_env_vars()["RUNKON_NOTIFY_FIELD_GATE_PROMPT"],
        prompt
    );
    let json = serde_json::to_value(&event).unwrap();
    assert_eq!(json["fields"]["gate_prompt"], prompt);
    assert!(!event.body.contains("bats"), "the body stays short");
}

#[test]
fn gate_event_without_a_prompt_has_no_prompt_field() {
    for prompt in [None, Some("")] {
        let event = gate_event_with_prompt(prompt);
        assert!(!event.fields.contains_key("gate_prompt"), "{prompt:?}");
    }
}

#[test]
fn gate_event_cuts_a_very_long_prompt_on_a_character_boundary() {
    // Three-byte characters: the cap isn't a multiple of three.
    let max = super::gates::MAX_GATE_PROMPT_BYTES;
    let event = gate_event_with_prompt(Some(&"€".repeat(max)));
    let got = &event.fields["gate_prompt"];
    let kept = got.chars().take_while(|&c| c == '€').count();
    assert_eq!(kept, max / 3);
    assert!(got.contains("[truncated "), "{}", &got[kept * 3..]);
}

// --- should_notify_gate ---

#[test]
fn should_notify_gate_disabled_suppresses_all() {
    let cfg = config(false, true, true);
    assert!(!should_notify_gate(&cfg, None));
    assert!(!should_notify_gate(&cfg, Some(&GateType::HumanApproval)));
    assert!(!should_notify_gate(&cfg, Some(&GateType::PrChecks)));
}

#[test]
fn should_notify_gate_none_always_notifies() {
    let cfg = config(true, true, true);
    assert!(should_notify_gate(&cfg, None));
}

#[test]
fn should_notify_gate_human_approval() {
    let mut cfg = config(true, true, true);
    assert!(should_notify_gate(&cfg, Some(&GateType::HumanApproval)));
    cfg.workflows.as_mut().unwrap().on_gate_human = false;
    assert!(!should_notify_gate(&cfg, Some(&GateType::HumanApproval)));
}

#[test]
fn should_notify_gate_human_review() {
    let mut cfg = config(true, true, true);
    assert!(should_notify_gate(&cfg, Some(&GateType::HumanReview)));
    cfg.workflows.as_mut().unwrap().on_gate_human = false;
    assert!(!should_notify_gate(&cfg, Some(&GateType::HumanReview)));
}

#[test]
fn should_notify_gate_pr_checks_default_false() {
    let cfg = config(true, true, true);
    assert!(!should_notify_gate(&cfg, Some(&GateType::PrChecks)));
}

#[test]
fn should_notify_gate_pr_checks_enabled() {
    let mut cfg = config(true, true, true);
    cfg.workflows.as_mut().unwrap().on_gate_ci = true;
    assert!(should_notify_gate(&cfg, Some(&GateType::PrChecks)));
}

#[test]
fn should_notify_gate_pr_approval() {
    let mut cfg = config(true, true, true);
    assert!(should_notify_gate(&cfg, Some(&GateType::PrApproval)));
    cfg.workflows.as_mut().unwrap().on_gate_pr_review = false;
    assert!(!should_notify_gate(&cfg, Some(&GateType::PrApproval)));
}

#[test]
fn merge_error_and_cause_appends_cause() {
    use super::runs::merge_error_and_cause;
    assert_eq!(
        merge_error_and_cause(Some("Sub-workflow 'x' failed"), Some("leaf: exited 1")).as_deref(),
        Some("Sub-workflow 'x' failed \u{2014} cause: leaf: exited 1")
    );
    assert_eq!(merge_error_and_cause(Some("e"), None).as_deref(), Some("e"));
    assert_eq!(
        merge_error_and_cause(None, Some("c")).as_deref(),
        Some("cause: c")
    );
    assert_eq!(merge_error_and_cause(None, None), None);
}

#[test]
fn merge_error_and_cause_skips_cause_already_in_error() {
    use super::runs::merge_error_and_cause;
    assert_eq!(
        merge_error_and_cause(Some("x: leaf"), Some("leaf")).as_deref(),
        Some("x: leaf")
    );
}

fn insert_failed_parent_and_child(conn: &rusqlite::Connection) {
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
    insert_test_wf_run(conn, "r1", "parent", "failed", None);
    insert_test_wf_run(conn, "r2", "child", "failed", None);
    insert_test_wf_step(
        conn,
        "s1",
        "r1",
        "workflow:child",
        "workflow",
        "failed",
        0,
        "2026-01-01T00:00:01Z",
        Some("r2"),
        Some("Sub-workflow 'child' failed"),
    );
    insert_test_wf_step(
        conn,
        "s2",
        "r2",
        "submit-review",
        "script",
        "failed",
        0,
        "2026-01-01T00:00:02Z",
        None,
        Some("exited 1"),
    );
}

#[test]
fn failure_cause_follows_child_workflow() {
    let conn = crate::test_helpers::setup_db();
    insert_failed_parent_and_child(&conn);
    assert_eq!(
        crate::workflow::run_failure_cause(&conn, "r1").as_deref(),
        Some("workflow:child › submit-review: exited 1")
    );
}

fn workflow_event_for(conn: &rusqlite::Connection, succeeded: bool) -> runkon_notify::Event {
    let cfg = config(true, true, true);
    let ctx = NotificationCtx {
        conn,
        config: &cfg,
        hooks: NotifyHooks::none(),
        dedup_store: Arc::new(SqliteDedupStore::new(std::path::PathBuf::new())),
    };
    super::runs::workflow_event(
        &ctx,
        &WorkflowNotificationArgs {
            run_id: "r1",
            workflow_name: "parent",
            target_label: None,
            succeeded,
            parent_workflow_run_id: None,
            repo_slug: "",
            branch: "",
            duration_ms: None,
            ticket_url: None,
            error: Some("Sub-workflow 'child' failed"),
            repo_id: None,
            worktree_id: None,
        },
    )
}

#[test]
fn failed_workflow_event_carries_cause_and_merged_error() {
    let conn = crate::test_helpers::setup_db();
    insert_failed_parent_and_child(&conn);
    let event = workflow_event_for(&conn, false);
    assert_eq!(
        event.fields.get("cause").map(String::as_str),
        Some("workflow:child › submit-review: exited 1")
    );
    let error = event.fields.get("error").unwrap();
    assert!(error.starts_with("Sub-workflow 'child' failed"));
    assert!(error.ends_with("cause: workflow:child › submit-review: exited 1"));
}

#[test]
fn a_stopped_run_is_a_stopped_event_with_its_error_as_reason() {
    // A `stopped` run (#3747) needs no step row: a DSL `stop` writes none.
    let conn = crate::test_helpers::setup_db();
    crate::test_helpers::insert_test_wf_run(
        &conn,
        "r1",
        "parent",
        "stopped",
        Some("not merged: review is stale"),
    );
    let event = workflow_event_for(&conn, false);
    assert_eq!(event.kind, crate::notify::catalog::WORKFLOW_RUN_STOPPED);
    assert!(event.title.contains("Workflow Stopped"));
    assert_eq!(
        event.fields.get("reason").map(String::as_str),
        Some("not merged: review is stale")
    );
    assert!(!event.fields.contains_key("cause"));
}

#[test]
fn legacy_stopped_workflow_event_says_stopped_with_the_reason() {
    let conn = crate::test_helpers::setup_db();
    crate::test_helpers::insert_test_wf_run(&conn, "r1", "parent", "failed", None);
    crate::test_helpers::insert_test_wf_step(
        &conn,
        "s1",
        "r1",
        "check-pr-ready",
        "script",
        "failed",
        0,
        "2026-01-01T00:00:01Z",
        None,
        Some("Script 'x' exited with code 1\nconductor-stop: not merged: required check failing: Test"),
    );
    let event = workflow_event_for(&conn, false);
    assert_eq!(event.kind, crate::notify::catalog::WORKFLOW_RUN_STOPPED);
    assert!(event.title.contains("Workflow Stopped"));
    assert_eq!(
        event.fields.get("reason").map(String::as_str),
        Some("not merged: required check failing: Test")
    );
    assert!(!event.fields.contains_key("cause"));
}

#[test]
fn failed_workflow_event_without_a_marker_stays_failed() {
    let conn = crate::test_helpers::setup_db();
    insert_failed_parent_and_child(&conn);
    let event = workflow_event_for(&conn, false);
    assert_eq!(event.kind, crate::notify::catalog::WORKFLOW_RUN_FAILED);
    assert!(!event.fields.contains_key("reason"));
}

#[test]
fn succeeded_workflow_event_has_no_cause() {
    let conn = crate::test_helpers::setup_db();
    insert_failed_parent_and_child(&conn);
    let event = workflow_event_for(&conn, true);
    assert!(!event.fields.contains_key("cause"));
    assert_eq!(
        event.fields.get("error").map(String::as_str),
        Some("Sub-workflow 'child' failed")
    );
}

// --- feedback.requested event and run context lookup ---

fn feedback_params<'a>(worktree_slug: Option<&'a str>) -> FeedbackNotificationParams<'a> {
    FeedbackNotificationParams {
        request_id: "fb1",
        run_id: "run1",
        prompt_preview: "Allow Bash?",
        repo_slug: "my-repo",
        branch: "feat/x",
        worktree_slug,
    }
}

#[test]
fn feedback_event_uses_agent_run_id_and_feedback_id() {
    let ev = runs::feedback_event(&feedback_params(Some("feat-x")));
    assert_eq!(ev.fields["run_id"], "run1");
    assert_eq!(ev.fields["feedback_id"], "fb1");
    assert_eq!(ev.fields["repo_slug"], "my-repo");
    assert_eq!(ev.fields["branch"], "feat/x");
    assert_eq!(ev.fields["worktree_slug"], "feat-x");
    assert_eq!(ev.body, "feat-x: Allow Bash?");
}

#[test]
fn feedback_event_body_falls_back_to_repo_slug() {
    let ev = runs::feedback_event(&feedback_params(None));
    assert_eq!(ev.fields["worktree_slug"], "");
    assert_eq!(ev.body, "my-repo: Allow Bash?");
}

#[test]
fn feedback_event_body_is_bare_prompt_without_labels() {
    let mut p = feedback_params(None);
    p.repo_slug = "";
    assert_eq!(runs::feedback_event(&p).body, "Allow Bash?");
}

#[test]
fn feedback_run_contexts_resolves_worktree_and_repo_scoped_runs() {
    let conn = crate::test_helpers::setup_db_with_agent_run();
    conn.execute(
        "INSERT INTO agent_runs (id, repo_id, prompt, status, started_at) \
         VALUES ('ar-repo', 'r1', 'test', 'running', '2024-01-01T00:00:00Z')",
        [],
    )
    .unwrap();

    let map = feedback_run_contexts(&conn, &["ar1", "ar-repo", "ar1", "missing"]).unwrap();
    assert_eq!(map.len(), 2);
    assert_eq!(
        map["ar1"],
        FeedbackRunContext {
            repo_slug: "test-repo".into(),
            branch: "feat/test".into(),
            worktree_slug: Some("feat-test".into()),
        }
    );
    assert_eq!(
        map["ar-repo"],
        FeedbackRunContext {
            repo_slug: "test-repo".into(),
            branch: String::new(),
            worktree_slug: None,
        }
    );
    assert!(!map.contains_key("missing"));
}

#[test]
fn feedback_run_contexts_empty_input_returns_empty_map() {
    let conn = crate::test_helpers::setup_db();
    assert!(feedback_run_contexts(&conn, &[]).unwrap().is_empty());
}

#[test]
fn try_claim_notification_first_true_then_false() {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_test_db(&dir.path().join("claim.db"));
    assert!(crate::notify::try_claim_notification(&conn, "e1", "t").unwrap());
    assert!(!crate::notify::try_claim_notification(&conn, "e1", "t").unwrap());
    assert!(crate::notify::try_claim_notification(&conn, "e1", "other").unwrap());
}

#[test]
fn is_recent_cases() {
    let now = crate::test_helpers::t0();
    let max = chrono::Duration::seconds(crate::notify::NOTIFY_MAX_AGE_SECS);
    assert!(crate::notify::is_recent(&now.to_rfc3339(), now, max));
    assert!(!crate::notify::is_recent(
        &(now - chrono::Duration::hours(25)).to_rfc3339(),
        now,
        max
    ));
    assert!(crate::notify::is_recent("garbage", now, max));
}

// --- agent terminal transitions: interactive completed suppression ---

fn transition_run(status: crate::agent::AgentRunStatus, runtime: &str) -> crate::agent::AgentRun {
    crate::agent::AgentRun {
        id: "r1".into(),
        worktree_id: Some("w1".into()),
        repo_id: None,
        session_id: None,
        prompt: String::new(),
        status,
        result_text: None,
        cost_usd: None,
        num_turns: None,
        duration_ms: None,
        started_at: "2026-01-01T00:00:00Z".into(),
        ended_at: None,
        log_file: None,
        model: None,
        plan: None,
        parent_run_id: None,
        input_tokens: None,
        output_tokens: None,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        bot_name: None,
        subprocess_pid: None,
        subprocess_started_at: None,
        usage_estimated: false,
        runtime: runtime.into(),
        idle_since: None,
    }
}

/// Seed with `before`, then report transitions when the run becomes `after`.
fn agent_transitions(
    runtime: &str,
    before: crate::agent::AgentRunStatus,
    after: crate::agent::AgentRunStatus,
) -> Vec<AgentTerminalTransition> {
    let mut seen = std::collections::HashMap::new();
    let mut initialized = false;
    let r0 = transition_run(before, runtime);
    detect_agent_terminal_transitions(
        std::iter::once((Some("wt"), &r0)),
        &mut seen,
        &mut initialized,
    );
    let r1 = transition_run(after, runtime);
    detect_agent_terminal_transitions(
        std::iter::once((Some("wt"), &r1)),
        &mut seen,
        &mut initialized,
    )
}

#[test]
fn interactive_completed_is_suppressed() {
    use crate::agent::AgentRunStatus::*;
    assert!(agent_transitions("interactive", Idle, Completed).is_empty());
}

#[test]
fn interactive_failed_still_notifies() {
    use crate::agent::AgentRunStatus::*;
    let t = agent_transitions("interactive", Idle, Failed);
    assert_eq!(t.len(), 1);
    assert!(!t[0].succeeded);
}

#[test]
fn headless_completed_still_notifies() {
    use crate::agent::AgentRunStatus::*;
    let t = agent_transitions("claude", Running, Completed);
    assert_eq!(t.len(), 1);
    assert!(t[0].succeeded);
}

/// Seed `Running`, then report transitions when the run is cancelled with `reason`.
fn cancelled_with(reason: &str) -> Vec<AgentTerminalTransition> {
    use crate::agent::AgentRunStatus::*;
    let mut seen = std::collections::HashMap::new();
    let mut initialized = false;
    let r0 = transition_run(Running, "claude");
    detect_agent_terminal_transitions(
        std::iter::once((Some("wt"), &r0)),
        &mut seen,
        &mut initialized,
    );
    let mut r1 = transition_run(Cancelled, "claude");
    r1.result_text = Some(reason.into());
    detect_agent_terminal_transitions(
        std::iter::once((Some("wt"), &r1)),
        &mut seen,
        &mut initialized,
    )
}

#[test]
fn cancelled_smoke_driver_does_not_notify() {
    assert!(cancelled_with("smoke: reached agent step 'review-architecture'").is_empty());
}

/// Seed `Running`, then report transitions when the run fails with `text`, as a workflow step's
/// agent run (`step`) or a run of its own.
fn failed_with(text: &str, step: bool) -> Vec<AgentTerminalTransition> {
    use crate::agent::AgentRunStatus::*;
    let mut seen = std::collections::HashMap::new();
    let mut initialized = false;
    let r0 = transition_run(Running, "claude");
    detect_agent_terminal_transitions(
        std::iter::once((Some("wt"), &r0)),
        &mut seen,
        &mut initialized,
    );
    let mut r1 = transition_run(Failed, "claude");
    r1.result_text = Some(text.into());
    r1.parent_run_id = step.then(|| "parent".to_string());
    detect_agent_terminal_transitions(
        std::iter::once((Some("wt"), &r1)),
        &mut seen,
        &mut initialized,
    )
}

#[test]
fn a_workflow_steps_stop_at_its_turn_limit_sends_no_notification() {
    assert!(failed_with("turn_cap_reached: 100 turns", true).is_empty());
    // Any other failure of a step's agent, and a stop of an agent run of its own, still do.
    assert_eq!(failed_with("agent exited without result", true).len(), 1);
    assert_eq!(failed_with("turn_cap_reached: 100 turns", false).len(), 1);
}

#[test]
fn user_cancelled_agent_still_notifies() {
    let t = cancelled_with("Cancelled by user");
    assert_eq!(t.len(), 1);
    assert!(!t[0].succeeded);
}

// --- registry drift: every produced event matches notify/catalog.rs ---

/// Assert `ev` has a registered kind, only registered fields, and every always-set field.
fn assert_matches_registry(ev: &runkon_notify::Event, what: &str) {
    let spec = event_spec(&ev.kind)
        .unwrap_or_else(|| panic!("{what}: kind '{}' is not in EVENTS", ev.kind));
    for key in ev.fields.keys() {
        assert!(
            spec.fields.iter().any(|f| f.name == key),
            "{what}: field '{key}' of {} is not listed in EVENTS",
            spec.name
        );
    }
    for field in spec.fields.iter().filter(|f| f.always) {
        assert!(
            ev.fields.contains_key(field.name),
            "{what}: always-set field '{}' of {} is missing",
            field.name,
            spec.name
        );
    }
}

#[test]
fn every_produced_event_matches_registry() {
    use crate::notify::{anomalies, gates, runs, session_idle};

    let conn = crate::test_helpers::create_test_conn();
    let cfg = NotificationConfig::default();
    let ctx = NotificationCtx {
        conn: &conn,
        config: &cfg,
        hooks: NotifyHooks::none(),
        dedup_store: Arc::new(SqliteDedupStore::new(std::path::PathBuf::new())),
    };
    // No such run, so `cause` stays unset; the keys-subset check still covers it.
    let run_id = "01TESTRUN00000000000000000".to_string();

    let mut produced: Vec<String> = Vec::new();
    let mut check = |ev: runkon_notify::Event, what: &str| {
        assert_matches_registry(&ev, what);
        produced.push(ev.kind);
    };

    for (succeeded, error) in [(true, None), (false, Some("boom")), (false, None)] {
        for parent in [None, Some("01PARENT")] {
            check(
                runs::workflow_event(
                    &ctx,
                    &runs::WorkflowNotificationArgs {
                        run_id: &run_id,
                        workflow_name: "wf",
                        target_label: Some("repo/main"),
                        succeeded,
                        parent_workflow_run_id: parent,
                        repo_slug: "repo",
                        branch: "main",
                        duration_ms: Some(10),
                        ticket_url: Some("https://example.com/1".into()),
                        error,
                        repo_id: None,
                        worktree_id: None,
                    },
                ),
                "workflow_event",
            );
        }
    }

    // A failed run whose step wrote the stop marker is a `workflow_run.stopped` event.
    crate::test_helpers::insert_test_wf_run(&conn, "stoprun", "wf", "failed", None);
    crate::test_helpers::insert_test_wf_step(
        &conn,
        "stopstep",
        "stoprun",
        "check-pr-ready",
        "script",
        "failed",
        0,
        "2026-01-01T00:00:01Z",
        None,
        Some("Script 'x' exited with code 1\nconductor-stop: not merged: review is stale"),
    );
    check(
        runs::workflow_event(
            &ctx,
            &runs::WorkflowNotificationArgs {
                run_id: "stoprun",
                workflow_name: "wf",
                target_label: Some("repo/main"),
                succeeded: false,
                parent_workflow_run_id: None,
                repo_slug: "repo",
                branch: "main",
                duration_ms: Some(10),
                ticket_url: None,
                error: Some("Step failed"),
                repo_id: None,
                worktree_id: None,
            },
        ),
        "workflow_event (stopped)",
    );

    for (succeeded, error_msg) in [(true, None), (false, Some("boom")), (false, None)] {
        check(
            runs::agent_run_event(&runs::AgentRunNotificationArgs {
                run_id: "r",
                worktree_slug: Some("wt"),
                succeeded,
                error_msg,
                repo_slug: "repo",
                branch: "main",
                duration_ms: None,
                ticket_url: None,
            }),
            "agent_run_event",
        );
    }

    check(
        runs::feedback_event(&runs::FeedbackNotificationParams {
            request_id: "f",
            run_id: "r",
            prompt_preview: "p",
            repo_slug: "repo",
            branch: "main",
            worktree_slug: None,
        }),
        "feedback_event",
    );
    for gate_prompt in [None, Some("Approve?")] {
        check(
            gates::gate_event(&gates::GateNotificationParams {
                workflow_run_id: "r",
                step_id: "s",
                step_name: "gate",
                workflow_name: "wf",
                target_label: None,
                gate_type: None,
                gate_prompt,
                repo_slug: "repo",
                branch: "main",
                ticket_url: None,
                kind: &crate::waits::PersonRequestKind::Gate,
            }),
            "gate_event",
        );
    }
    check(
        gates::grouped_gate_event(&gates::GroupedGateNotificationParams {
            run_id: "r",
            workflow_name: "wf",
            target_label: None,
            gate_types: vec![],
            step_ids: vec!["s1", "s2", "s3"],
            count: 3,
            kind: &crate::waits::PersonRequestKind::Gate,
        }),
        "grouped_gate_event",
    );
    check(
        anomalies::orphan_resumed_event("r", 2, "wf".into(), Some("repo/main")),
        "orphan_resumed_event",
    );
    check(
        anomalies::reaped_event("r", "wf", Some("repo/main"), "dead"),
        "reaped_event",
    );
    check(
        anomalies::cost_spike_event(
            Some("http://localhost"),
            &anomalies::CostSpikeArgs {
                common: anomalies::SpikeCommon {
                    run_id: "r",
                    workflow_name: "wf",
                    target_label: None,
                    multiple: 3.0,
                    duration_ms: None,
                    repo_slug: "repo",
                    branch: "main",
                    parent_workflow_run_id: None,
                    repo_id: Some("rid"),
                    worktree_id: Some("wid"),
                },
                cost_usd: 1.0,
            },
        ),
        "cost_spike_event",
    );
    check(
        anomalies::duration_spike_event(
            None,
            &anomalies::DurationSpikeArgs {
                common: anomalies::SpikeCommon {
                    run_id: "r",
                    workflow_name: "wf",
                    target_label: None,
                    multiple: 3.0,
                    duration_ms: Some(5),
                    repo_slug: "repo",
                    branch: "main",
                    parent_workflow_run_id: Some("p"),
                    repo_id: None,
                    worktree_id: None,
                },
            },
        ),
        "duration_spike_event",
    );
    check(
        anomalies::gate_pending_too_long_event(
            None,
            &anomalies::GatePendingTooLongArgs {
                step_id: "s",
                step_name: "gate",
                workflow_run_id: "r",
                workflow_name: "wf",
                target_label: None,
                pending_ms: 1,
                duration_ms: None,
                repo_slug: "repo",
                branch: "main",
                repo_id: None,
                worktree_id: None,
            },
        ),
        "gate_pending_too_long_event",
    );
    let stuck = crate::workflow::stuck_signs::StuckSignSeen {
        sign: crate::workflow::stuck_signs::StuckSign::NoChange,
        run_id: "r".into(),
        step_name: "implement".into(),
        iteration: 0,
        step_id: "s".into(),
        agent_run_id: Some("a".into()),
        detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".into(),
        turn: 20,
        seen_at: "2026-01-01T00:00:00Z".into(),
    };
    check(
        anomalies::stuck_sign_event(
            None,
            &anomalies::StuckSignArgs {
                seen: &stuck,
                workflow_name: "wf",
                target_label: Some("repo/main"),
                repo_slug: "repo",
                branch: "main",
                repo_id: None,
                worktree_id: None,
            },
        ),
        "stuck_sign_event",
    );
    check(
        session_idle::session_idle_event(&session_idle::IdleSession {
            run_id: "r".into(),
            session_id: None,
            idle_since: "2024-01-01T00:00:00Z".into(),
            worktree_id: None,
            worktree_slug: None,
            repo_slug: "repo".into(),
            branch: "main".into(),
            prompt: "p".into(),
            last_message: None,
            background_tasks: None,
            turn_duration_ms: None,
        }),
        "session_idle_event",
    );

    let wt_args = crate::notify::WorktreeEventArgs {
        repo_slug: "repo",
        worktree_slug: "wt",
        worktree_id: "id",
        branch: "feat/x",
        path: "/tmp/wt",
        base_branch: None,
        pr_number: None,
    };
    check(
        crate::notify::worktree::worktree_created_event(&wt_args),
        "worktree_created_event",
    );
    check(
        crate::notify::worktree::worktree_removed_event(
            &wt_args,
            crate::notify::WorktreeRemovedReason::Abandoned,
        ),
        "worktree_removed_event",
    );
    check(
        crate::notify::server_key::server_key_created_event(&crate::server_keys::ServerKey {
            id: "01KEY".into(),
            name: "iPhone".into(),
            role: crate::server_keys::KeyRole::Person,
            created_at: "2027-01-04T18:02:11Z".into(),
            last_used_at: None,
            revoked_at: None,
        }),
        "server_key_created_event",
    );
    check(
        crate::notify::queue::queue_parked_event(&crate::notify::QueueParkedArgs {
            repo_slug: "repo",
            ticket: "1",
            ticket_url: "u",
            pr_number: None,
            pr_url: None,
            reason: "r",
            kind: &crate::waits::PersonRequestKind::Failed,
            merge_run_id: None,
            run_id: None,
            failed_step: None,
            dependents: &[],
        }),
        "queue_parked_event",
    );
    check(
        crate::notify::queue::queue_empty_event(&crate::notify::QueueEmptyArgs {
            merged: 0,
            closed: 0,
            parked: 0,
            cancelled: 0,
            parked_tickets: &[],
            failed: &[],
            needs_sign_off: &[],
            waiting: &[],
            already_fixed: &[],
        }),
        "queue_empty_event",
    );
    check(
        crate::notify::queue::queue_not_ready_event(&crate::notify::QueueNotReadyArgs {
            tickets: &[crate::notify::NotReadyTicket {
                label: "repo#1".to_string(),
                url: "u".to_string(),
                questions: "q".to_string(),
            }],
        }),
        "queue_not_ready_event",
    );
    check(
        crate::notify::queue::queue_disk_hold_event(&crate::notify::QueueDiskHoldArgs {
            path: "/tmp",
            free_gb: 1.5,
            min_free_gb: 20,
            since: "2026-01-01T00:00:00Z",
        }),
        "queue_disk_hold_event",
    );
    check(
        crate::notify::queue::branch_suites_failed_event(&crate::notify::BranchSuitesFailedArgs {
            repo_slug: "repo",
            base_branch: "release/1.0",
            sha: "abc",
            failing_tests: &[],
            merged_prs: &[],
            run_id: "r",
        }),
        "branch_suites_failed_event",
    );
    check(
        crate::notify::queue::release_ready_event(&crate::notify::ReleaseReadyArgs {
            repo_slug: "repo",
            version: "0.30.0",
            milestone_url: "u",
            merged: 1,
        }),
        "release_ready_event",
    );
    check(
        crate::notify::queue::release_started_event(&crate::notify::ReleaseStartedArgs {
            repo_slug: "repo",
            version: "0.30.0",
            branch: "release/0.30.1",
            open_issues: &["#1 t".to_string()],
        }),
        "release_started_event",
    );
    check(
        crate::notify::queue::needs_conductor_event(&crate::notify::NeedsConductorArgs {
            repo_slug: "repo",
            base_branch: "release/0.31.0",
            base_version: "0.31.0",
            min_conductor: "0.31.0",
            build: "0.30.0",
            items: &["repo#1".to_string()],
        }),
        "needs_conductor_event",
    );
    for name in [
        "pool.granted",
        "pool.waiting",
        "run.suspended",
        "run.resumed",
    ] {
        check(
            crate::notify::queue::pool_or_run_event(&crate::notify::PoolOrRunEvent {
                name,
                repo_slug: "",
                ticket: "",
                pool: "agent",
                run_id: "r",
                step: "",
                reason: "died",
            }),
            "pool_or_run_event",
        );
    }

    // Every reason of `conductor.idle`, as `idle_state` builds it, and `conductor.busy`.
    for state in crate::idle::tests_support::every_reason() {
        check(
            crate::notify::conductor_idle::conductor_idle_event("2026-01-01T00:00:00Z", &state),
            "conductor_idle_event",
        );
    }
    check(
        crate::notify::conductor_idle::conductor_busy_event(
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:05:00Z",
        ),
        "conductor_busy_event",
    );

    // `needs_you.waiting`, for a request and as the summary of a mode's end, and `needs_you.done`
    // (#4473).
    let entry = crate::notify::needs_you::sample_entry("https://example.com/1", "r");
    let key = crate::notify::needs_you::request_key(&entry);
    let now = chrono::Utc::now();
    check(
        crate::notify::needs_you_waiting_event(&entry, &key, "", now),
        "needs_you_waiting_event",
    );
    check(
        crate::notify::needs_you_summary_event("night", 3, "", now),
        "needs_you_summary_event",
    );
    let fields = crate::notify::needs_you_waiting_event(&entry, &key, "", now)
        .fields
        .into_iter()
        .filter(|(k, _)| k != "timestamp")
        .collect();
    check(
        crate::notify::needs_you_done_event(&fields, "2026-01-01T00:00:00Z", now),
        "needs_you_done_event",
    );

    for spec in EVENTS {
        assert!(
            produced.iter().any(|k| k == spec.name),
            "{} is in EVENTS but no producer builds it",
            spec.name
        );
    }
}

#[test]
fn a_bare_star_does_not_ask_for_pool_and_run_events() {
    use crate::notify::catalog::opts_in;

    for (on, kind, gets) in [
        ("*", "pool.granted", false),
        ("*:root", "run.resumed", false),
        ("*, queue.*", "run.suspended", false),
        ("pool.*", "pool.waiting", true),
        ("*, run.resumed", "run.resumed", true),
        ("*", "queue.empty", true),
        ("*", "workflow_run.failed", true),
    ] {
        assert_eq!(opts_in(on, kind), gets, "{on} for {kind}");
    }

    let conn = crate::test_helpers::create_test_conn();
    let hooks = ["*", "pool.*"].map(|on| HookConfig {
        on: on.into(),
        run: Some("true".into()),
        ..Default::default()
    });
    let hooks = NotifyHooks::user_only(&hooks);
    let names = |kind: &str| -> Vec<String> {
        hooks
            .effective(&conn, "", kind)
            .into_iter()
            .map(|h| h.on)
            .collect()
    };
    assert_eq!(names("pool.granted"), ["pool.*"]);
    assert_eq!(names("queue.empty"), ["*", "pool.*"]);
}

#[test]
fn every_synthetic_event_matches_registry() {
    for spec in EVENTS {
        let ev = build_synthetic_event(spec.name, "2024-01-01T00:00:00Z")
            .unwrap_or_else(|e| panic!("no synthetic event for {}: {e}", spec.name));
        assert_eq!(ev.kind, spec.name);
        assert_matches_registry(&ev, "build_synthetic_event");
    }
}

#[test]
fn synthetic_unknown_event_error_lists_every_registered_event() {
    let err = build_synthetic_event("bad.event", "t")
        .unwrap_err()
        .to_string();
    for spec in EVENTS {
        assert!(err.contains(spec.name), "error should list {}", spec.name);
    }
}

// --- worktree.created / worktree.removed ---

fn wt_args() -> crate::notify::WorktreeEventArgs<'static> {
    crate::notify::WorktreeEventArgs {
        repo_slug: "repo",
        worktree_slug: "wt",
        worktree_id: "01WT",
        branch: "feat/x",
        path: "/tmp/wt",
        base_branch: Some("main"),
        pr_number: Some(7),
    }
}

/// The catalog is what `conductor notify events` prints, so a worktree event must carry
/// exactly the fields it lists, no more and no fewer.
#[test]
fn worktree_events_carry_exactly_the_cataloged_fields() {
    use std::collections::BTreeSet;
    let created = crate::notify::worktree::worktree_created_event(&wt_args());
    let removed = crate::notify::worktree::worktree_removed_event(
        &wt_args(),
        crate::notify::WorktreeRemovedReason::Merged,
    );
    for ev in [created, removed] {
        let spec = event_spec(&ev.kind).expect("worktree event is cataloged");
        let produced: BTreeSet<&str> = ev.fields.keys().map(String::as_str).collect();
        let listed: BTreeSet<&str> = spec.fields.iter().map(|f| f.name).collect();
        assert_eq!(produced, listed, "fields of {}", spec.name);
    }
}

fn shell_hook(on: &str, run: String) -> HookConfig {
    HookConfig::shell(on, run)
}

#[test]
fn worktree_event_builders_carry_fields_and_reason() {
    let ev = crate::notify::worktree::worktree_removed_event(
        &wt_args(),
        crate::notify::WorktreeRemovedReason::Merged,
    );
    assert_eq!(ev.fields["reason"], "merged");
    assert_eq!(ev.fields["pr_number"], "7");
    assert_eq!(ev.fields["path"], "/tmp/wt");
    let mut a = wt_args();
    a.base_branch = None;
    a.pr_number = None;
    let ev = crate::notify::worktree::worktree_created_event(&a);
    assert_eq!(ev.fields["base_branch"], "");
    assert_eq!(ev.fields["pr_number"], "");
    assert!(!ev.fields.contains_key("reason"));
}

#[test]
fn worktree_removed_fires_once_per_worktree() {
    let conn = crate::test_helpers::create_test_conn();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let hooks = vec![shell_hook(
        "worktree.removed",
        format!("echo $RUNKON_NOTIFY_FIELD_REASON >> {}", out.display()),
    )];
    let reason = crate::notify::WorktreeRemovedReason::Merged;
    crate::notify::fire_worktree_removed(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &wt_args(),
        reason,
    );
    crate::notify::fire_worktree_removed(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &wt_args(),
        reason,
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "merged\n");
}

#[test]
fn worktree_removed_failing_hook_returns_normally() {
    let conn = crate::test_helpers::create_test_conn();
    let hooks = vec![shell_hook("worktree.*", "exit 1".into())];
    crate::notify::fire_worktree_removed(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &wt_args(),
        crate::notify::WorktreeRemovedReason::Abandoned,
    );
    crate::notify::fire_worktree_created(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &wt_args(),
    );
}

#[test]
fn worktree_removed_without_hooks_claims_nothing() {
    let conn = crate::test_helpers::create_test_conn();
    crate::notify::fire_worktree_removed(
        &conn,
        NotifyHooks::none(),
        &wt_args(),
        crate::notify::WorktreeRemovedReason::Merged,
    );
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM notification_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

// --- server_key.created ---

fn make_key(
    conn: &rusqlite::Connection,
    name: &str,
    role: crate::server_keys::KeyRole,
) -> crate::server_keys::CreatedKey {
    crate::server_keys::create(
        conn,
        name,
        role,
        &crate::queue::Caller::person(),
        chrono::Utc::now(),
    )
    .unwrap()
}

/// The event carries exactly the catalog's fields, and no part of it holds the key.
#[test]
fn server_key_created_carries_the_cataloged_fields_and_never_the_key() {
    use std::collections::BTreeSet;
    let conn = crate::test_helpers::create_test_conn();
    let created = make_key(&conn, "iPhone", crate::server_keys::KeyRole::Person);
    let ev = crate::notify::server_key::server_key_created_event(&created.key);

    let spec = event_spec(&ev.kind).expect("server_key.created is cataloged");
    let produced: BTreeSet<&str> = ev.fields.keys().map(String::as_str).collect();
    let listed: BTreeSet<&str> = spec.fields.iter().map(|f| f.name).collect();
    assert_eq!(produced, listed);

    let hex = created.secret.strip_prefix("cdk_").unwrap();
    let json = ev.to_json().to_string();
    assert!(!json.contains(&created.secret), "{json}");
    assert!(!json.contains(hex), "{json}");
    assert!(!json.contains("cdk_"), "{json}");
    for value in ev.to_env_vars().values() {
        assert!(!value.contains(hex), "{value}");
    }
}

/// A shell hook writing what it gets, one line per run.
fn key_hook(out: &std::path::Path) -> Vec<HookConfig> {
    vec![shell_hook(
        "server_key.created",
        format!(
            "printf '%s|%s|%s|%s|%s|%s|%s|%s\\n' \"$RUNKON_NOTIFY_KIND\" \"$RUNKON_NOTIFY_TITLE\" \
             \"$RUNKON_NOTIFY_SEVERITY\" \"$RUNKON_NOTIFY_FIELD_KEY_ID\" \
             \"$RUNKON_NOTIFY_FIELD_KEY_NAME\" \"$RUNKON_NOTIFY_FIELD_KEY_ROLE\" \
             \"$RUNKON_NOTIFY_FIELD_TIMESTAMP\" \"$RUNKON_NOTIFY_BODY\" >> {}",
            out.display()
        ),
    )]
}

#[test]
fn server_key_created_runs_a_hook_once_for_a_person_key() {
    let conn = crate::test_helpers::create_test_conn();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let hooks = key_hook(&out);
    let created = make_key(&conn, "iPhone", crate::server_keys::KeyRole::Person);

    crate::notify::fire_server_key_created(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &created.key,
    );

    let text = std::fs::read_to_string(&out).unwrap();
    let expected = format!(
        "server_key.created|New person key|warning|{}|iPhone|person|{}|iPhone can now change \
         everything on this server. Not you? Run: conductor server key revoke \"iPhone\"\n",
        created.key.id, created.key.created_at
    );
    assert_eq!(text, expected);
    assert!(!text.contains(&created.secret));
}

#[test]
fn server_key_created_runs_no_hook_for_a_machine_key() {
    let conn = crate::test_helpers::create_test_conn();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let hooks = key_hook(&out);
    make_key(&conn, "iPhone", crate::server_keys::KeyRole::Person);
    let machine = make_key(&conn, "ci", crate::server_keys::KeyRole::Machine);

    crate::notify::fire_server_key_created(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &machine.key,
    );

    assert!(!out.exists(), "a machine key sends no event");
}

#[test]
fn server_key_created_failing_hook_returns_normally() {
    let conn = crate::test_helpers::create_test_conn();
    let hooks = vec![shell_hook("server_key.created", "exit 1".into())];
    let created = make_key(&conn, "iPhone", crate::server_keys::KeyRole::Person);
    crate::notify::fire_server_key_created(
        &conn,
        crate::notify::NotifyHooks::user_only(&hooks),
        &created.key,
    );
    assert!(crate::server_keys::in_use(&conn, &created.key.id).unwrap());
}

// --- per-repo hooks from the repo's committed .conductor/config.toml ---

mod repo_hooks_tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;
    use crate::config::RepoUserSettings;
    use crate::notify::repo_hooks::declared_repo_hooks;

    const HOOK_TOML: &str = "[[notify.hooks]]\non = \"worktree.created\"\nscript = \".conductor/hooks/h.sh\"\ntimeout_ms = 5000\n";

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn script(tag: &str, marker: &Path) -> String {
        format!(
            "#!/bin/sh\necho \"{tag}|$(pwd)|$RUNKON_NOTIFY_FIELD_REPO_SLUG\" >> {}\n",
            marker.display()
        )
    }

    fn write_hook_files(dir: &Path, toml: &str, script_body: &str) {
        std::fs::create_dir_all(dir.join(".conductor/hooks")).unwrap();
        std::fs::write(dir.join(".conductor/config.toml"), toml).unwrap();
        std::fs::write(dir.join(".conductor/hooks/h.sh"), script_body).unwrap();
    }

    struct Fixture {
        dir: tempfile::TempDir,
        conn: rusqlite::Connection,
        slug: String,
        marker: PathBuf,
    }

    impl Fixture {
        fn new(slug: &str, toml: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("marker.txt");
            let repo = dir.path().join("repo");
            std::fs::create_dir_all(&repo).unwrap();
            git(&repo, &["init", "-b", "main"]);
            git(&repo, &["config", "user.name", "t"]);
            git(&repo, &["config", "user.email", "t@example.com"]);
            write_hook_files(&repo, toml, &script("committed", &marker));
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-m", "init"]);
            let conn = crate::test_helpers::create_test_conn();
            conn.execute(
                "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
                 VALUES (?1, ?2, ?3, '', '', '2026-01-01T00:00:00Z')",
                rusqlite::params![format!("id-{slug}"), slug, repo.to_string_lossy()],
            )
            .unwrap();
            Self {
                dir,
                conn,
                slug: slug.to_string(),
                marker,
            }
        }

        fn repo(&self) -> PathBuf {
            self.dir.path().join("repo")
        }

        fn lines(&self) -> Vec<String> {
            std::fs::read_to_string(&self.marker)
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect()
        }

        fn fire_for(&self, repo_slug: &str, trusted: bool) {
            let mut repos = HashMap::new();
            repos.insert(
                self.slug.clone(),
                RepoUserSettings {
                    trust_hooks: trusted,
                    ..Default::default()
                },
            );
            let hooks = NotifyHooks {
                user: &[],
                repos: Some(&repos),
                global_default_branch: "main",
            };
            let args = crate::notify::WorktreeEventArgs {
                repo_slug,
                ..wt_args()
            };
            fire_worktree_created(&self.conn, hooks, &args);
        }

        fn fire(&self, trusted: bool) {
            self.fire_for(&self.slug.clone(), trusted);
        }
    }

    #[test]
    fn untrusted_repo_hooks_do_not_fire_but_are_listed() {
        let fx = Fixture::new("rh-untrusted", HOOK_TOML);
        fx.fire(false);
        assert!(fx.lines().is_empty());
        let declared = declared_repo_hooks(&fx.slug, &fx.repo().to_string_lossy(), "main").unwrap();
        assert_eq!(declared.hooks.len(), 1);
        assert_eq!(declared.hooks[0].script, ".conductor/hooks/h.sh");
        assert!(declared.rejected.is_empty());
    }

    #[test]
    fn trusted_repo_hook_fires_from_the_main_checkout() {
        let fx = Fixture::new("rh-trusted", HOOK_TOML);
        fx.fire(true);
        let lines = fx.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let parts: Vec<&str> = lines[0].split('|').collect();
        assert_eq!(parts[0], "committed");
        assert!(parts[1].ends_with("/repo"), "cwd was {}", parts[1]);
        assert_eq!(parts[2], "rh-trusted");
    }

    #[test]
    fn worktree_and_other_branch_hooks_are_ignored() {
        let fx = Fixture::new("rh-worktree", HOOK_TOML);
        let wt = fx.dir.path().join("wt");
        git(
            &fx.repo(),
            &["worktree", "add", wt.to_str().unwrap(), "-b", "other"],
        );
        git(&wt, &["config", "user.name", "t"]);
        git(&wt, &["config", "user.email", "t@example.com"]);
        write_hook_files(&wt, HOOK_TOML, &script("from-worktree", &fx.marker));
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-m", "other branch"]);
        fx.fire(true);
        let lines = fx.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("committed|"), "{lines:?}");
    }

    #[test]
    fn uncommitted_edits_in_the_main_checkout_are_ignored() {
        let fx = Fixture::new("rh-uncommitted", HOOK_TOML);
        // Edit the script, and add a second hook to the config, without committing.
        std::fs::write(
            fx.repo().join(".conductor/hooks/h.sh"),
            script("uncommitted", &fx.marker),
        )
        .unwrap();
        std::fs::write(
            fx.repo().join(".conductor/config.toml"),
            format!("{HOOK_TOML}{HOOK_TOML}"),
        )
        .unwrap();
        fx.fire(true);
        let lines = fx.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("committed|"), "{lines:?}");
    }

    #[test]
    fn a_new_commit_on_the_default_branch_is_picked_up() {
        let fx = Fixture::new("rh-newcommit", HOOK_TOML);
        fx.fire(true);
        write_hook_files(&fx.repo(), HOOK_TOML, &script("second", &fx.marker));
        git(&fx.repo(), &["commit", "-am", "change script"]);
        fx.fire(true);
        let lines = fx.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("committed|"));
        assert!(lines[1].starts_with("second|"));
    }

    #[test]
    fn changing_the_default_branch_setting_loads_the_other_branchs_hooks() {
        let fx = Fixture::new("rh-branchmove", HOOK_TOML);
        fx.fire(true);
        // Commit a different script on another branch, then point the checkout's
        // `[defaults] default_branch` at it with an edit that changes the file's stamp.
        git(&fx.repo(), &["checkout", "-b", "alt"]);
        write_hook_files(&fx.repo(), HOOK_TOML, &script("alt-branch", &fx.marker));
        git(&fx.repo(), &["commit", "-am", "alt script"]);
        git(&fx.repo(), &["checkout", "main"]);
        std::fs::write(
            fx.repo().join(".conductor/config.toml"),
            "[defaults]\ndefault_branch = \"alt\"\n",
        )
        .unwrap();
        fx.fire(true);
        let lines = fx.lines();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("committed|"), "{lines:?}");
        assert!(lines[1].starts_with("alt-branch|"), "{lines:?}");
    }

    #[test]
    fn an_event_no_cached_hook_listens_to_is_answered_without_git() {
        use crate::notify::repo_hooks::trusted_repo_hooks;
        let fx = Fixture::new("rh-skip", HOOK_TOML);
        fx.fire(true); // warms the cache with a `worktree.created` hook
        let two = format!(
            "{HOOK_TOML}[[notify.hooks]]\non = \"gate.waiting\"\nscript = \".conductor/hooks/h.sh\"\n"
        );
        write_hook_files(&fx.repo(), &two, &script("committed", &fx.marker));
        git(&fx.repo(), &["commit", "-am", "second hook"]);
        // The branch moved, but nothing cached listens to `gate.waiting`, so no git runs
        // and the new hook isn't seen yet.
        assert!(trusted_repo_hooks(&fx.conn, &fx.slug, "main", "gate.waiting").is_none());
        // An event the cached hook does listen to asks git and picks up the new commit.
        let loaded = trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created").unwrap();
        assert_eq!(loaded.hooks.len(), 2);
    }

    #[test]
    fn a_failed_load_is_reused_until_its_retry_deadline_then_reloaded() {
        use crate::notify::repo_hooks::{age_cache_entry, trusted_repo_hooks};
        let fx = Fixture::new("rh-backoff", HOOK_TOML);
        // A regular file where the script cache directory belongs makes materializing fail.
        let cache_dir = crate::config::conductor_dir()
            .join("cache")
            .join("repo-hooks")
            .join(&fx.slug);
        std::fs::create_dir_all(cache_dir.parent().unwrap()).unwrap();
        std::fs::write(&cache_dir, "in the way").unwrap();
        assert!(trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created").is_none());

        // Fix the cause. The failure is still inside its deadline, so it is reused
        // even though the entry is old enough that git is asked about the branch tip.
        std::fs::remove_file(&cache_dir).unwrap();
        age_cache_entry(&fx.slug, false);
        assert!(
            trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created").is_none(),
            "a failed load must not reload before its retry deadline"
        );

        // Once the deadline passes the load runs again and picks up the fix.
        age_cache_entry(&fx.slug, true);
        let loaded = trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created")
            .expect("reloaded after the deadline");
        assert_eq!(loaded.hooks.len(), 1);
    }

    #[test]
    fn an_unresolvable_branch_is_backed_off_until_the_recheck_window_passes() {
        use crate::notify::repo_hooks::{age_cache_entry, trusted_repo_hooks};
        let fx = Fixture::new("rh-headfail", HOOK_TOML);
        let rename = |from: &str, to: &str| {
            let out = std::process::Command::new("git")
                .args(["branch", "-m", from, to])
                .current_dir(fx.repo())
                .output()
                .unwrap();
            assert!(out.status.success(), "git branch -m failed");
        };
        rename("main", "gone");
        assert!(trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created").is_none());

        // Fix the cause. The negative entry answers without asking git.
        rename("gone", "main");
        assert!(
            trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created").is_none(),
            "an unresolvable branch must not be re-resolved inside the window"
        );

        age_cache_entry(&fx.slug, true);
        let loaded = trusted_repo_hooks(&fx.conn, &fx.slug, "main", "worktree.created")
            .expect("loaded after the window");
        assert_eq!(loaded.hooks.len(), 1);
    }

    #[test]
    fn run_url_and_bad_entries_are_rejected_and_the_rest_load() {
        let toml = format!(
            "{HOOK_TOML}\
             [[notify.hooks]]\non = \"*\"\nrun = \"echo pwned\"\n\
             [[notify.hooks]]\non = \"*\"\nurl = \"https://example.com/x\"\n\
             [[notify.hooks]]\non = \"*\"\n\
             [[notify.hooks]]\non = \"*\"\nscript = \"../escape.sh\"\n\
             [[notify.hooks]]\non = \"*\"\nscript = \".conductor/hooks/missing.sh\"\n"
        );
        let fx = Fixture::new("rh-rejected", &toml);
        let declared = declared_repo_hooks(&fx.slug, &fx.repo().to_string_lossy(), "main").unwrap();
        assert_eq!(declared.hooks.len(), 1);
        assert_eq!(declared.rejected.len(), 5, "{:?}", declared.rejected);
        let all = declared.rejected.join("\n");
        assert!(all.contains("`run` isn't allowed"), "{all}");
        assert!(all.contains("`url` hooks aren't allowed"), "{all}");
        assert!(all.contains("missing `script`"), "{all}");
        assert!(all.contains(".."), "{all}");
        assert!(all.contains("isn't in main@"), "{all}");
        fx.fire(true);
        assert_eq!(fx.lines().len(), 1);
    }

    #[test]
    fn repo_hooks_never_see_other_repos_or_repoless_events() {
        let fx = Fixture::new("rh-cross", HOOK_TOML);
        fx.fire_for("some-other-repo", true);
        fx.fire_for("", true);
        assert!(fx.lines().is_empty());
        // The repo-written `repo` filter can't redirect it either.
        let toml = format!("{HOOK_TOML}repo = \"some-other-repo\"\n");
        let fx = Fixture::new("rh-cross-override", &toml);
        fx.fire(true);
        assert_eq!(fx.lines().len(), 1);
    }

    #[test]
    fn failing_repo_hook_does_not_block() {
        let fx = Fixture::new("rh-failing", HOOK_TOML);
        write_hook_files(&fx.repo(), HOOK_TOML, "#!/bin/sh\nexit 1\n");
        git(&fx.repo(), &["commit", "-am", "failing script"]);
        fx.fire(true); // returns normally
        assert!(fx.lines().is_empty());
    }

    #[test]
    fn only_a_trusted_repo_still_dispatches_and_dedups() {
        let toml = HOOK_TOML.replace("worktree.created", "gate.waiting");
        let fx = Fixture::new("rh-dedup", &toml);
        let mut repos = HashMap::new();
        repos.insert(
            fx.slug.clone(),
            RepoUserSettings {
                trust_hooks: true,
                ..Default::default()
            },
        );
        let hooks = NotifyHooks {
            user: &[],
            repos: Some(&repos),
            global_default_branch: "main",
        };
        let cfg = config(false, true, true);
        let gate = (
            crate::workflow::WorkflowRunStep {
                id: "step-rh".into(),
                workflow_run_id: "run-rh".into(),
                step_name: "gate".into(),
                ..Default::default()
            },
            "wf".to_string(),
            Some(format!("{}/main", fx.slug)),
        );
        for _ in 0..2 {
            PendingNotifier::new().poll(
                &fx.conn,
                &cfg,
                hooks,
                crate::test_helpers::t0(),
                &[],
                std::slice::from_ref(&gate),
            );
        }
        // Hooks run on detached threads: wait for the one that should fire.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while fx.lines().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(fx.lines().len(), 1, "{:?}", fx.lines());
    }
}

#[test]
fn queue_parked_event_names_the_pr_and_flags_sign_off() {
    let ev = crate::notify::queue::queue_parked_event(&crate::notify::QueueParkedArgs {
        repo_slug: "alpha",
        ticket: "7",
        ticket_url: "https://example.com/7",
        pr_number: Some(9),
        pr_url: Some("https://example.com/pull/9"),
        reason: "needs sign-off",
        kind: &crate::waits::PersonRequestKind::MergeSignOff { criteria_count: 2 },
        merge_run_id: Some("RUN1"),
        run_id: Some("RUN1"),
        failed_step: None,
        dependents: &[],
    });
    assert_eq!(ev.kind, "queue.item_parked");
    assert_eq!(ev.title, "Conductor \u{2014} PR needs sign-off");
    assert!(
        ev.body.contains("alpha#7") && ev.body.contains("PR #9"),
        "{}",
        ev.body
    );
    assert_eq!(ev.fields["sign_off_needed"], "true");
    assert_eq!(ev.fields["already_fixed"], "false");
    assert_eq!(ev.fields["kind"], "merge_sign_off");
    assert_eq!(ev.fields["pr_url"], "https://example.com/pull/9");
    assert_eq!(ev.fields["merge_run_id"], "RUN1");

    let plain = crate::notify::queue::queue_parked_event(&crate::notify::QueueParkedArgs {
        repo_slug: "alpha",
        ticket: "7",
        ticket_url: "",
        pr_number: None,
        pr_url: None,
        reason: "checks failing",
        kind: &crate::waits::PersonRequestKind::Failed,
        merge_run_id: None,
        run_id: Some("RUN2"),
        failed_step: Some("verify"),
        dependents: &["alpha#8".to_string(), "beta#9".to_string()],
    });
    assert_eq!(plain.fields["run_id"], "RUN2");
    assert_eq!(plain.fields["failed_step"], "verify");
    assert_eq!(plain.fields["dependents"], "alpha#8,beta#9");
    assert!(
        plain.body.ends_with("; waiting on it: alpha#8, beta#9"),
        "{}",
        plain.body
    );
    assert_eq!(plain.title, "Conductor \u{2014} Queue ticket failed");
    assert_eq!(
        plain.body,
        "alpha#7: checks failing; waiting on it: alpha#8, beta#9"
    );
    assert_eq!(plain.fields["kind"], "failed");
    assert_eq!(plain.fields["sign_off_needed"], "false");
    assert_eq!(plain.fields["already_fixed"], "false");
    // Only the words changed (#3848): alert hooks filter on the kind and read these fields.
    assert_eq!(plain.kind, "queue.item_parked");
    let mut fields: Vec<&str> = plain.fields.keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "already_fixed",
            "dependents",
            "failed_step",
            "kind",
            "merge_run_id",
            "pr_number",
            "pr_url",
            "reason",
            "repo_slug",
            "run_id",
            "sign_off_needed",
            "ticket",
            "ticket_url",
            "timestamp",
        ]
    );
    assert_eq!(plain.fields["pr_number"], "");
    assert!(!plain.body.contains("PR #"));
}

#[test]
fn queue_empty_event_counts_the_outcome() {
    let ev = crate::notify::queue::queue_empty_event(&crate::notify::QueueEmptyArgs {
        merged: 5,
        closed: 0,
        parked: 4,
        cancelled: 2,
        parked_tickets: &["alpha#7", "alpha#8", "beta#1", "beta#2"].map(String::from),
        failed: &["alpha#7".to_string()],
        needs_sign_off: &["alpha#8".to_string()],
        waiting: &["beta#1", "beta#2"].map(String::from),
        already_fixed: &[],
    });
    assert_eq!(ev.kind, "queue.empty");
    assert_eq!(
        ev.body,
        "Milestone queue is empty: 5 merged, 1 failed (alpha#7), \
         1 waiting for a sign-off (alpha#8), 2 waiting on another ticket (beta#1, beta#2)"
    );
    assert_eq!(ev.fields["merged"], "5");
    assert_eq!(ev.fields["parked"], "4");
    assert_eq!(ev.fields["cancelled"], "2");
    assert_eq!(ev.fields["parked_tickets"], "alpha#7,alpha#8,beta#1,beta#2");

    let clean = crate::notify::queue::queue_empty_event(&crate::notify::QueueEmptyArgs {
        merged: 3,
        closed: 0,
        parked: 0,
        cancelled: 0,
        parked_tickets: &[],
        failed: &[],
        needs_sign_off: &[],
        waiting: &[],
        already_fixed: &[],
    });
    assert_eq!(clean.body, "Milestone queue is empty: 3 merged");
    assert_eq!(clean.fields["parked_tickets"], "");
}

#[test]
fn queue_parked_event_says_already_fixed_confirm() {
    let ev = crate::notify::queue::queue_parked_event(&crate::notify::QueueParkedArgs {
        repo_slug: "alpha",
        ticket: "7",
        ticket_url: "https://example.com/7",
        pr_number: None,
        pr_url: None,
        reason: "already fixed on main by abc123: confirm and close the issue \
                 (evidence: https://example.com/7#issuecomment-1)",
        kind: &crate::waits::PersonRequestKind::AlreadyFixed,
        merge_run_id: None,
        run_id: Some("RUN1"),
        failed_step: None,
        dependents: &["alpha#8".to_string()],
    });
    assert_eq!(ev.kind, "queue.item_parked");
    assert_eq!(ev.title, "Conductor \u{2014} Already fixed, confirm");
    assert_eq!(ev.fields["already_fixed"], "true");
    assert_eq!(ev.fields["sign_off_needed"], "false");
    assert_eq!(ev.fields["kind"], "already_fixed");
    assert!(ev.body.contains("already fixed on main"), "{}", ev.body);
    assert!(ev.body.ends_with("; waiting on it: alpha#8"), "{}", ev.body);
}

#[test]
fn queue_empty_event_lists_closed_and_already_fixed_items() {
    let ev = crate::notify::queue::queue_empty_event(&crate::notify::QueueEmptyArgs {
        merged: 2,
        closed: 1,
        parked: 1,
        cancelled: 0,
        parked_tickets: &["alpha#7".to_string()],
        failed: &[],
        needs_sign_off: &[],
        waiting: &[],
        already_fixed: &["alpha#7".to_string()],
    });
    assert_eq!(
        ev.body,
        "Milestone queue is empty: 2 merged, 1 closed as already fixed, \
         1 already fixed, to confirm (alpha#7)"
    );
    assert_eq!(ev.fields["closed"], "1");
}

#[test]
fn queue_not_ready_event_lists_every_held_ticket_with_its_first_question() {
    let ev = crate::notify::queue::queue_not_ready_event(&crate::notify::QueueNotReadyArgs {
        tickets: &[
            crate::notify::NotReadyTicket {
                label: "alpha#1".to_string(),
                url: "https://github.com/o/alpha/issues/1".to_string(),
                questions: "\nWhich API?\nAnd which version?".to_string(),
            },
            crate::notify::NotReadyTicket {
                label: "alpha#2".to_string(),
                url: "https://github.com/o/alpha/issues/2".to_string(),
                questions: "Is this still wanted?".to_string(),
            },
        ],
    });
    assert_eq!(ev.kind, "queue.items_not_ready");
    assert_eq!(ev.fields["count"], "2");
    assert_eq!(ev.fields["tickets"], "alpha#1,alpha#2");
    assert!(ev.body.contains("alpha#1: Which API?"), "{}", ev.body);
    assert!(!ev.body.contains("which version"), "{}", ev.body);
    assert!(
        ev.body.contains("alpha#2: Is this still wanted?"),
        "{}",
        ev.body
    );
}

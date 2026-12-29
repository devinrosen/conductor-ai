use runkon_notify::{Event, Severity};

use crate::error::{ConductorError, Result};

use super::catalog::{self, EVENTS};
use super::{anomalies, gates, runs};

/// Build a synthetic test [`Event`] for the given concrete event name.
///
/// Returns `Err` if `name` is not a recognized event name.
pub fn build_synthetic_event(name: &str, now: impl Into<String>) -> Result<Event> {
    let now = now.into();
    let run_id = "test-00000000000000000000000000".to_string();
    let url = "http://localhost".to_string();
    let ticket_url = "https://github.com/example-org/example-repo/issues/42".to_string();

    let mut ev = match name {
        catalog::WORKFLOW_RUN_COMPLETED => Event {
            kind: name.into(),
            title: "Conductor \u{2014} Workflow Completed".into(),
            body: "test-workflow on test-repo/main".into(),
            severity: Severity::Info,
            fields: [
                ("run_id".into(), run_id),
                ("workflow_name".into(), "test-workflow".into()),
                ("parent_workflow_run_id".into(), String::new()),
                ("repo_slug".into(), "test-repo".into()),
                ("branch".into(), "main".into()),
                ("duration_ms".into(), "1000".into()),
                ("ticket_url".into(), ticket_url),
                ("url".into(), url),
                ("timestamp".into(), now.clone()),
                ("is_root".into(), "true".into()),
            ]
            .into_iter()
            .collect(),
        },
        catalog::WORKFLOW_RUN_FAILED => Event {
            kind: name.into(),
            title: "Conductor \u{2014} Workflow Failed".into(),
            body: "test-workflow on test-repo/main".into(),
            severity: Severity::Error,
            fields: [
                ("run_id".into(), run_id),
                ("workflow_name".into(), "test-workflow".into()),
                ("parent_workflow_run_id".into(), String::new()),
                ("repo_slug".into(), "test-repo".into()),
                ("branch".into(), "main".into()),
                ("duration_ms".into(), "1000".into()),
                ("ticket_url".into(), ticket_url),
                ("url".into(), url),
                ("timestamp".into(), now.clone()),
                ("is_root".into(), "true".into()),
                ("error".into(), "Test error".into()),
            ]
            .into_iter()
            .collect(),
        },
        catalog::WORKFLOW_RUN_STOPPED => Event {
            kind: name.into(),
            title: "Conductor \u{2014} Workflow Stopped".into(),
            body: "test-workflow on test-repo/main".into(),
            severity: Severity::Warning,
            fields: [
                ("run_id".into(), run_id),
                ("workflow_name".into(), "test-workflow".into()),
                ("parent_workflow_run_id".into(), String::new()),
                ("repo_slug".into(), "test-repo".into()),
                ("branch".into(), "main".into()),
                ("duration_ms".into(), "1000".into()),
                ("ticket_url".into(), ticket_url),
                ("url".into(), url),
                ("timestamp".into(), now.clone()),
                ("is_root".into(), "true".into()),
                ("reason".into(), "not merged: Test reason".into()),
            ]
            .into_iter()
            .collect(),
        },
        // The remaining events go through the production builders, so a test notification
        // carries exactly the fields a real one does.
        catalog::WORKFLOW_RUN_ORPHAN_RESUMED => anomalies::orphan_resumed_event(
            &run_id,
            1,
            "test-workflow".into(),
            Some("test-repo/main"),
        ),
        catalog::WORKFLOW_RUN_REAPED => anomalies::reaped_event(
            &run_id,
            "test-workflow",
            Some("test-repo/main"),
            "Test error",
        ),
        catalog::WORKFLOW_RUN_COST_SPIKE => anomalies::cost_spike_event(
            None,
            &anomalies::CostSpikeArgs {
                common: anomalies::SpikeCommon {
                    run_id: &run_id,
                    workflow_name: "test-workflow",
                    target_label: Some("test-repo/main"),
                    multiple: 3.5,
                    duration_ms: Some(1000),
                    repo_slug: "test-repo",
                    branch: "main",
                    parent_workflow_run_id: None,
                    repo_id: None,
                    worktree_id: None,
                },
                cost_usd: 4.2,
            },
        ),
        catalog::WORKFLOW_RUN_DURATION_SPIKE => anomalies::duration_spike_event(
            None,
            &anomalies::DurationSpikeArgs {
                common: anomalies::SpikeCommon {
                    run_id: &run_id,
                    workflow_name: "test-workflow",
                    target_label: Some("test-repo/main"),
                    multiple: 3.5,
                    duration_ms: Some(1000),
                    repo_slug: "test-repo",
                    branch: "main",
                    parent_workflow_run_id: None,
                    repo_id: None,
                    worktree_id: None,
                },
            },
        ),
        catalog::AGENT_RUN_COMPLETED | catalog::AGENT_RUN_FAILED => {
            let failed = name == catalog::AGENT_RUN_FAILED;
            runs::agent_run_event(&runs::AgentRunNotificationArgs {
                run_id: &run_id,
                worktree_slug: Some("Test Agent Run"),
                succeeded: !failed,
                error_msg: failed.then_some("Test error"),
                repo_slug: "test-repo",
                branch: "main",
                duration_ms: Some(1000),
                ticket_url: Some(ticket_url),
            })
        }
        catalog::AGENT_RUN_STUCK_SIGN => {
            // Share the production event definition so the test notification cannot drift.
            let seen = crate::workflow::stuck_signs::StuckSignSeen {
                sign: crate::workflow::stuck_signs::StuckSign::NoChange,
                run_id: "01TESTWORKFLOWRUN000000000".into(),
                step_name: "implement".into(),
                iteration: 0,
                step_id: "test-step".into(),
                agent_run_id: Some(run_id.clone()),
                detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".into(),
                turn: 20,
                seen_at: now.clone(),
            };
            anomalies::stuck_sign_event(
                None,
                &anomalies::StuckSignArgs {
                    seen: &seen,
                    workflow_name: "test-workflow",
                    target_label: Some("test-repo/main"),
                    repo_slug: "test-repo",
                    branch: "main",
                    repo_id: None,
                    worktree_id: None,
                },
            )
        }
        catalog::GATE_WAITING => gates::gate_event(&gates::GateNotificationParams {
            workflow_run_id: "01TESTWORKFLOWRUN000000000",
            step_id: &run_id,
            step_name: "test-gate",
            workflow_name: "Test Run",
            target_label: None,
            gate_type: None,
            gate_prompt: Some("1. Test question?\n   **Default:** yes"),
            repo_slug: "test-repo",
            branch: "main",
            ticket_url: Some(ticket_url),
            kind: &crate::waits::PersonRequestKind::PlanDecisions,
        }),
        catalog::GATE_PENDING_TOO_LONG => anomalies::gate_pending_too_long_event(
            None,
            &anomalies::GatePendingTooLongArgs {
                step_id: "test-step",
                step_name: "test-gate",
                workflow_run_id: &run_id,
                workflow_name: "test-workflow",
                target_label: Some("test-repo/main"),
                pending_ms: 1_800_000,
                duration_ms: Some(1000),
                repo_slug: "test-repo",
                branch: "main",
                repo_id: None,
                worktree_id: None,
            },
        ),
        catalog::FEEDBACK_REQUESTED => {
            // Share the production event definition so the test notification cannot drift.
            runs::feedback_event(&runs::FeedbackNotificationParams {
                request_id: "01TESTFEEDBACK000000000000",
                run_id: &run_id,
                prompt_preview: "Is this correct?",
                repo_slug: "test-repo",
                branch: "main",
                worktree_slug: Some("test-worktree"),
            })
        }
        catalog::SESSION_IDLE => {
            // Share the production event definition so the test notification cannot drift.
            super::session_idle::session_idle_event(&super::session_idle::IdleSession {
                run_id: run_id.clone(),
                session_id: Some("test-session".into()),
                idle_since: now.clone(),
                worktree_id: Some("test-worktree-id".into()),
                worktree_slug: Some("test-worktree".into()),
                repo_slug: "test-repo".into(),
                branch: "main".into(),
                prompt: "Fix the flaky test".into(),
                last_message: Some("Done. The test now passes.".into()),
                background_tasks: Some(0),
                turn_duration_ms: Some(1000),
            })
        }
        catalog::WORKTREE_CREATED | catalog::WORKTREE_REMOVED => {
            let args = super::worktree::WorktreeEventArgs {
                repo_slug: "test-repo",
                worktree_slug: "feat-test",
                worktree_id: "01TESTWORKTREE000000000000",
                branch: "feat/test",
                path: "/tmp/test-worktree",
                base_branch: Some("main"),
                pr_number: Some(42),
            };
            if name == catalog::WORKTREE_CREATED {
                super::worktree::worktree_created_event(&args)
            } else {
                super::worktree::worktree_removed_event(
                    &args,
                    super::worktree::WorktreeRemovedReason::Merged,
                )
            }
        }
        catalog::SERVER_KEY_CREATED => {
            super::server_key::server_key_created_event(&crate::server_keys::ServerKey {
                id: "01TESTKEY00000000000000000".into(),
                name: "iPhone".into(),
                role: crate::server_keys::KeyRole::Person,
                created_at: now.clone(),
                last_used_at: None,
                revoked_at: None,
            })
        }
        catalog::QUEUE_ITEM_PARKED => {
            super::queue::queue_parked_event(&super::queue::QueueParkedArgs {
                repo_slug: "test-repo",
                ticket: "42",
                ticket_url: &ticket_url,
                pr_number: Some(43),
                pr_url: Some("https://github.com/example-org/example-repo/pull/43"),
                reason: "needs sign-off: the review was posted as a COMMENT",
                kind: &crate::waits::PersonRequestKind::MergeSignOff { criteria_count: 0 },
                merge_run_id: Some(&run_id),
                run_id: Some(&run_id),
                failed_step: Some("verify"),
                dependents: &["test-repo#44".to_string()],
            })
        }
        catalog::QUEUE_EMPTY => super::queue::queue_empty_event(&super::queue::QueueEmptyArgs {
            merged: 3,
            closed: 1,
            parked: 1,
            cancelled: 0,
            parked_tickets: &["test-repo#42".to_string()],
            failed: &["test-repo#42".to_string()],
            needs_sign_off: &[],
            waiting: &[],
            already_fixed: &[],
        }),
        catalog::QUEUE_ITEMS_NOT_READY => {
            super::queue::queue_not_ready_event(&super::queue::QueueNotReadyArgs {
                tickets: &[super::queue::NotReadyTicket {
                    label: "test-repo#42".to_string(),
                    url: ticket_url.clone(),
                    questions: "Which endpoint should the export call?".to_string(),
                }],
            })
        }
        catalog::QUEUE_DISK_HOLD => {
            super::queue::queue_disk_hold_event(&super::queue::QueueDiskHoldArgs {
                path: "/home/user/.conductor/workspaces",
                free_gb: 12.3,
                min_free_gb: 20,
                since: "2026-01-01T00:00:00Z",
            })
        }
        catalog::QUEUE_BRANCH_SUITES_FAILED => {
            super::queue::branch_suites_failed_event(&super::queue::BranchSuitesFailedArgs {
                repo_slug: "test-repo",
                base_branch: "release/0.47.0",
                sha: "0123456789abcdef0123456789abcdef01234567",
                failing_tests: &["device: LoginTests.testSignIn".to_string()],
                merged_prs: &["#43".to_string(), "#44".to_string()],
                run_id: &run_id,
            })
        }
        catalog::QUEUE_RELEASE_READY => {
            super::queue::release_ready_event(&super::queue::ReleaseReadyArgs {
                repo_slug: "test-repo",
                version: "0.30.0",
                milestone_url: "https://github.com/example-org/example-repo/milestone/7",
                merged: 3,
            })
        }
        catalog::QUEUE_RELEASE_STARTED => {
            super::queue::release_started_event(&super::queue::ReleaseStartedArgs {
                repo_slug: "test-repo",
                version: "0.30.0",
                branch: "release/0.30.1",
                open_issues: &["#42 an umbrella".to_string()],
            })
        }
        catalog::QUEUE_NEEDS_CONDUCTOR => {
            super::queue::needs_conductor_event(&super::queue::NeedsConductorArgs {
                repo_slug: "test-repo",
                base_branch: "release/0.31.0",
                base_version: "0.31.0",
                min_conductor: "0.31.0",
                build: "0.30.0",
                items: &["test-repo#42".to_string()],
            })
        }
        catalog::POOL_GRANTED
        | catalog::POOL_WAITING
        | catalog::RUN_SUSPENDED
        | catalog::RUN_RESUMED => super::queue::pool_or_run_event(&super::queue::PoolOrRunEvent {
            name,
            repo_slug: "test-repo",
            ticket: "42",
            pool: "agent",
            run_id: &run_id,
            step: "implement",
            reason: "granted",
        }),
        catalog::CONDUCTOR_IDLE => {
            let state = crate::idle::IdleState {
                reason: crate::idle::IdleReason::NeedsYou,
                title: crate::idle::IdleReason::NeedsYou.title(),
                body: "test-repo#42 failed: failed at verify: 2 tests fail. 3 more tickets wait on it."
                    .into(),
                url: ticket_url.clone(),
                details: [
                    ("request_kind", "failed"),
                    ("subject", "test-repo#42"),
                    ("ticket_url", ticket_url.as_str()),
                    ("asks", "The work failed: retry it, or decide what to do."),
                    ("waiting", "3"),
                    ("run_id", run_id.as_str()),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            };
            super::conductor_idle::conductor_idle_event(&now, &state)
        }
        catalog::CONDUCTOR_BUSY => super::conductor_idle::conductor_busy_event(
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:05:00Z",
        ),
        catalog::NEEDS_YOU_WAITING | catalog::NEEDS_YOU_DONE => {
            let entry = super::needs_you::sample_entry(&ticket_url, &run_id);
            let key = super::needs_you::request_key(&entry);
            let at = chrono::Utc::now();
            let waiting = super::needs_you::needs_you_waiting_event(&entry, &key, &url, at);
            if name == catalog::NEEDS_YOU_WAITING {
                waiting
            } else {
                let fields = waiting
                    .fields
                    .iter()
                    .filter(|(k, _)| k.as_str() != "timestamp")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                super::needs_you::needs_you_done_event(&fields, "2026-01-01T00:00:00Z", at)
            }
        }
        other => {
            return Err(ConductorError::InvalidInput(format!(
                "unknown event name: '{other}'. Valid events: {}",
                catalog::event_names_csv()
            )))
        }
    };
    // Builders stamp Utc::now(); honor the injected clock.
    ev.fields.insert("timestamp".into(), now);
    Ok(ev)
}

/// Build a synthetic test event that will pass through a hook with the given `on` pattern.
///
/// Picks the first concrete event name that the pattern matches, falling back to
/// `workflow_run.completed` for `"*"` or any unrecognized pattern.
pub fn build_synthetic_for_pattern(pattern: &str, now: impl Into<String>) -> Event {
    let now = now.into();
    for spec in EVENTS {
        if runkon_notify::hooks::on_pattern_matches(pattern, spec.name) {
            return build_synthetic_event(spec.name, &now)
                .expect("every EVENTS entry must match a build_synthetic_event() arm");
        }
    }
    build_synthetic_event("workflow_run.completed", now)
        .expect("workflow_run.completed is always a valid event name")
}

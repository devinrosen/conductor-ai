use std::collections::HashMap;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use conductor_core::workflow::InputType;
use conductor_core::workflow::{
    ConductorWorkflowRun, FailedOrStopped, WorkflowRunStatus, WorkflowRunStep,
};

use super::common::{
    gate_type_icon, highlight_matches, list_visible_window, reserve_search_bar,
    search_title_suffix, truncate, visible_query,
};
use super::helpers::shorten_paths;
use crate::state::AppState;
use crate::state::ColumnFocus;
use crate::state::SearchPane;
use crate::state::TargetType;
use crate::state::View;
use crate::state::WorkflowRunDetailFocus;
use crate::state::WorkflowRunRow;
use crate::state::WorkflowsFocus;
use crate::theme::Theme;

/// Returns a short context label for workflow pane titles, e.g. "my-repo" or "feat-123".
/// Returns `None` when in global (all-repos) mode.
fn workflow_context_label(state: &AppState) -> Option<String> {
    if let Some(ref wt_id) = state.selected_worktree_id {
        let slug = state
            .data
            .worktrees
            .iter()
            .find(|w| &w.id == wt_id)
            .map(|w| w.slug.clone());
        return slug;
    }
    if state.view == View::RepoDetail {
        let slug = state
            .selected_repo_id
            .as_ref()
            .and_then(|id| state.data.repos.iter().find(|r| &r.id == id))
            .map(|r| r.slug.clone());
        return slug;
    }
    None
}

pub(super) fn render_runs(frame: &mut Frame, area: Rect, state: &AppState) {
    let focused = state.column_focus == ColumnFocus::Workflow
        && state.workflows_focus == WorkflowsFocus::Runs;
    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };

    // While the search is being typed, its bar takes the pane's bottom line.
    let area = reserve_search_bar(frame, area, state, SearchPane::WorkflowRuns);

    let context = workflow_context_label(state);
    // In global mode (no worktree or repo selected), show target context on each run row.
    let global_mode = state.selected_worktree_id.is_none() && state.selected_repo_id.is_none();
    // In repo-detail mode, show slug label rows above run groups and indent run rows.
    let repo_detail_mode = state.selected_repo_id.is_some() && state.selected_worktree_id.is_none();

    let visible = state.visible_workflow_run_rows();

    // Build run_id → ConductorWorkflowRun map for O(1) lookup.
    let run_map: HashMap<&str, &ConductorWorkflowRun> = state
        .data
        .workflow_runs
        .iter()
        .map(|r| (r.id.as_str(), r))
        .collect();

    let items: Vec<ListItem> = visible
        .iter()
        .map(|row| {
            // Handle header rows first — they have no associated WorkflowRun.
            match row {
                WorkflowRunRow::RepoHeader {
                    repo_slug,
                    collapsed,
                    run_count,
                } => {
                    let arrow = if *collapsed { "▶" } else { "▼" };
                    let label = if *collapsed {
                        format!("{arrow} {repo_slug}  (+{run_count})")
                    } else {
                        format!("{arrow} {repo_slug}")
                    };
                    return ListItem::new(Line::from(vec![Span::styled(
                        label,
                        Style::default()
                            .fg(state.theme.group_header)
                            .add_modifier(Modifier::BOLD),
                    )]));
                }
                WorkflowRunRow::TargetHeader {
                    label,
                    target_type,
                    collapsed,
                    run_count,
                    ..
                } => {
                    let arrow = if *collapsed { "▶" } else { "▼" };
                    let type_badge = match target_type {
                        TargetType::Pr => "[pr]",
                        TargetType::Worktree => "[wt]",
                    };
                    let display = if *collapsed {
                        format!("  {arrow} {:<30}  {type_badge}  (+{run_count})", label)
                    } else {
                        format!("  {arrow} {:<30}  {type_badge}", label)
                    };
                    return ListItem::new(Line::from(vec![Span::styled(
                        display,
                        Style::default().fg(state.theme.label_secondary),
                    )]));
                }
                WorkflowRunRow::SlugLabel { label } => {
                    return ListItem::new(Line::from(vec![Span::styled(
                        label.clone(),
                        Style::default()
                            .fg(state.theme.label_secondary)
                            .add_modifier(Modifier::BOLD),
                    )]));
                }
                WorkflowRunRow::Step {
                    step_name,
                    status,
                    position,
                    depth,
                    role,
                    ..
                } => {
                    let base_indent = if global_mode {
                        "    "
                    } else if repo_detail_mode {
                        "  "
                    } else {
                        ""
                    };
                    let level_indent = "  ".repeat(*depth as usize);
                    let (status_symbol, status_color) = status_display(status, &state.theme);
                    return ListItem::new(Line::from(vec![
                        Span::raw(format!("{base_indent}{level_indent}")),
                        Span::styled(
                            "\u{2570} ",
                            Style::default().fg(state.theme.label_secondary),
                        ),
                        Span::styled(
                            format!("{position}. "),
                            Style::default().fg(state.theme.label_secondary),
                        ),
                        Span::styled(status_symbol, Style::default().fg(status_color)),
                        Span::raw("  "),
                        Span::styled(
                            format!("[{:<8}]", display_role(role)),
                            Style::default().fg(role_color(role, &state.theme)),
                        ),
                        Span::raw("  "),
                        Span::raw(step_name.clone()),
                    ]));
                }
                WorkflowRunRow::ParallelGroup {
                    status,
                    count,
                    depth,
                    ..
                } => {
                    let base_indent = if global_mode {
                        "    "
                    } else if repo_detail_mode {
                        "  "
                    } else {
                        ""
                    };
                    let level_indent = "  ".repeat(*depth as usize);
                    let (status_symbol, status_color) = status_display(status, &state.theme);
                    return ListItem::new(Line::from(vec![
                        Span::raw(format!("{base_indent}{level_indent}")),
                        Span::styled(
                            "\u{2570} ",
                            Style::default().fg(state.theme.label_secondary),
                        ),
                        Span::styled(status_symbol, Style::default().fg(status_color)),
                        Span::raw("  "),
                        Span::styled(
                            "[parallel]",
                            Style::default().fg(state.theme.status_waiting),
                        ),
                        Span::raw(format!("  ({count} steps)")),
                    ]));
                }
                _ => {}
            }

            // Parent / Child rows: look up the run.
            let Some(run_id) = row.run_id() else {
                return ListItem::new(Line::from(vec![Span::raw("?")]));
            };
            let Some(run) = run_map.get(run_id) else {
                return ListItem::new(Line::from(vec![Span::raw("?")]));
            };

            let (status_symbol, status_color) =
                run_status_icon(run, &state.data.workflow_run_steps, &state.theme);
            let duration = if let Some(ref ended) = run.ended_at {
                format_duration(&run.started_at, ended)
            } else if let Some(est) = state.data.workflow_run_estimates.get(run_id) {
                use conductor_core::workflow::Confidence;
                if est.confidence == Confidence::Low
                    || est.low_remaining_ms == est.high_remaining_ms
                {
                    format!("~{}m left", (est.remaining_ms + 30_000) / 60_000)
                } else {
                    format!(
                        "~{}-{}m left",
                        (est.low_remaining_ms + 30_000) / 60_000,
                        (est.high_remaining_ms + 30_000) / 60_000
                    )
                }
            } else {
                "\u{2026}".to_string()
            };

            match row {
                WorkflowRunRow::Parent {
                    collapsed,
                    child_count,
                    run_id,
                    max_iteration,
                    ..
                } => {
                    // Prefix: collapse toggle indicator.
                    let prefix = if *child_count > 0 {
                        if *collapsed {
                            "▶ "
                        } else {
                            "▼ "
                        }
                    } else {
                        // Leaf run: show step expansion state.
                        if state.expanded_step_run_ids.contains(run_id) {
                            "▼ "
                        } else {
                            "▶ "
                        }
                    };

                    // In global mode, indent run rows under their target header.
                    // In repo-detail mode, indent run rows under their slug label.
                    let indent = if global_mode {
                        "    "
                    } else if repo_detail_mode {
                        "  "
                    } else {
                        ""
                    };

                    let mut spans = vec![
                        Span::raw(format!("{indent}{prefix}")),
                        Span::styled(status_symbol, Style::default().fg(status_color)),
                        Span::raw("  "),
                        Span::styled(
                            format!("{:<20}", truncate(run.display_name(), 20)),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                    ];

                    // Show timestamp in both modes; the target context is now on the header row.
                    spans.push(Span::styled(
                        format!(
                            "  {}",
                            run.started_at
                                .get(..19)
                                .unwrap_or(&run.started_at)
                                .replace('T', " ")
                        ),
                        Style::default().fg(state.theme.label_secondary),
                    ));

                    spans.push(Span::styled(
                        format!("  {duration}"),
                        Style::default().fg(state.theme.label_accent),
                    ));

                    push_iteration_badge(&mut spans, *max_iteration, state.theme.label_accent);

                    // Child count badge when collapsed.
                    if *collapsed && *child_count > 0 {
                        spans.push(Span::styled(
                            format!("  (+{child_count})"),
                            Style::default().fg(state.theme.label_secondary),
                        ));
                    }

                    spans.extend(failure_snippet_span(run, &state.theme, 50));
                    push_usage_limit_span(&mut spans, run, state.theme.label_warning);

                    ListItem::new(Line::from(spans))
                }
                WorkflowRunRow::Child {
                    depth,
                    collapsed,
                    child_count,
                    max_iteration,
                    ..
                } => {
                    let base_indent = if global_mode {
                        "    "
                    } else if repo_detail_mode {
                        "  "
                    } else {
                        ""
                    };
                    let level_indent = "  ".repeat(*depth as usize);
                    let toggle = if *child_count > 0 {
                        if *collapsed {
                            "\u{25b6} " // ▶
                        } else {
                            "\u{25bc} " // ▼
                        }
                    } else {
                        "\u{2570} " // └
                    };
                    let mut spans = vec![
                        Span::raw(format!("{base_indent}{level_indent}")),
                        Span::styled(toggle, Style::default().fg(state.theme.label_secondary)),
                        Span::styled(status_symbol, Style::default().fg(status_color)),
                        Span::raw("  "),
                        Span::styled(
                            format!("{:<20}", truncate(run.display_name(), 20)),
                            Style::default()
                                .fg(state.theme.label_secondary)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("  {duration}"),
                            Style::default().fg(state.theme.label_accent),
                        ),
                    ];

                    push_iteration_badge(&mut spans, *max_iteration, state.theme.label_accent);

                    if *collapsed && *child_count > 0 {
                        spans.push(Span::styled(
                            format!("  (+{child_count})"),
                            Style::default().fg(state.theme.label_secondary),
                        ));
                    }

                    spans.extend(failure_snippet_span(run, &state.theme, 40));
                    push_usage_limit_span(&mut spans, run, state.theme.label_warning);

                    ListItem::new(Line::from(spans))
                }
                // Step, ParallelGroup, RepoHeader, and TargetHeader are handled above.
                _ => ListItem::new(Line::from(vec![Span::raw("")])),
            }
        })
        .collect();

    let hidden = state.hidden_workflow_run_count();
    let dismissed = state.dismissed_workflow_run_count();
    let hidden_suffix = {
        let mut parts = Vec::new();
        if hidden > 0 {
            parts.push(format!("+{hidden} hidden (H to show)"));
        } else if !state.show_completed_workflow_runs {
            parts.push("H: show history".to_string());
        }
        if dismissed > 0 {
            parts.push(format!("+{dismissed} dismissed (V to show)"));
        } else if !state.show_dismissed_workflow_runs {
            parts.push("V: show dismissed".to_string());
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", parts.join(", "))
        }
    };
    let filter_suffix = search_title_suffix(state, SearchPane::WorkflowRuns);
    let runs_title = if global_mode {
        format!(" All Workflow Runs{hidden_suffix}{filter_suffix} ")
    } else {
        match &context {
            Some(label) => format!(" Workflow Runs ({label}){hidden_suffix}{filter_suffix} "),
            None => format!(" Workflow Runs{hidden_suffix}{filter_suffix} "),
        }
    };

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border_color))
                .title(runs_title),
        )
        .highlight_style(
            Style::default()
                .bg(state.theme.highlight_bg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("");

    let mut list_state = ListState::default();
    if !visible.is_empty() {
        list_state.select(Some(state.workflow_run_index));
    }
    frame.render_stateful_widget(list, area, &mut list_state);
}

/// Render the workflow run detail view: info panel + split pane (steps | agent activity).
pub fn render_run_detail(frame: &mut Frame, area: Rect, state: &AppState) {
    let run_info = state
        .selected_workflow_run_id
        .as_ref()
        .and_then(|id| state.data.workflow_runs.iter().find(|r| &r.id == id));

    // Resolve worktree and ticket for the selected run (if any).
    let run_worktree = run_info.and_then(|run| {
        state
            .data
            .worktrees
            .iter()
            .find(|wt| Some(wt.id.as_str()) == run.worktree_id.as_deref())
    });
    let run_ticket = run_info.and_then(|run| {
        run.ticket_id
            .as_deref()
            .or_else(|| run_worktree.and_then(|wt| wt.ticket_id.as_deref()))
            .and_then(|tid| state.data.ticket_map.get(tid))
    });

    // Look up pre-parsed declared inputs from the cache (populated on data refresh,
    // not on every render frame).
    let declared_inputs = run_info
        .and_then(|run| state.data.workflow_run_declared_inputs.get(&run.id))
        .map(|v| v.as_slice())
        .unwrap_or_default();
    let matched_inputs: Vec<_> = run_info
        .map(|run| {
            declared_inputs
                .iter()
                .filter_map(|decl| run.inputs.get(&decl.name).map(|val| (decl, val.as_str())))
                .collect()
        })
        .unwrap_or_default();

    // Info panel: 9 fixed rows + 2 border lines = 11
    // Plus optional declared inputs rendered below the info panel
    let info_height: u16 = 11;
    let inputs_extra = matched_inputs.len() as u16;
    let inputs_height = if inputs_extra > 0 {
        inputs_extra + 2 // rows + top/bottom border
    } else {
        0
    };

    // Error pane: visible only for Failed runs with a non-empty error field
    let has_error = state.selected_run_has_error();
    let mut error_text = if has_error {
        run_info
            .and_then(|r| r.error.as_deref())
            .unwrap_or("")
            .to_string()
    } else {
        String::new()
    };
    // A pending usage-limit resume goes in the pane as a last line.
    if has_error {
        if let Some(line) = run_info
            .and_then(|r| conductor_core::usage::limit::render_usage_limit(r, chrono::Utc::now()))
        {
            error_text.push('\n');
            error_text.push_str(&line);
        }
    }
    let error_height: u16 = if has_error {
        // Estimate wrapped line count: each line of text wraps within available width
        let avail_width = area.width.saturating_sub(4).max(1) as usize; // borders + padding
        let wrapped_lines: usize = error_text
            .lines()
            .map(|l| {
                let len = l.len();
                if len == 0 {
                    1
                } else {
                    len.div_ceil(avail_width)
                }
            })
            .sum::<usize>()
            .max(1);
        let capped = wrapped_lines.min(6) as u16;
        capped + 2 // content + borders
    } else {
        0
    };

    // Layout: info panel + optional inputs + optional error pane + body
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(info_height),
            Constraint::Length(inputs_height),
            Constraint::Length(error_height),
            Constraint::Min(0),
        ])
        .split(area);

    // Info panel (9 fixed rows)
    let info_focused = state.workflow_run_detail_focus == WorkflowRunDetailFocus::Info;

    if let Some(run) = run_info {
        let (status_symbol, status_color) = status_display(&run.status.to_string(), &state.theme);
        let started_display = run
            .started_at
            .get(..19)
            .unwrap_or(&run.started_at)
            .replace('T', " ");
        // A paused run (#3911) says by whom, since when, why and the step it goes on with.
        let summary_display = match run.waiting_on.as_ref() {
            Some(paused @ conductor_core::workflow::WaitingOn::Paused { .. }) => {
                conductor_core::workflow::format_waiting_on(paused).0
            }
            _ => run.result_summary.as_deref().unwrap_or("—").to_string(),
        };
        let run_id_short = if run.id.len() >= 8 {
            &run.id[..8]
        } else {
            &run.id
        };

        let branch_display = run_worktree
            .map(|wt| wt.branch.clone())
            .unwrap_or_else(|| "—".to_string());
        let path_display = run_worktree
            .map(|wt| match state.home_dir.as_deref() {
                Some(home) => wt.path.replacen(home, "~", 1),
                None => wt.path.clone(),
            })
            .unwrap_or_else(|| "—".to_string());
        let ticket_display = run_ticket
            .map(|t| format!("#{} — {}", t.source_id, t.title))
            .unwrap_or_else(|| "—".to_string());

        let label_style = Style::default().fg(state.theme.label_secondary);

        let mut info_lines = vec![
            // Row 0: Run ID
            Line::from(vec![
                Span::styled(" Run ID:   ", label_style),
                Span::styled(
                    run_id_short.to_string(),
                    Style::default().fg(state.theme.label_accent),
                ),
            ]),
            // Row 1: Workflow
            Line::from(vec![
                Span::styled(" Workflow: ", label_style),
                Span::styled(
                    run.display_name(),
                    Style::default()
                        .fg(state.theme.label_accent)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            // Row 2: Status
            Line::from(vec![
                Span::styled(" Status:   ", label_style),
                Span::styled(status_symbol, Style::default().fg(status_color)),
                if run.dry_run {
                    Span::styled(
                        "  [dry-run]",
                        Style::default().fg(state.theme.label_warning),
                    )
                } else {
                    Span::raw("")
                },
            ]),
            // Row 3: Branch
            Line::from(vec![
                Span::styled(" Branch:   ", label_style),
                Span::raw(branch_display),
            ]),
            // Row 4: Path
            Line::from(vec![
                Span::styled(" Path:     ", label_style),
                Span::raw(path_display),
            ]),
            // Row 5: Ticket
            Line::from(vec![
                Span::styled(" Ticket:   ", label_style),
                Span::styled(
                    ticket_display,
                    Style::default().fg(state.theme.group_header),
                ),
            ]),
            // Row 6: Started
            Line::from(vec![
                Span::styled(" Started:  ", label_style),
                Span::raw(started_display),
            ]),
            // Row 7: Summary (show "see pane below" when Error pane is visible)
            if has_error && run.stop_reason.is_none() {
                Line::from(vec![
                    Span::styled(" Summary:  ", label_style),
                    Span::styled("—", Style::default().fg(state.theme.label_secondary)),
                ])
            } else if let Some(reason) = run
                .stop_reason
                .as_ref()
                .filter(|_| run.status.is_failed_or_stopped())
            {
                Line::from(vec![
                    Span::styled(
                        " Stopped:  ",
                        Style::default().fg(state.theme.label_warning),
                    ),
                    Span::styled(
                        reason.clone(),
                        Style::default().fg(state.theme.label_warning),
                    ),
                ])
            } else if run.status == WorkflowRunStatus::Failed {
                Line::from(vec![
                    Span::styled(" Error:    ", Style::default().fg(state.theme.label_error)),
                    Span::styled(
                        summary_display,
                        Style::default().fg(state.theme.label_error),
                    ),
                ])
            } else {
                Line::from(vec![
                    Span::styled(" Summary:  ", label_style),
                    Span::raw(summary_display),
                ])
            },
            // Row 8: Dismissed toggle ([ ] No / [x] Yes)
            {
                let is_active = !run.status.is_terminal();
                let (checkbox, checkbox_style) = if run.dismissed {
                    ("[x] Yes", Style::default().fg(state.theme.label_warning))
                } else {
                    ("[ ] No", Style::default().fg(state.theme.label_secondary))
                };
                let label_s = if is_active {
                    Style::default().fg(state.theme.label_secondary)
                } else {
                    label_style
                };
                Line::from(vec![
                    Span::styled(" Dismiss:  ", label_s),
                    Span::styled(checkbox, checkbox_style),
                    if is_active {
                        Span::styled(
                            " (only for terminal runs)",
                            Style::default().fg(state.theme.label_secondary),
                        )
                    } else {
                        Span::raw("")
                    },
                ])
            },
        ];

        // Apply selection highlight when Info pane is focused
        if info_focused {
            let row = state.workflow_run_info_row;
            if let Some(line) = info_lines.get_mut(row) {
                *line =
                    std::mem::take(line).style(Style::default().add_modifier(Modifier::REVERSED));
            }
        }

        let info_border_color = if info_focused {
            state.theme.border_focused
        } else {
            state.theme.border_inactive
        };
        // Build breadcrumb: parent run names from the nav stack + current run.
        let breadcrumb_title = {
            let nav_stack = &state.workflow_run_nav_stack;
            if nav_stack.is_empty() {
                if info_focused {
                    " Info (y=copy, Tab=switch) ".to_string()
                } else {
                    " Info ".to_string()
                }
            } else {
                let mut parts: Vec<String> = nav_stack
                    .iter()
                    .filter_map(|id| {
                        state
                            .data
                            .workflow_runs
                            .iter()
                            .find(|r| &r.id == id)
                            .map(|r| r.display_name().to_string())
                    })
                    .collect();
                parts.push(run.display_name().to_string());
                let crumb = parts.join(" > ");
                let max_crumb = area.width.saturating_sub(4) as usize;
                let crumb = if crumb.chars().count() > max_crumb {
                    let truncated: String =
                        crumb.chars().take(max_crumb.saturating_sub(1)).collect();
                    format!("{truncated}…")
                } else {
                    crumb
                };
                if info_focused {
                    format!(" {crumb} (y=copy, Tab=switch) ")
                } else {
                    format!(" {crumb} ")
                }
            }
        };
        let info_block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(info_border_color))
            .title(breadcrumb_title);
        frame.render_widget(Paragraph::new(info_lines).block(info_block), chunks[0]);

        // Declared inputs (non-selectable, below info panel)
        if !matched_inputs.is_empty() {
            let mut input_lines: Vec<Line> = Vec::new();
            for (decl, val) in &matched_inputs {
                let name_display = if decl.name.chars().count() > 9 {
                    let truncated: String = decl.name.chars().take(8).collect();
                    format!("{truncated}…")
                } else {
                    decl.name.clone()
                };
                let label = format!(" {name_display}: ");
                let padded_label = format!("{label:<11}");
                let value_display = match decl.input_type {
                    InputType::Boolean => {
                        if *val == "true" {
                            "[x]".to_string()
                        } else {
                            "[ ]".to_string()
                        }
                    }
                    InputType::String => truncate(val, area.width.saturating_sub(12) as usize),
                };
                input_lines.push(Line::from(vec![
                    Span::styled(
                        padded_label,
                        Style::default().fg(state.theme.label_secondary),
                    ),
                    Span::raw(value_display),
                ]));
            }
            let inputs_block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(state.theme.border_inactive))
                .title(" Inputs ");
            frame.render_widget(Paragraph::new(input_lines).block(inputs_block), chunks[1]);
        }
    }

    // Render error pane (chunk 2) when visible
    if has_error {
        render_error_pane(frame, chunks[2], state, &error_text);
    }

    // Determine if the selected step has agent activity to show
    let selected_step = state.selected_workflow_step();
    let has_agent_activity = selected_step
        .map(|s| s.child_run_id.is_some() && s.role != conductor_core::workflow::STEP_ROLE_WORKFLOW)
        .unwrap_or(false);

    if has_agent_activity {
        // Split pane: steps (left 45%) | agent activity (right 55%)
        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(chunks[3]);

        let focus = state.workflow_run_detail_focus;
        render_step_list(frame, body_chunks[0], state, focus);
        render_step_agent_activity(frame, body_chunks[1], state, focus);
    } else {
        // Full-width step list when no agent activity to show.
        // If focus landed on the hidden AgentActivity pane, treat Steps as focused;
        // otherwise pass through the real focus so Info/Error can show as active.
        let effective_focus = match state.workflow_run_detail_focus {
            WorkflowRunDetailFocus::AgentActivity => WorkflowRunDetailFocus::Steps,
            f => f,
        };
        render_step_list(frame, chunks[3], state, effective_focus);
    }
}

/// `HH:MM` local time of a stored `resume_after` (RFC 3339), for the run row.
fn resume_time_label(resume_after: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(resume_after)
        .map(|d| {
            format!(
                "resumes {}",
                d.with_timezone(&chrono::Local).format("%H:%M")
            )
        })
        .unwrap_or_else(|_| "resumes later".to_string())
}

fn render_error_pane(frame: &mut Frame, area: Rect, state: &AppState, error_text: &str) {
    let focused = state.workflow_run_detail_focus == WorkflowRunDetailFocus::Error;
    let border_color = state.theme.label_error;
    let title = if focused {
        " Error (y=copy, Tab=switch) "
    } else {
        " Error "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(title);
    let paragraph = Paragraph::new(error_text.to_string())
        .style(Style::default().fg(state.theme.label_error))
        .block(block)
        .scroll((state.error_pane_scroll as u16, 0));
    frame.render_widget(paragraph, area);
}

/// The most characters of a script's progress that a row of the step list shows.
const PROGRESS_MAX_CHARS: usize = 60;

/// What a running script step reported about itself (#4123), and how long ago it last printed.
fn script_progress_text(step: &WorkflowRunStep) -> Option<String> {
    let progress = conductor_core::workflow::script_progress(step, chrono::Utc::now())?;
    let text = truncate(&progress.text, PROGRESS_MAX_CHARS);
    Some(match progress.last_output {
        Some(at) => format!("{text} ({at})"),
        None => text,
    })
}

/// What the step row of `step` says of the stuck signs seen by that attempt (#4090), such as
/// `⚠ no change to the worktree in 20 turns (turns 1–20)`; `None` when it saw none.
fn stuck_sign_text(
    step: &conductor_core::workflow::WorkflowRunStep,
    signs: &[conductor_core::workflow::stuck_signs::StuckSignSeen],
) -> Option<String> {
    let seen: Vec<&str> = conductor_core::workflow::stuck_signs::signs_for_step(signs, &step.id)
        .map(|s| s.detail.as_str())
        .collect();
    (!seen.is_empty()).then(|| format!("\u{26a0} {}", seen.join("; ")))
}

fn render_step_list(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    focus: WorkflowRunDetailFocus,
) {
    let focused = focus == WorkflowRunDetailFocus::Steps;
    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };
    let area = reserve_search_bar(frame, area, state, SearchPane::RunSteps);
    let visible_steps = state.visible_workflow_step_indices();

    // Root run row — shown at the top so the overall status is visible in context.
    let root_run = state
        .selected_workflow_run_id
        .as_deref()
        .and_then(|id| state.data.workflow_runs.iter().find(|r| r.id == id));
    let mut items: Vec<ListItem> = Vec::new();
    let has_root_row = root_run.is_some();
    if let Some(root) = root_run {
        let (root_symbol, root_color) = status_display(&root.status.to_string(), &state.theme);
        let root_duration = root
            .ended_at
            .as_deref()
            .map(|e| format_duration(&root.started_at, e))
            .unwrap_or_else(|| "…".to_string());
        items.push(ListItem::new(Line::from(vec![
            Span::styled(root_symbol, Style::default().fg(root_color)),
            Span::raw("  "),
            Span::styled(
                format!("{:<20}", root.display_name()),
                Style::default()
                    .fg(state.theme.label_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  {root_duration}"),
                Style::default().fg(state.theme.label_accent),
            ),
        ])));
    }

    for (i, step) in visible_steps
        .iter()
        .filter_map(|&idx| state.data.workflow_steps.get(idx))
        .enumerate()
    {
        // An attempt stopped at its turn limit that went on isn't shown as a failure (#4089).
        let continued =
            conductor_core::workflow::turn_limit::continued_after(step, &state.data.workflow_steps);
        let (status_symbol, status_color) = match continued {
            Some(_) => ("↻", state.theme.label_accent),
            None => status_display(&step.status.to_string(), &state.theme),
        };
        let duration = match (&step.started_at, &step.ended_at) {
            (Some(start), Some(end)) => format_duration(start, end),
            (Some(_), None) => "…".to_string(),
            _ => "—".to_string(),
        };

        let mut spans = vec![
            Span::styled(
                format!("  {:>2}. ", step.position),
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::styled(status_symbol, Style::default().fg(status_color)),
            Span::raw("  "),
            Span::styled(
                format!("{:<20}", step.step_name),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  [{:<5}]", step.role),
                Style::default().fg(state.theme.status_waiting),
            ),
            Span::styled(
                format!("  {duration}"),
                Style::default().fg(state.theme.label_accent),
            ),
        ];
        if let Some(progress) = script_progress_text(step) {
            spans.push(Span::styled(
                format!("  {progress}"),
                Style::default().fg(state.theme.label_primary),
            ));
        }
        // What the script says it waits for (#4616).
        if let Some(wait) = conductor_core::workflow::step_script_wait_text(step) {
            spans.push(Span::styled(
                format!("  {}", truncate(&wait, PROGRESS_MAX_CHARS)),
                Style::default().fg(state.theme.status_waiting),
            ));
        }
        if let Some(turns) = continued {
            spans.push(Span::styled(
                format!(
                    "  {}",
                    conductor_core::workflow::turn_limit::continued_label(turns)
                ),
                Style::default().fg(state.theme.label_accent),
            ));
        }
        // A sign that the step is stuck (#4090): a warning, not a state.
        if let Some(text) = stuck_sign_text(step, &state.data.workflow_stuck_signs) {
            spans.push(Span::styled(
                format!("  {text}"),
                Style::default().fg(state.theme.label_warning),
            ));
        }

        if let Some(attempt) = state.data.workflow_step_attempts.get(&step.id) {
            // "attempt x/y" supersedes the raw (iter N) / retries:N spans.
            spans.extend(attempt_spans(attempt, &state.theme));
        } else {
            if step.iteration > 0 {
                spans.push(Span::styled(
                    format!("  (iter {})", step.iteration + 1),
                    Style::default().fg(state.theme.label_accent),
                ));
            }
            if step.retry_count > 0 {
                spans.push(Span::styled(
                    format!("  retries:{}", step.retry_count),
                    Style::default().fg(state.theme.label_error),
                ));
            }
        }
        if let Some(ref gate_type) = step.gate_type {
            spans.push(Span::styled(
                format!("  gate:{gate_type}"),
                Style::default().fg(state.theme.label_warning),
            ));
        }

        // Inline detail: show snippet of result/context/markers for non-selected steps
        if i != state.workflow_step_index {
            if let Some(ref rt) = step.result_text {
                let snippet = truncate(rt.lines().next().unwrap_or(""), 40);
                spans.push(Span::styled(
                    format!("  → {snippet}"),
                    Style::default().fg(state.theme.label_secondary),
                ));
            } else if let Some(ref ctx) = step.context_out {
                let snippet = truncate(ctx.lines().next().unwrap_or(""), 40);
                spans.push(Span::styled(
                    format!("  ctx:{snippet}"),
                    Style::default().fg(state.theme.label_secondary),
                ));
            }
        }

        if let Some(ref mk) = step.markers_out {
            spans.push(Span::styled(
                format!("  [{mk}]"),
                Style::default().fg(state.theme.label_accent),
            ));
        }

        // Foreach: append inline progress bar and, if expanded, per-item sub-rows.
        if step.role == conductor_core::workflow::STEP_ROLE_FOREACH {
            let fo_items = state
                .data
                .fan_out_items
                .get(&step.id)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let expanded = state.expanded_foreach_step_ids.contains(&step.id);
            spans.extend(foreach_progress_spans(
                step,
                fo_items,
                expanded,
                &state.theme,
            ));
            items.push(ListItem::new(Line::from(spans)));
            if expanded {
                items.extend(foreach_item_rows(fo_items, &state.theme));
            }
        } else {
            items.push(ListItem::new(Line::from(spans)));
        }
    }

    let has_waiting_gate = state
        .data
        .workflow_steps
        .iter()
        .any(conductor_core::workflow::is_waiting_gate);

    let selected_step = state.selected_workflow_step();
    let selected_is_foreach = selected_step
        .map(|s| s.role == conductor_core::workflow::STEP_ROLE_FOREACH)
        .unwrap_or(false);
    let selected_is_workflow = selected_step
        .map(|s| s.role == conductor_core::workflow::STEP_ROLE_WORKFLOW && s.child_run_id.is_some())
        .unwrap_or(false);
    let in_child_workflow = !state.workflow_run_nav_stack.is_empty();

    let hints = match (
        focused,
        has_waiting_gate,
        selected_is_foreach,
        selected_is_workflow,
        in_child_workflow,
    ) {
        (true, true, true, _, _) => " (Enter=approve gate, Space=expand, Tab=switch)",
        (true, true, false, _, _) => " (Enter=approve gate, Tab=switch)",
        (true, false, true, _, _) => " (Enter=detail, Space=expand, Tab=switch)",
        (true, false, false, true, _) => " (Enter=drill in, Tab=switch)",
        (true, false, false, false, true) => " (Enter=detail, Esc=back, Tab=switch)",
        (true, false, false, false, false) => " (Enter=detail, Tab=switch)",
        (false, true, _, _, _) => " (Enter=approve gate)",
        (false, false, _, _, _) => "",
    };
    let title = format!(
        " Steps{}{hints} ",
        search_title_suffix(state, SearchPane::RunSteps)
    );

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border_color))
                .title(title),
        )
        .highlight_style(
            Style::default()
                .bg(state.theme.highlight_bg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("");

    let mut list_state = ListState::default();
    if !visible_steps.is_empty() {
        let selected = state.workflow_step_index.min(visible_steps.len() - 1);
        // Offset by 1 if a root run row was prepended.
        let root_offset = if has_root_row { 1 } else { 0 };
        // Extra visual rows inserted by expanded foreach steps above the cursor
        // (only the steps the search shows).
        let visual_offset: usize = visible_steps[..selected]
            .iter()
            .filter_map(|&idx| state.data.workflow_steps.get(idx))
            .filter(|s| state.expanded_foreach_step_ids.contains(&s.id))
            .map(|s| state.data.fan_out_items.get(&s.id).map_or(0, |v| v.len()))
            .sum();
        list_state.select(Some(selected + root_offset + visual_offset));
    }
    frame.render_stateful_widget(list, area, &mut list_state);
}

/// Render agent activity for the selected workflow step's child run.
fn render_step_agent_activity(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    focus: WorkflowRunDetailFocus,
) {
    let focused = focus == WorkflowRunDetailFocus::AgentActivity;
    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };
    let events = &state.data.step_agent_events;
    let agent_run = &state.data.step_agent_run;
    let area = reserve_search_bar(frame, area, state, SearchPane::StepAgentLog);
    let search_suffix = search_title_suffix(state, SearchPane::StepAgentLog);
    let find_query = state.search_query(SearchPane::StepAgentLog);

    // Title with run status
    let title = if let Some(ref run) = agent_run {
        let model = run.model.as_deref().unwrap_or("default");
        let taken = if state.data.taken_over_by.contains_key(&run.id) {
            " · taken over"
        } else {
            ""
        };
        if focused {
            format!(
                " Agent: {model} ({}){taken}{search_suffix} (Tab=switch) ",
                run.status
            )
        } else {
            format!(" Agent: {model} ({}){taken}{search_suffix} ", run.status)
        }
    } else if focused {
        format!(" Agent Activity{search_suffix} (Tab=switch) ")
    } else {
        format!(" Agent Activity{search_suffix} ")
    };

    let activity_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color))
        .title(title);

    if events.is_empty() {
        let msg = if agent_run
            .as_ref()
            .map(|r| r.status == conductor_core::agent::AgentRunStatus::Running)
            .unwrap_or(false)
        {
            "Agent running — waiting for events…"
        } else {
            "No agent events"
        };
        let empty = Paragraph::new(Span::styled(
            msg,
            Style::default().fg(state.theme.label_secondary),
        ))
        .block(activity_block);
        frame.render_widget(empty, area);
        return;
    }

    let worktree_path = state
        .selected_worktree_id
        .as_ref()
        .and_then(|id| state.data.worktrees.iter().find(|w| &w.id == id))
        .or_else(|| {
            state.data.step_agent_run.as_ref().and_then(|run| {
                state
                    .data
                    .worktrees
                    .iter()
                    .find(|w| run.worktree_id.as_deref() == Some(w.id.as_str()))
            })
        })
        .map(|wt| wt.path.as_str())
        .unwrap_or("");

    // Only the rows ratatui will draw get find highlights (#3714). The focused
    // list renders with a fresh ListState (offset 0, the step event selected);
    // the unfocused one with no selection, so it shows the first rows.
    let window = list_visible_window(
        events.len(),
        focused.then_some(state.step_agent_event_index),
        0,
        activity_block.inner(area).height as usize,
    );

    let items: Vec<ListItem> = events
        .iter()
        .enumerate()
        .map(|(idx, ev)| {
            let style = event_kind_style(&ev.kind, &state.theme);
            let dur = ev
                .duration_ms()
                .map(|ms| format!(" ({:.1}s)", ms as f64 / 1000.0))
                .unwrap_or_default();
            let ts = ev.started_at.get(11..19).unwrap_or(&ev.started_at);
            // Take only the first line — embedded \n in a Span is rendered as a
            // zero-width grapheme that the terminal interprets as a line feed,
            // moving the cursor mid-frame and leaving stale right-edge artifacts
            // that ratatui's diff renderer never overwrites.
            let shortened = shorten_paths(&ev.summary, worktree_path, state.home_dir.as_deref());
            let summary = truncate(shortened.lines().next().unwrap_or(""), 80);
            let mut spans = vec![
                Span::styled(
                    format!("{ts} "),
                    Style::default().fg(state.theme.label_secondary),
                ),
                Span::styled(format!("{:<10}", ev.kind), style),
                Span::styled(dur, Style::default().fg(state.theme.label_secondary)),
                Span::raw(" "),
            ];
            spans.extend(highlight_matches(
                summary,
                visible_query(find_query.as_deref(), &window, idx),
                style,
                &state.theme,
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();

    if focused {
        let list = List::new(items)
            .block(activity_block)
            .highlight_style(
                Style::default()
                    .bg(state.theme.highlight_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("");
        let mut list_state = ListState::default();
        if !events.is_empty() {
            list_state.select(Some(state.step_agent_event_index));
        }
        frame.render_stateful_widget(list, area, &mut list_state);
    } else {
        let list = List::new(items).block(activity_block);
        frame.render_widget(list, area);
    }
}

fn event_kind_style(kind: &str, theme: &Theme) -> Style {
    match kind {
        "tool_use" => Style::default().fg(theme.label_info),
        "tool_result" => Style::default().fg(theme.status_completed),
        "api_request" => Style::default().fg(theme.label_warning),
        "error" => Style::default().fg(theme.status_failed),
        "prompt" => Style::default().fg(theme.label_keyword),
        "result" => Style::default().fg(theme.label_accent),
        _ => Style::default().fg(theme.label_primary),
    }
}

fn display_role(role: &str) -> &str {
    match role {
        "actor" => "agent",
        other => other,
    }
}

fn role_color(role: &str, theme: &Theme) -> Color {
    match role {
        "actor" | "agent" => theme.label_accent,
        "gate" => theme.label_warning,
        "reviewer" => theme.label_info,
        "parallel" => theme.status_waiting,
        _ => theme.label_secondary,
    }
}

/// Spans for a step's "attempt x/y" label: the attempt in the accent colour, a retry of
/// a repeat or loop attempt in the error colour.
fn attempt_spans(
    attempt: &conductor_core::workflow::StepAttempt,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(
        format!("  attempt {}", attempt.base_label()),
        Style::default().fg(theme.label_accent),
    )];
    if let Some(suffix) = attempt.retry_suffix() {
        spans.push(Span::styled(suffix, Style::default().fg(theme.label_error)));
    }
    spans
}

/// Builds the ►/▼ [████░░░] N/T (R running, P pending, F failed) spans for a foreach step.
fn foreach_progress_spans(
    step: &WorkflowRunStep,
    items: &[conductor_core::workflow::FanOutItemRow],
    expanded: bool,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let arrow = if expanded { "▼ " } else { "► " };
    let total = step.fan_out_total.unwrap_or(0) as usize;
    let completed = step.fan_out_completed as usize;
    let failed = step.fan_out_failed as usize;
    let skipped = step.fan_out_skipped as usize;
    let running = items.iter().filter(|i| i.status == "running").count();
    let pending = items.iter().filter(|i| i.status == "pending").count();

    let bar = if let Some(filled) = (completed * 15).checked_div(total) {
        let filled = filled.min(15);
        let empty = 15 - filled;
        format!("[{}{}]", "█".repeat(filled), "░".repeat(empty))
    } else {
        "[               ]".to_string()
    };

    let summary = if total > 0 {
        format!(
            "  {}/{}  ({} running, {} pending, {} failed, {} skipped)",
            completed, total, running, pending, failed, skipped
        )
    } else {
        "  (no items)".to_string()
    };

    vec![
        Span::styled(
            format!("  {arrow}{bar}"),
            Style::default().fg(theme.label_accent),
        ),
        Span::styled(summary, Style::default().fg(theme.label_secondary)),
    ]
}

/// Returns per-item ListItems for an expanded foreach step.
fn foreach_item_rows(
    items: &[conductor_core::workflow::FanOutItemRow],
    theme: &Theme,
) -> Vec<ListItem<'static>> {
    items
        .iter()
        .map(|item| {
            let (icon, color) = status_display(&item.status, theme);
            ListItem::new(Line::from(vec![
                Span::raw("       "),
                Span::styled(icon, Style::default().fg(color)),
                Span::raw("  "),
                Span::styled(
                    item.item_ref.clone(),
                    Style::default().fg(theme.label_primary),
                ),
                Span::styled(
                    format!("  {}", item.status),
                    Style::default().fg(theme.label_secondary),
                ),
            ]))
        })
        .collect()
}

fn status_display(status: &str, theme: &Theme) -> (&'static str, Color) {
    match status {
        "pending" => ("○", theme.label_secondary),
        "running" => ("⚙", theme.label_accent),
        "completed" => ("✓", theme.status_completed),
        "failed" => ("✗", theme.status_failed),
        "cancelled" => ("⊘", theme.status_cancelled),
        "waiting" => ("⏸", theme.status_waiting),
        "skipped" => ("⊘", theme.label_secondary),
        "stopped" => ("■", theme.label_warning),
        _ => ("?", theme.label_primary),
    }
}

fn run_status_icon(
    run: &ConductorWorkflowRun,
    steps: &HashMap<String, Vec<WorkflowRunStep>>,
    theme: &Theme,
) -> (&'static str, Color) {
    if run.status != WorkflowRunStatus::Waiting {
        return status_display(&run.status.to_string(), theme);
    }
    // For waiting runs, inspect the first waiting step's gate_type.
    let gate_type = steps.get(&run.id).and_then(|ss| {
        ss.iter()
            .find(|s| conductor_core::workflow::is_waiting_gate(s))
            .map(|s| {
                conductor_core::workflow::GateType::from(
                    conductor_core::workflow::gate_type_or_name(s),
                )
            })
    });
    gate_type_icon(gate_type.as_ref(), theme)
}

fn format_duration(start: &str, end: &str) -> String {
    let Ok(s) = chrono::DateTime::parse_from_rfc3339(start) else {
        return "?".to_string();
    };
    let Ok(e) = chrono::DateTime::parse_from_rfc3339(end) else {
        return "?".to_string();
    };
    let dur = e.signed_duration_since(s);
    let secs = dur.num_seconds();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn ordinal_suffix(n: i64) -> &'static str {
    let m100 = n % 100;
    if m100 == 11 || m100 == 12 || m100 == 13 {
        return "th";
    }
    match n % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    }
}

/// Appends the "⏲ resume time" span for a run failed by a usage limit.
/// The snippet after a failed or stopped run's name in a run list: `stopped: <reason>` in
/// the warning colour for a deliberate stop (a `stopped` run, a legacy refusal, a rejected
/// gate), else the first line of the error in the error colour. `None` for a run that did
/// not fail or stop, or has neither.
fn failure_snippet_span(
    run: &ConductorWorkflowRun,
    theme: &Theme,
    width: usize,
) -> Option<Span<'static>> {
    if !run.status.is_failed_or_stopped() {
        return None;
    }
    if let Some(reason) = &run.stop_reason {
        let snippet = truncate(reason.lines().next().unwrap_or(""), width);
        return Some(Span::styled(
            format!("  stopped: {snippet}"),
            Style::default().fg(theme.label_warning),
        ));
    }
    let err = run.error.as_ref()?;
    let snippet = truncate(err.lines().next().unwrap_or(""), width);
    Some(Span::styled(
        format!("  {snippet}"),
        Style::default().fg(theme.label_error),
    ))
}

fn push_usage_limit_span(
    spans: &mut Vec<Span<'static>>,
    run: &conductor_core::workflow::ConductorWorkflowRun,
    color: ratatui::style::Color,
) {
    if let Some(limit) = run
        .usage_limit
        .as_ref()
        .filter(|_| run.status == WorkflowRunStatus::Failed)
    {
        spans.push(Span::styled(
            format!("  ⏲ {}", resume_time_label(&limit.resume_after)),
            Style::default().fg(color),
        ));
    }
}

/// Push an iteration counter badge span onto `spans` when `max_iteration > 0`.
fn push_iteration_badge(spans: &mut Vec<Span<'static>>, max_iteration: i64, accent_color: Color) {
    if max_iteration > 0 {
        let n = max_iteration + 1;
        spans.push(Span::styled(
            format!("  {}{} iteration", n, ordinal_suffix(n)),
            Style::default().fg(accent_color),
        ));
    }
}

#[cfg(test)]
mod stuck_sign_tests {
    use conductor_core::workflow::stuck_signs::{StuckSign, StuckSignSeen};
    use conductor_core::workflow::WorkflowRunStep;

    use super::stuck_sign_text;

    fn seen(step_id: &str) -> StuckSignSeen {
        StuckSignSeen {
            sign: StuckSign::NoChange,
            run_id: "run-1".into(),
            step_name: "implement".into(),
            iteration: 0,
            step_id: step_id.into(),
            agent_run_id: None,
            detail: "no change to the worktree in 20 turns (turns 1\u{2013}20)".into(),
            turn: 20,
            seen_at: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn the_step_row_shows_the_sign_its_attempt_saw() {
        let step = WorkflowRunStep {
            id: "step-1".into(),
            step_name: "implement".into(),
            ..Default::default()
        };
        assert_eq!(
            stuck_sign_text(&step, &[seen("step-1")]).as_deref(),
            Some("\u{26a0} no change to the worktree in 20 turns (turns 1\u{2013}20)")
        );
        // Another attempt's sign, and none, show nothing.
        assert_eq!(stuck_sign_text(&step, &[seen("step-2")]), None);
        assert_eq!(stuck_sign_text(&step, &[]), None);
    }
}

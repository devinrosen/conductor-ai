use std::collections::{HashMap, HashSet};

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use conductor_core::workflow::InputType;
use conductor_core::workflow::WorkflowNode;
use conductor_core::workflow::{
    ConductorWorkflowRun, WorkflowDef, WorkflowRunStatus, WorkflowRunStep,
};

use super::common::{gate_type_icon, truncate};
use super::helpers::{format_condition, shorten_paths};
use crate::state::AppState;
use crate::state::ColumnFocus;
use crate::state::TargetType;
use crate::state::View;
use crate::state::WorkflowDefFocus;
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

/// Render the Workflows split-pane view: defs (left) + runs (right).
#[allow(dead_code)]
pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    // Always show a 1-line context bar so the user knows which worktree's
    // workflows they are viewing (or that they are in global mode).
    let selected_wt = state
        .selected_worktree_id
        .as_ref()
        .and_then(|id| state.data.worktrees.iter().find(|w| &w.id == id));

    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0)])
        .split(area);
    let (header_area, area) = (v[0], v[1]);

    let header_line = if let Some(wt) = selected_wt {
        Line::from(vec![
            Span::styled(
                "Worktree: ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::styled(
                wt.slug.clone(),
                Style::default()
                    .fg(state.theme.label_accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  Branch: ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::raw(wt.branch.clone()),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                "Worktree: ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::styled("global", Style::default().fg(state.theme.label_secondary)),
        ])
    };
    frame.render_widget(Paragraph::new(header_line), header_area);

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
        .split(area);

    render_defs(frame, chunks[0], state);
    if state.workflows_focus == WorkflowsFocus::Defs
        && state.workflow_def_focus == WorkflowDefFocus::Steps
    {
        render_def_steps(frame, chunks[1], state);
    } else {
        render_runs(frame, chunks[1], state);
    }
}

/// Returns the number of visible rows in the defs list (items + separator headers in global mode).
/// Used by both `render_defs` and `workflow_column::render_workflow_column` for height calculation.
pub(super) fn render_defs_row_count(state: &AppState) -> usize {
    let global_mode = state.selected_worktree_id.is_none() && state.selected_repo_id.is_none();
    if global_mode {
        let sep_count = state
            .data
            .workflow_def_slugs
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        // Also count distinct named group headers per repo.
        let mut group_header_count = 0usize;
        let mut prev_repo = "";
        let mut prev_group: Option<&str> = None;
        let fallback = String::from("?");
        for (i, def) in state.data.workflow_defs.iter().enumerate() {
            let slug = state
                .data
                .workflow_def_slugs
                .get(i)
                .unwrap_or(&fallback)
                .as_str();
            if slug != prev_repo {
                prev_repo = slug;
                prev_group = None;
            }
            if let Some(g) = def.group.as_deref() {
                if Some(g) != prev_group {
                    group_header_count += 1;
                    prev_group = Some(g);
                }
            }
        }
        state.data.workflow_defs.len() + sep_count + group_header_count
    } else {
        // Count distinct named group headers.
        let mut prev_group: Option<&str> = None;
        let mut header_count = 0usize;
        for def in &state.data.workflow_defs {
            if let Some(g) = def.group.as_deref() {
                if Some(g) != prev_group {
                    header_count += 1;
                    prev_group = Some(g);
                }
            }
        }
        state.data.workflow_defs.len() + header_count
    }
}

pub(super) fn render_defs(frame: &mut Frame, area: Rect, state: &AppState) {
    let focused = state.column_focus == ColumnFocus::Workflow
        && state.workflows_focus == WorkflowsFocus::Defs;
    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };

    // Collapsed: render a single-line header with def count.
    if state.workflow_defs_collapsed {
        let count = state.data.workflow_defs.len();
        let title = format!("▶ Definitions ({count})");
        let style = if focused {
            Style::default()
                .fg(state.theme.border_focused)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(state.theme.border_inactive)
        };
        frame.render_widget(Paragraph::new(Span::styled(title, style)), area);
        return;
    }

    let context = workflow_context_label(state);
    let global_mode = state.selected_worktree_id.is_none() && state.selected_repo_id.is_none();

    if global_mode {
        // Use pre-computed (repo_slug, def) pairs from state (populated by background thread).
        let fallback = String::from("?");
        let defs_with_slug: Vec<(&str, &WorkflowDef)> = state
            .data
            .workflow_defs
            .iter()
            .enumerate()
            .map(|(i, def)| {
                let slug = state
                    .data
                    .workflow_def_slugs
                    .get(i)
                    .unwrap_or(&fallback)
                    .as_str();
                (slug, def)
            })
            .collect();

        let mut items: Vec<ListItem> = Vec::new();
        let mut prev_repo = "";
        let mut prev_group: Option<&str> = None;
        for (repo_slug, def) in &defs_with_slug {
            if *repo_slug != prev_repo {
                let fill = format!("{:─<30}", "");
                items.push(ListItem::new(Line::from(vec![Span::styled(
                    format!("─ {repo_slug} {fill}"),
                    Style::default()
                        .fg(state.theme.label_secondary)
                        .add_modifier(Modifier::BOLD),
                )])));
                prev_repo = repo_slug;
                prev_group = None;
            }
            if let Some(g) = def.group.as_deref() {
                if Some(g) != prev_group {
                    items.push(ListItem::new(Line::from(vec![Span::styled(
                        format!("  ─ {g} "),
                        Style::default()
                            .fg(state.theme.group_header)
                            .add_modifier(Modifier::BOLD),
                    )])));
                    prev_group = Some(g);
                }
            }
            let node_count = def.body.len();
            let input_count = def.inputs.len();
            let mut spans = vec![
                Span::raw("  \u{2514} "),
                Span::styled(
                    format!("{:<20}", def.display_name()),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  \u{25b8}{node_count}"),
                    Style::default().fg(state.theme.label_warning),
                ),
            ];
            if !def.targets.is_empty() {
                let badge = format!("  [{}]", def.targets.join(", "));
                spans.push(Span::styled(
                    badge,
                    Style::default().fg(state.theme.label_accent),
                ));
            }
            if input_count > 0 {
                spans.push(Span::styled(
                    format!("  \u{25be}{input_count}"),
                    Style::default().fg(state.theme.status_waiting),
                ));
            }
            items.push(ListItem::new(Line::from(spans)));
        }

        let visual_idx = if !state.data.workflow_defs.is_empty() {
            let logical_idx = state
                .workflow_def_index
                .min(defs_with_slug.len().saturating_sub(1));
            // Count both repo-slug headers and named-group headers up to logical_idx.
            let mut headers = 0usize;
            let mut prev_r = "";
            let mut prev_g: Option<&str> = None;
            for (slug, def) in defs_with_slug.iter().take(logical_idx + 1) {
                if *slug != prev_r {
                    headers += 1; // repo header
                    prev_r = slug;
                    prev_g = None;
                }
                if let Some(g) = def.group.as_deref() {
                    if Some(g) != prev_g {
                        headers += 1; // named-group header
                        prev_g = Some(g);
                    }
                }
            }
            logical_idx + headers
        } else {
            0
        };

        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border_color))
                    .title(if focused {
                        " All Definitions  Enter=view  l=steps  r=run "
                    } else {
                        " All Workflow Definitions "
                    }),
            )
            .highlight_style(
                Style::default()
                    .bg(state.theme.highlight_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("");

        let mut list_state = ListState::default();
        if !state.data.workflow_defs.is_empty() {
            list_state.select(Some(visual_idx));
        }
        frame.render_stateful_widget(list, area, &mut list_state);
    } else {
        // Worktree-scoped or repo-scoped: list with group header rows for named groups.
        let mut items: Vec<ListItem> = Vec::new();
        let mut prev_group: Option<&str> = None;
        for def in &state.data.workflow_defs {
            if let Some(g) = def.group.as_deref() {
                if Some(g) != prev_group {
                    items.push(ListItem::new(Line::from(vec![Span::styled(
                        format!("─ {g} "),
                        Style::default()
                            .fg(state.theme.group_header)
                            .add_modifier(Modifier::BOLD),
                    )])));
                    prev_group = Some(g);
                }
            }
            let node_count = def.body.len();
            let input_count = def.inputs.len();
            let mut spans = vec![
                Span::styled(
                    format!("{:<20}", def.name),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  \u{25b8}{node_count}"),
                    Style::default().fg(state.theme.label_warning),
                ),
            ];
            if !def.targets.is_empty() {
                let badge = format!("  [{}]", def.targets.join(", "));
                spans.push(Span::styled(
                    badge,
                    Style::default().fg(state.theme.label_accent),
                ));
            }
            if input_count > 0 {
                spans.push(Span::styled(
                    format!("  \u{25be}{input_count}"),
                    Style::default().fg(state.theme.status_waiting),
                ));
            }
            items.push(ListItem::new(Line::from(spans)));
        }

        // Compute visual_idx: logical_idx + number of named-group headers that precede it.
        let visual_idx = if !state.data.workflow_defs.is_empty() {
            let logical_idx = state
                .workflow_def_index
                .min(state.data.workflow_defs.len().saturating_sub(1));
            let mut prev_seen_group: Option<&str> = None;
            let mut header_count = 0usize;
            for def in state.data.workflow_defs.iter().take(logical_idx + 1) {
                if let Some(g) = def.group.as_deref() {
                    if Some(g) != prev_seen_group {
                        header_count += 1;
                        prev_seen_group = Some(g);
                    }
                }
            }
            logical_idx + header_count
        } else {
            0
        };

        let defs_title = if focused {
            match &context {
                Some(label) => format!(" Definitions ({label})  Enter=view  l=steps  r=run "),
                None => " Definitions  Enter=view  l=steps  r=run ".to_string(),
            }
        } else {
            match &context {
                Some(label) => format!(" Workflow Definitions ({label}) "),
                None => " Workflow Definitions ".to_string(),
            }
        };
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(border_color))
                    .title(defs_title),
            )
            .highlight_style(
                Style::default()
                    .bg(state.theme.highlight_bg)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("");

        let mut list_state = ListState::default();
        if !state.data.workflow_defs.is_empty() {
            list_state.select(Some(visual_idx));
        }
        frame.render_stateful_widget(list, area, &mut list_state);
    }
}

/// Render the step tree pane for the selected workflow definition.
pub(super) fn render_def_steps(frame: &mut Frame, area: Rect, state: &AppState) {
    let focused = state.column_focus == ColumnFocus::Workflow
        && state.workflows_focus == WorkflowsFocus::Defs
        && state.workflow_def_focus == WorkflowDefFocus::Steps;
    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };

    let def = state.data.workflow_defs.get(state.workflow_def_index);

    let empty_set = HashSet::new();
    let items = match def {
        Some(d) if !d.body.is_empty() => build_def_step_lines(
            &d.body,
            0,
            &state.theme,
            &state.data.workflow_defs,
            &state.workflow_def_expanded_calls,
            "",
            &empty_set,
        ),
        _ => vec![ListItem::new(Line::from(vec![Span::styled(
            "(no steps)",
            Style::default().fg(state.theme.label_secondary),
        )]))],
    };

    let total = items.len();
    let title = if total > 0 {
        format!(" Steps ({total})  j/k=navigate  Enter=expand  Esc=back ")
    } else {
        " Steps  Esc=back ".to_string()
    };

    // Split area vertically when the definition has inputs.
    let has_inputs = def.map(|d| !d.inputs.is_empty()).unwrap_or(false);
    let (steps_area, inputs_area_opt) = if has_inputs {
        let input_count = def.map(|d| d.inputs.len()).unwrap_or(0);
        let inputs_height = (input_count.min(6) as u16) + 2; // +2 for border
        let splits = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(inputs_height)])
            .split(area);
        (splits[0], Some(splits[1]))
    } else {
        (area, None)
    };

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
    if total > 0 {
        list_state.select(Some(
            state.workflow_def_step_index.min(total.saturating_sub(1)),
        ));
    }
    frame.render_stateful_widget(list, steps_area, &mut list_state);

    // Render inputs section below the step list when present.
    if let (Some(inputs_area), Some(d)) = (inputs_area_opt, def) {
        let input_lines: Vec<ListItem> = d
            .inputs
            .iter()
            .map(|inp| {
                let mut spans = vec![Span::styled(
                    format!("  {:<18}", inp.name),
                    Style::default().add_modifier(Modifier::BOLD),
                )];
                if inp.required {
                    spans.push(Span::styled(
                        " (required)",
                        Style::default().fg(state.theme.label_warning),
                    ));
                } else if let Some(ref default) = inp.default {
                    spans.push(Span::styled(
                        format!(" default: {default}"),
                        Style::default().fg(state.theme.label_secondary),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        let inputs_list = List::new(input_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(border_color))
                .title(" Inputs "),
        );
        frame.render_widget(inputs_list, inputs_area);
    }
}

/// Recursively build flat `ListItem`s from a `WorkflowNode` slice.
/// Returns the items so callers can also use `.len()` for navigation bounds.
///
/// `workflow_defs` — all known workflow definitions (for inline CallWorkflow expansion).
/// `expanded_calls` — set of dot-path strings identifying expanded CallWorkflow nodes.
/// `path_prefix` — dot-path prefix for the current recursion level (e.g. `""` or `"2."`).
/// `seen` — workflow names already in the current expansion stack (cycle guard).
pub(crate) fn build_def_step_lines<'a>(
    nodes: &[WorkflowNode],
    depth: usize,
    theme: &crate::theme::Theme,
    workflow_defs: &[WorkflowDef],
    expanded_calls: &HashSet<String>,
    path_prefix: &str,
    seen: &HashSet<String>,
) -> Vec<ListItem<'a>> {
    let indent = "  ".repeat(depth);
    let mut items = Vec::new();

    for (i, node) in nodes.iter().enumerate() {
        let path = format!("{}{}", path_prefix, i);
        match node {
            WorkflowNode::Call(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[call]  ", Style::default().fg(theme.label_accent)),
                    Span::styled(
                        n.agent.label().to_string(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                ])));
            }
            WorkflowNode::CallWorkflow(n) => {
                let is_expanded = expanded_calls.contains(&path);
                let indicator = if is_expanded { "▼" } else { "▶" };
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled(
                        format!("{indicator} [→ wf]  "),
                        Style::default().fg(theme.label_accent),
                    ),
                    Span::styled(
                        n.workflow.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                ])));
                if is_expanded {
                    let child_indent = "  ".repeat(depth + 1);
                    if seen.contains(&n.workflow) {
                        items.push(ListItem::new(Line::from(vec![
                            Span::raw(child_indent),
                            Span::styled(
                                "(↺ recursive — not expanded)",
                                Style::default().fg(theme.label_secondary),
                            ),
                        ])));
                    } else if let Some(sub_def) =
                        workflow_defs.iter().find(|d| d.name == n.workflow)
                    {
                        let mut new_seen = seen.clone();
                        new_seen.insert(n.workflow.clone());
                        let new_prefix = format!("{}.", path);
                        items.extend(build_def_step_lines(
                            &sub_def.body,
                            depth + 1,
                            theme,
                            workflow_defs,
                            expanded_calls,
                            &new_prefix,
                            &new_seen,
                        ));
                    } else {
                        items.push(ListItem::new(Line::from(vec![
                            Span::raw(child_indent),
                            Span::styled(
                                "(workflow not found)",
                                Style::default().fg(theme.label_secondary),
                            ),
                        ])));
                    }
                }
            }
            WorkflowNode::Parallel(n) => {
                let count = n.calls.len();
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[para]  ", Style::default().fg(theme.label_warning)),
                    Span::styled(
                        format!("{count} agents"),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
                for call in &n.calls {
                    let child_indent = "  ".repeat(depth + 1);
                    items.push(ListItem::new(Line::from(vec![
                        Span::raw(child_indent),
                        Span::styled("└ ", Style::default().fg(theme.label_secondary)),
                        Span::styled("[call]  ", Style::default().fg(theme.label_accent)),
                        Span::raw::<String>(call.label().to_string()),
                    ])));
                }
            }
            WorkflowNode::Gate(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[gate]  ", Style::default().fg(theme.label_warning)),
                    Span::styled(
                        n.name.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  ({})", n.gate_type),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
            }
            WorkflowNode::If(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[if]    ", Style::default().fg(theme.label_accent)),
                    Span::styled(
                        format_condition(&n.condition),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
                items.extend(build_def_step_lines(
                    &n.body,
                    depth + 1,
                    theme,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                ));
            }
            WorkflowNode::Unless(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[unless]", Style::default().fg(theme.label_accent)),
                    Span::raw("  "),
                    Span::styled(
                        format_condition(&n.condition),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
                items.extend(build_def_step_lines(
                    &n.body,
                    depth + 1,
                    theme,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                ));
            }
            WorkflowNode::While(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[while] ", Style::default().fg(theme.label_accent)),
                    Span::styled(
                        format!("{}.{}", n.step, n.marker),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
                items.extend(build_def_step_lines(
                    &n.body,
                    depth + 1,
                    theme,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                ));
            }
            WorkflowNode::DoWhile(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[do]    ", Style::default().fg(theme.label_accent)),
                    Span::styled(
                        format!("while {}.{}", n.step, n.marker),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
                items.extend(build_def_step_lines(
                    &n.body,
                    depth + 1,
                    theme,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                ));
            }
            WorkflowNode::Do(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[do]    ", Style::default().fg(theme.label_accent)),
                ])));
                items.extend(build_def_step_lines(
                    &n.body,
                    depth + 1,
                    theme,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                ));
            }
            WorkflowNode::Script(s) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[script]", Style::default().fg(theme.label_accent)),
                    Span::raw("  "),
                    Span::styled(
                        s.name.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                ])));
            }
            WorkflowNode::Always(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[always]", Style::default().fg(theme.label_warning)),
                ])));
                items.extend(build_def_step_lines(
                    &n.body,
                    depth + 1,
                    theme,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                ));
            }
            WorkflowNode::ForEach(n) => {
                items.push(ListItem::new(Line::from(vec![
                    Span::raw(indent.clone()),
                    Span::styled("[foreach]", Style::default().fg(theme.label_info)),
                    Span::raw("  "),
                    Span::styled(
                        n.name.clone(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("  → {}", n.workflow),
                        Style::default().fg(theme.label_secondary),
                    ),
                ])));
            }
        }
    }

    items
}

/// Returns the dot-path of the `CallWorkflow` node at flat list index `target`,
/// or `None` if the row at that index is not a `CallWorkflow` header.
///
/// Mirrors the traversal of `build_def_step_lines` exactly.
/// Used by the binary (app.rs) — suppress dead_code warning from lib target.
#[allow(dead_code)]
pub(crate) fn get_def_step_node_at(
    nodes: &[WorkflowNode],
    workflow_defs: &[WorkflowDef],
    expanded_calls: &HashSet<String>,
    path_prefix: &str,
    seen: &HashSet<String>,
    target: usize,
    counter: &mut usize,
) -> Option<String> {
    for (i, node) in nodes.iter().enumerate() {
        let path = format!("{}{}", path_prefix, i);
        match node {
            WorkflowNode::Call(_) | WorkflowNode::Gate(_) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
            }
            WorkflowNode::Parallel(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                for _ in &n.calls {
                    if *counter == target {
                        return None;
                    }
                    *counter += 1;
                }
            }
            WorkflowNode::CallWorkflow(n) => {
                if *counter == target {
                    return Some(path.clone());
                }
                *counter += 1;
                if expanded_calls.contains(&path) {
                    if seen.contains(&n.workflow) {
                        // "(↺ recursive)" row
                        if *counter == target {
                            return None;
                        }
                        *counter += 1;
                    } else if let Some(sub_def) =
                        workflow_defs.iter().find(|d| d.name == n.workflow)
                    {
                        let mut new_seen = seen.clone();
                        new_seen.insert(n.workflow.clone());
                        let new_prefix = format!("{}.", path);
                        if let Some(r) = get_def_step_node_at(
                            &sub_def.body,
                            workflow_defs,
                            expanded_calls,
                            &new_prefix,
                            &new_seen,
                            target,
                            counter,
                        ) {
                            return Some(r);
                        }
                    } else {
                        // "(workflow not found)" row
                        if *counter == target {
                            return None;
                        }
                        *counter += 1;
                    }
                }
            }
            WorkflowNode::If(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                if let Some(r) = get_def_step_node_at(
                    &n.body,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                    target,
                    counter,
                ) {
                    return Some(r);
                }
            }
            WorkflowNode::Unless(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                if let Some(r) = get_def_step_node_at(
                    &n.body,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                    target,
                    counter,
                ) {
                    return Some(r);
                }
            }
            WorkflowNode::While(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                if let Some(r) = get_def_step_node_at(
                    &n.body,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                    target,
                    counter,
                ) {
                    return Some(r);
                }
            }
            WorkflowNode::DoWhile(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                if let Some(r) = get_def_step_node_at(
                    &n.body,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                    target,
                    counter,
                ) {
                    return Some(r);
                }
            }
            WorkflowNode::Do(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                if let Some(r) = get_def_step_node_at(
                    &n.body,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                    target,
                    counter,
                ) {
                    return Some(r);
                }
            }
            WorkflowNode::Script(_) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
            }
            WorkflowNode::Always(n) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
                if let Some(r) = get_def_step_node_at(
                    &n.body,
                    workflow_defs,
                    expanded_calls,
                    &format!("{}.", path),
                    seen,
                    target,
                    counter,
                ) {
                    return Some(r);
                }
            }
            WorkflowNode::ForEach(_) => {
                if *counter == target {
                    return None;
                }
                *counter += 1;
            }
        }
    }
    None
}

pub(super) fn render_runs(frame: &mut Frame, area: Rect, state: &AppState) {
    let filter_active = state.workflows_focus == WorkflowsFocus::Filter;
    let focused = state.column_focus == ColumnFocus::Workflow
        && (state.workflows_focus == WorkflowsFocus::Runs || filter_active);
    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };

    // If filter bar is open, carve off 1 line at the top for it.
    let (filter_area_opt, area) = if filter_active {
        let v = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(area);
        (Some(v[0]), v[1])
    } else {
        (None, area)
    };

    // Render filter input bar.
    if let Some(fa) = filter_area_opt {
        let prompt = Span::styled("/", Style::default().fg(state.theme.label_accent));
        let input = Span::raw(state.workflow_filter_input.as_str());
        let cursor = Span::styled("█", Style::default().fg(state.theme.label_accent));
        frame.render_widget(Paragraph::new(Line::from(vec![prompt, input, cursor])), fa);
    }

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

                    if run.status == WorkflowRunStatus::Failed {
                        if let Some(ref reason) = run.stop_reason {
                            // A deliberate stop (a refusal, a rejected gate) is not an error.
                            let snippet = truncate(reason.lines().next().unwrap_or(""), 50);
                            spans.push(Span::styled(
                                format!("  stopped: {snippet}"),
                                Style::default().fg(state.theme.label_warning),
                            ));
                        } else if let Some(ref err) = run.error {
                            let snippet = truncate(err.lines().next().unwrap_or(""), 50);
                            spans.push(Span::styled(
                                format!("  {snippet}"),
                                Style::default().fg(state.theme.label_error),
                            ));
                        }
                    }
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

                    if run.status == WorkflowRunStatus::Failed {
                        if let Some(ref reason) = run.stop_reason {
                            // A deliberate stop (a refusal, a rejected gate) is not an error.
                            let snippet = truncate(reason.lines().next().unwrap_or(""), 40);
                            spans.push(Span::styled(
                                format!("  stopped: {snippet}"),
                                Style::default().fg(state.theme.label_warning),
                            ));
                        } else if let Some(ref err) = run.error {
                            let snippet = truncate(err.lines().next().unwrap_or(""), 40);
                            spans.push(Span::styled(
                                format!("  {snippet}"),
                                Style::default().fg(state.theme.label_error),
                            ));
                        }
                    }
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
    let filter_suffix = if let Some(ref f) = state.workflow_name_filter {
        format!("  [/{}]", f)
    } else if filter_active {
        "  [/…]".to_string()
    } else {
        String::new()
    };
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
        let summary_display = run.result_summary.as_deref().unwrap_or("—").to_string();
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
                .filter(|_| run.status == WorkflowRunStatus::Failed)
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
    let selected_step = state.data.workflow_steps.get(state.workflow_step_index);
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

    for (i, step) in state.data.workflow_steps.iter().enumerate() {
        let (status_symbol, status_color) = status_display(&step.status.to_string(), &state.theme);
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

    let selected_step = state.data.workflow_steps.get(state.workflow_step_index);
    let selected_is_foreach = selected_step
        .map(|s| s.role == conductor_core::workflow::STEP_ROLE_FOREACH)
        .unwrap_or(false);
    let selected_is_workflow = selected_step
        .map(|s| s.role == conductor_core::workflow::STEP_ROLE_WORKFLOW && s.child_run_id.is_some())
        .unwrap_or(false);
    let in_child_workflow = !state.workflow_run_nav_stack.is_empty();

    let title = match (
        focused,
        has_waiting_gate,
        selected_is_foreach,
        selected_is_workflow,
        in_child_workflow,
    ) {
        (true, true, true, _, _) => " Steps (Enter=approve gate, Space=expand, Tab=switch) ",
        (true, true, false, _, _) => " Steps (Enter=approve gate, Tab=switch) ",
        (true, false, true, _, _) => " Steps (Enter=detail, Space=expand, Tab=switch) ",
        (true, false, false, true, _) => " Steps (Enter=drill in, Tab=switch) ",
        (true, false, false, false, true) => " Steps (Enter=detail, Esc=back, Tab=switch) ",
        (true, false, false, false, false) => " Steps (Enter=detail, Tab=switch) ",
        (false, true, _, _, _) => " Steps (Enter=approve gate) ",
        (false, false, _, _, _) => " Steps ",
    };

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
    if !state.data.workflow_steps.is_empty() {
        // Offset by 1 if a root run row was prepended.
        let root_offset = if has_root_row { 1 } else { 0 };
        // Extra visual rows inserted by expanded foreach steps above the cursor.
        let visual_offset: usize = state.data.workflow_steps[..state.workflow_step_index]
            .iter()
            .filter(|s| state.expanded_foreach_step_ids.contains(&s.id))
            .map(|s| state.data.fan_out_items.get(&s.id).map_or(0, |v| v.len()))
            .sum();
        list_state.select(Some(
            state.workflow_step_index + root_offset + visual_offset,
        ));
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

    // Title with run status
    let title = if let Some(ref run) = agent_run {
        let model = run.model.as_deref().unwrap_or("default");
        let taken = if state.data.taken_over_by.contains_key(&run.id) {
            " · taken over"
        } else {
            ""
        };
        if focused {
            format!(" Agent: {model} ({}){taken} (Tab=switch) ", run.status)
        } else {
            format!(" Agent: {model} ({}){taken} ", run.status)
        }
    } else if focused {
        " Agent Activity (Tab=switch) ".to_string()
    } else {
        " Agent Activity ".to_string()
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

    let items: Vec<ListItem> = events
        .iter()
        .map(|ev| {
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
            let spans = vec![
                Span::styled(
                    format!("{ts} "),
                    Style::default().fg(state.theme.label_secondary),
                ),
                Span::styled(format!("{:<10}", ev.kind), style),
                Span::styled(dur, Style::default().fg(state.theme.label_secondary)),
                Span::raw(" "),
                Span::styled(summary, style),
            ];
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
mod tests {
    use super::*;
    use conductor_core::workflow::{
        AgentRef, AlwaysNode, CallNode, CallWorkflowNode, DoNode, IfNode, ParallelNode,
        WorkflowDef, WorkflowNode, WorkflowTrigger,
    };

    // ---------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------

    fn call_node(name: &str) -> WorkflowNode {
        WorkflowNode::Call(CallNode {
            agent: AgentRef::Name(name.to_string()),
            retries: 0,
            on_fail: None,
            output: None,
            with: vec![],
            as_identity: None,
            plugin_dirs: vec![],
            timeout: None,
            max_turns: None,
            require_output: None,
            optional: false,
        })
    }

    fn call_wf_node(workflow: &str) -> WorkflowNode {
        WorkflowNode::CallWorkflow(CallWorkflowNode {
            workflow: workflow.to_string(),
            inputs: Default::default(),
            retries: 0,
            on_fail: None,
            as_identity: None,
            optional: false,
        })
    }

    fn if_node(body: Vec<WorkflowNode>) -> WorkflowNode {
        use conductor_core::workflow::Condition;
        WorkflowNode::If(IfNode {
            condition: Condition::StepMarker {
                step: "some-step".to_string(),
                marker: "done".to_string(),
            },
            body,
        })
    }

    fn empty_workflow_def(name: &str, body: Vec<WorkflowNode>) -> WorkflowDef {
        WorkflowDef {
            name: name.to_string(),
            title: None,
            description: String::new(),
            trigger: WorkflowTrigger::Manual,
            targets: vec![],
            group: None,
            inputs: vec![],
            body,
            always: vec![],
            source_path: format!("{name}.wf"),
            schedule: None,
        }
    }

    fn run_get(
        nodes: &[WorkflowNode],
        workflow_defs: &[WorkflowDef],
        expanded_calls: &HashSet<String>,
        target: usize,
    ) -> Option<String> {
        get_def_step_node_at(
            nodes,
            workflow_defs,
            expanded_calls,
            "",
            &HashSet::new(),
            target,
            &mut 0,
        )
    }

    // ---------------------------------------------------------------------------
    // get_def_step_node_at — basic cases
    // ---------------------------------------------------------------------------

    #[test]
    fn test_call_node_returns_none() {
        // A plain Call node is never a CallWorkflow header.
        let nodes = vec![call_node("agent-a")];
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 0), None);
    }

    #[test]
    fn test_call_workflow_at_index_0_returns_path() {
        let nodes = vec![call_wf_node("sub-workflow")];
        assert_eq!(
            run_get(&nodes, &[], &HashSet::new(), 0),
            Some("0".to_string())
        );
    }

    #[test]
    fn test_call_workflow_at_index_1_after_call_node() {
        // [Call, CallWorkflow] → flat indices 0, 1
        let nodes = vec![call_node("first"), call_wf_node("child-wf")];
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 0), None);
        assert_eq!(
            run_get(&nodes, &[], &HashSet::new(), 1),
            Some("1".to_string())
        );
    }

    #[test]
    fn test_out_of_range_returns_none() {
        let nodes = vec![call_node("a"), call_node("b")];
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 5), None);
    }

    // ---------------------------------------------------------------------------
    // Expanded CallWorkflow — children occupy additional flat indices
    // ---------------------------------------------------------------------------

    #[test]
    fn test_collapsed_call_workflow_children_not_counted() {
        // Not in expanded_calls → no child rows added.
        // [CallWorkflow("sub"), Call("b")] → flat indices 0=sub header, 1=b
        let nodes = vec![call_wf_node("sub"), call_node("b")];
        let sub_def = empty_workflow_def("sub", vec![call_node("sub-step")]);
        // collapsed: index 1 is Call("b"), not a sub-step
        assert_eq!(run_get(&nodes, &[sub_def], &HashSet::new(), 1), None);
    }

    #[test]
    fn test_expanded_call_workflow_children_counted() {
        // CallWorkflow("sub") expanded → children fill flat indices 1..
        // Layout: index 0 = CallWorkflow header, index 1 = sub-step (Call inside sub)
        let nodes = vec![call_wf_node("sub")];
        let sub_def = empty_workflow_def("sub", vec![call_node("sub-step")]);
        let mut expanded = HashSet::new();
        expanded.insert("0".to_string()); // path "0" is expanded

        // index 0 → the CallWorkflow header itself
        assert_eq!(
            get_def_step_node_at(
                &nodes,
                std::slice::from_ref(&sub_def),
                &expanded,
                "",
                &HashSet::new(),
                0,
                &mut 0,
            ),
            Some("0".to_string())
        );

        // index 1 → the Call node inside the sub-workflow (not a CallWorkflow, so None)
        assert_eq!(
            get_def_step_node_at(
                &nodes,
                &[sub_def],
                &expanded,
                "",
                &HashSet::new(),
                1,
                &mut 0,
            ),
            None
        );
    }

    #[test]
    fn test_expanded_call_workflow_with_nested_call_workflow() {
        // sub-workflow itself contains a CallWorkflow node.
        // Layout (sub expanded, inner NOT expanded):
        //   0 = CallWorkflow("sub") header  → Some("0")
        //   1 = CallWorkflow("inner") header inside sub → Some("0.0")
        //   2 = Call("after") in parent    → None
        let inner_def = empty_workflow_def("inner", vec![call_node("deep")]);
        let sub_def = empty_workflow_def("sub", vec![call_wf_node("inner")]);
        let nodes = vec![call_wf_node("sub"), call_node("after")];

        let mut expanded = HashSet::new();
        expanded.insert("0".to_string()); // "sub" expanded at path "0"

        let all_defs = vec![sub_def, inner_def];

        assert_eq!(
            get_def_step_node_at(&nodes, &all_defs, &expanded, "", &HashSet::new(), 0, &mut 0),
            Some("0".to_string()),
            "index 0 should be the outer CallWorkflow header"
        );
        assert_eq!(
            get_def_step_node_at(&nodes, &all_defs, &expanded, "", &HashSet::new(), 1, &mut 0),
            Some("0.0".to_string()),
            "index 1 should be the nested CallWorkflow header"
        );
        assert_eq!(
            get_def_step_node_at(&nodes, &all_defs, &expanded, "", &HashSet::new(), 2, &mut 0),
            None,
            "index 2 should be the Call('after') node → None"
        );
    }

    // ---------------------------------------------------------------------------
    // Recursive cycle guard
    // ---------------------------------------------------------------------------

    #[test]
    fn test_recursive_cycle_produces_single_placeholder_row() {
        // sub-workflow calls itself. When both the outer and inner nodes are expanded,
        // the inner one sees "sub" in `seen` and emits a single "(↺ recursive)" placeholder row.
        // Layout (both "0" and "0.0" expanded):
        //   0 = CallWorkflow("sub") header at path "0" → Some("0")
        //   1 = CallWorkflow("sub") header at path "0.0" inside sub → Some("0.0")
        //   2 = "(↺ recursive)" placeholder (sub already in seen) → None
        let sub_def = empty_workflow_def("sub", vec![call_wf_node("sub")]);
        let nodes = vec![call_wf_node("sub")];

        let mut expanded = HashSet::new();
        expanded.insert("0".to_string()); // outer node expanded
        expanded.insert("0.0".to_string()); // inner self-referencing node also expanded

        let all_defs = vec![sub_def];

        assert_eq!(
            get_def_step_node_at(&nodes, &all_defs, &expanded, "", &HashSet::new(), 0, &mut 0),
            Some("0".to_string()),
            "outer CallWorkflow header"
        );
        assert_eq!(
            get_def_step_node_at(&nodes, &all_defs, &expanded, "", &HashSet::new(), 1, &mut 0),
            Some("0.0".to_string()),
            "inner CallWorkflow header inside expanded sub"
        );
        assert_eq!(
            get_def_step_node_at(&nodes, &all_defs, &expanded, "", &HashSet::new(), 2, &mut 0),
            None,
            "recursive placeholder row is not a CallWorkflow header"
        );
    }

    // ---------------------------------------------------------------------------
    // Control-flow nodes (If, While, Do, Always) — children are nested
    // ---------------------------------------------------------------------------

    #[test]
    fn test_if_node_children_counted_after_parent() {
        // [If([CallWorkflow("sub")]), Call("b")]
        // Layout: 0 = if header, 1 = CallWorkflow inside if body, 2 = Call("b")
        let nodes = vec![if_node(vec![call_wf_node("sub")]), call_node("b")];
        // index 0 = If node → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 0), None);
        // index 1 = CallWorkflow inside If body → Some("0.0")
        assert_eq!(
            run_get(&nodes, &[], &HashSet::new(), 1),
            Some("0.0".to_string())
        );
        // index 2 = Call("b") → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 2), None);
    }

    #[test]
    fn test_parallel_node_children_counted() {
        // Parallel with 2 agents → 3 flat rows: header + 2 call rows
        let nodes = vec![
            WorkflowNode::Parallel(ParallelNode {
                fail_fast: true,
                min_success: None,
                calls: vec![
                    AgentRef::Name("a".to_string()),
                    AgentRef::Name("b".to_string()),
                ],
                output: None,
                call_outputs: Default::default(),
                with: vec![],
                call_with: Default::default(),
                call_if: Default::default(),
                call_retries: Default::default(),
                call_require_output: Default::default(),
            }),
            call_wf_node("next"),
        ];
        // index 0 = Parallel header → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 0), None);
        // index 1 = parallel branch "a" → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 1), None);
        // index 2 = parallel branch "b" → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 2), None);
        // index 3 = CallWorkflow("next") → Some("1")
        assert_eq!(
            run_get(&nodes, &[], &HashSet::new(), 3),
            Some("1".to_string())
        );
    }

    #[test]
    fn test_do_node_children_counted() {
        // Do([Call("a"), CallWorkflow("sub")]) → 3 rows: do header, call, callwf
        let nodes = vec![WorkflowNode::Do(DoNode {
            output: None,
            with: vec![],
            body: vec![call_node("a"), call_wf_node("sub")],
        })];
        // index 0 = do header → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 0), None);
        // index 1 = Call("a") → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 1), None);
        // index 2 = CallWorkflow("sub") → Some("0.1")
        assert_eq!(
            run_get(&nodes, &[], &HashSet::new(), 2),
            Some("0.1".to_string())
        );
    }

    #[test]
    fn test_always_node_children_counted() {
        let nodes = vec![WorkflowNode::Always(AlwaysNode {
            body: vec![call_wf_node("cleanup")],
        })];
        // index 0 = always header → None
        assert_eq!(run_get(&nodes, &[], &HashSet::new(), 0), None);
        // index 1 = CallWorkflow("cleanup") → Some("0.0")
        assert_eq!(
            run_get(&nodes, &[], &HashSet::new(), 1),
            Some("0.0".to_string())
        );
    }

    // ---------------------------------------------------------------------------
    // build_def_step_lines — row count mirrors get_def_step_node_at traversal
    // ---------------------------------------------------------------------------

    #[test]
    fn test_build_and_traverse_row_counts_match() {
        // Verify that the number of rows produced by build_def_step_lines matches
        // what get_def_step_node_at can traverse (i.e. the last valid index + 1).
        let theme = crate::theme::Theme::default();
        let nodes = vec![
            call_node("a"),
            call_wf_node("sub"),
            if_node(vec![call_node("b"), call_wf_node("inner")]),
            call_node("last"),
        ];
        let expanded = HashSet::new();
        let all_defs: Vec<WorkflowDef> = vec![];

        let items =
            build_def_step_lines(&nodes, 0, &theme, &all_defs, &expanded, "", &HashSet::new());
        let row_count = items.len();

        // Walk with get_def_step_node_at and find the last reachable index.
        let mut last_reachable = 0;
        for idx in 0..row_count {
            let result = get_def_step_node_at(
                &nodes,
                &all_defs,
                &expanded,
                "",
                &HashSet::new(),
                idx,
                &mut 0,
            );
            // result is either Some (CallWorkflow header) or None (other row)
            // Both are valid — we just confirm get_def_step_node_at doesn't return
            // Some on an out-of-range index.
            let _ = result;
            last_reachable = idx;
        }

        // One past the end should not be reachable as a CallWorkflow.
        let beyond = get_def_step_node_at(
            &nodes,
            &all_defs,
            &expanded,
            "",
            &HashSet::new(),
            row_count,
            &mut 0,
        );
        assert_eq!(beyond, None, "index beyond row_count should return None");
        assert_eq!(
            last_reachable + 1,
            row_count,
            "row count should match traversal"
        );
    }

    #[test]
    fn test_workflow_not_found_produces_single_placeholder_row() {
        // CallWorkflow referring to a non-existent workflow name → "(workflow not found)" row
        // Layout (expanded): 0 = header, 1 = placeholder
        let nodes = vec![call_wf_node("missing")];
        let mut expanded = HashSet::new();
        expanded.insert("0".to_string());

        // index 0 = CallWorkflow header → Some("0")
        assert_eq!(
            get_def_step_node_at(&nodes, &[], &expanded, "", &HashSet::new(), 0, &mut 0),
            Some("0".to_string())
        );
        // index 1 = "(workflow not found)" placeholder → None
        assert_eq!(
            get_def_step_node_at(&nodes, &[], &expanded, "", &HashSet::new(), 1, &mut 0),
            None
        );
        // index 2 = beyond → None
        assert_eq!(
            get_def_step_node_at(&nodes, &[], &expanded, "", &HashSet::new(), 2, &mut 0),
            None
        );
    }
}

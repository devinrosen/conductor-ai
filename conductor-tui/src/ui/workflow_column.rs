use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::Frame;

use crate::state::{AppState, WorkflowsFocus};

/// Render the persistent workflow column: Needs you (top, when there is anything to show)
/// and Runs filling the rest.
pub fn render_workflow_column(frame: &mut Frame, area: Rect, state: &AppState) {
    if !state.workflow_column_visible || area.width < 20 {
        return;
    }

    // The Needs you pane: its rows and the resource summary line, when there is either.
    let needs_you = &state.needs_you;
    let has_gates = !needs_you.rows.is_empty()
        || needs_you.resource_summary.is_some()
        || needs_you.error.is_some();
    if !has_gates {
        super::workflows::render_runs(frame, area, state);
        return;
    }

    let lines = needs_you.rows.len() + usize::from(needs_you.resource_summary.is_some());
    let gate_height = (lines as u16 + 2).max(3).min(area.height / 4);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(gate_height), Constraint::Min(0)])
        .split(area);

    let gates_focused = state.workflows_focus == WorkflowsFocus::Gates;
    super::needs_you::render_needs_you(frame, chunks[0], state, gates_focused);
    super::workflows::render_runs(frame, chunks[1], state);
}

/// Render a view split into a content pane (65%) and the persistent workflow column (35%).
/// Falls back to full-width content when the workflow column is hidden or the terminal is too narrow.
pub fn render_with_workflow_column(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    render_content: impl Fn(&mut Frame, Rect, &AppState),
) {
    if state.workflow_column_visible && area.width >= 80 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(65), Constraint::Percentage(35)])
            .split(area);
        render_content(frame, cols[0], state);
        render_workflow_column(frame, cols[1], state);
    } else {
        render_content(frame, area, state);
    }
}

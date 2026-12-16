use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};
use ratatui::Frame;

use crate::state::AppState;
use crate::ui::common::{format_elapsed, truncate};

/// Render the Needs you pane at the top of the workflow column: one row per open person
/// request (`<label>  <repo>#<ticket>  <asks>  <claim note>  <waited-for>`), oldest first, and
/// the resource waits as one dim last line. Renders nothing when there is neither.
pub fn render_needs_you(frame: &mut Frame, area: Rect, state: &AppState, focused: bool) {
    let view = &state.needs_you;
    if view.rows.is_empty() && view.resource_summary.is_none() && view.error.is_none() {
        return;
    }

    let border_color = if focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };
    // Inside the borders.
    let inner_width = area.width.saturating_sub(2) as usize;

    let mut items: Vec<ListItem> = view
        .rows
        .iter()
        .map(|row| {
            let elapsed = format_elapsed(&row.since);
            let claim = row.claim_note.as_deref().map(|n| truncate(n, 30));
            // What is left for `asks` after the other spans and their two-space gaps.
            let used = row.label.chars().count()
                + 2
                + row.subject.chars().count()
                + 2
                + claim.as_ref().map_or(0, |c| c.chars().count() + 2)
                + if elapsed.is_empty() {
                    0
                } else {
                    elapsed.chars().count() + 2
                };
            let asks = truncate(&row.asks, inner_width.saturating_sub(used).max(12));

            let mut spans = vec![
                Span::styled(row.label, Style::default().fg(state.theme.group_header)),
                Span::raw("  "),
                Span::styled(
                    row.subject.as_str(),
                    Style::default().fg(state.theme.label_secondary),
                ),
                Span::raw("  "),
                Span::raw(asks),
            ];
            if let Some(claim) = claim {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    claim,
                    Style::default().add_modifier(Modifier::DIM),
                ));
            }
            if !elapsed.is_empty() {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    elapsed,
                    Style::default().fg(state.theme.label_accent),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    if let Some(summary) = &view.resource_summary {
        items.push(ListItem::new(Line::from(Span::styled(
            truncate(summary, inner_width),
            Style::default().add_modifier(Modifier::DIM),
        ))));
    }

    let selected = view
        .rows
        .len()
        .checked_sub(1)
        .map(|last| state.needs_you_index.min(last));

    // Context-sensitive action hint for the selected row.
    let mut title: String = match selected.filter(|_| focused) {
        Some(i) => format!(" Needs you  {} ", view.rows[i].target.hint()),
        None => " Needs you ".to_string(),
    };
    if let Some(error) = &view.error {
        title = format!("{}(refresh failed: {}) ", title, truncate(error, 60));
    }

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
    if focused {
        // The summary line is never selected.
        list_state.select(selected);
    }
    frame.render_stateful_widget(list, area, &mut list_state);
}

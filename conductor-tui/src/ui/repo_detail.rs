use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use conductor_core::github::GithubPr;

use super::common::{reserve_search_bar, search_title_suffix};
use super::helpers::{shorten_paths, visual_idx_with_headers};
use crate::state::{AppState, ColumnFocus, RepoDetailFocus, SearchPane, TreePosition};

fn pr_group_key(pr: &GithubPr) -> &'static str {
    if pr.is_draft {
        "Draft"
    } else {
        match pr.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => "Changes Requested",
            Some("APPROVED") => "Approved",
            _ => "Review Required",
        }
    }
}

pub fn render(frame: &mut Frame, area: Rect, state: &AppState) {
    super::workflow_column::render_with_workflow_column(frame, area, state, render_content);
}

fn render_content(frame: &mut Frame, area: Rect, state: &AppState) {
    let repo = state
        .selected_repo_id
        .as_ref()
        .and_then(|id| state.data.repos.iter().find(|r| &r.id == id));

    let Some(repo) = repo else {
        let msg = Paragraph::new("No repo selected").block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Repo Detail "),
        );
        frame.render_widget(msg, area);
        return;
    };

    // Worktrees pane: sized to content, capped at 1/3 of available height.
    let wt_search_bar_rows = u16::from(state.search(SearchPane::RepoWorktrees).editing);
    let wt_height = (state.detail_worktrees.len() as u16 + 2 + wt_search_bar_rows)
        .max(3)
        .min(area.height / 3);

    // PRs pane: count visual rows (group headers + items), capped at 1/4 of height.
    let pr_visual_rows = {
        let mut count = 0u16;
        let mut prev_group = "";
        for pr in &state.filtered_detail_prs {
            let g = pr_group_key(pr);
            if g != prev_group {
                count += 1;
                prev_group = g;
            }
            count += 1;
        }
        count + u16::from(state.search(SearchPane::RepoPrs).editing)
    };
    let pr_height = (pr_visual_rows + 2).max(3).min(area.height / 4);

    // Layout: Info | Worktrees | PRs | Tickets (tickets fill the rest)
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(9),
            Constraint::Length(wt_height),
            Constraint::Length(pr_height),
            Constraint::Min(3),
        ])
        .split(area);

    // Repo info header
    let info_focused = state.column_focus == ColumnFocus::Content
        && state.repo_detail_focus == RepoDetailFocus::Info;
    let info_border_color = if info_focused {
        state.theme.border_focused
    } else {
        state.theme.border_inactive
    };
    let home_dir = dirs::home_dir();
    let home_str = home_dir.as_deref().and_then(|p| p.to_str());

    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled(
                "Repo:          ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::styled(&repo.slug, Style::default().add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled(
                "Remote:        ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::raw(&repo.remote_url),
        ]),
        Line::from(vec![
            Span::styled(
                "Branch:        ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::raw(&repo.default_branch),
        ]),
        Line::from(vec![
            Span::styled(
                "Path:          ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::raw(shorten_paths(&repo.local_path, "", home_str)),
        ]),
        Line::from(vec![
            Span::styled(
                "Worktrees Dir: ",
                Style::default().fg(state.theme.label_secondary),
            ),
            Span::raw(shorten_paths(&repo.workspace_dir, "", home_str)),
        ]),
        Line::from(vec![
            Span::styled(
                "Model:         ",
                Style::default().fg(state.theme.label_secondary),
            ),
            match repo.model.as_deref() {
                Some(m) => Span::raw(m.to_string()),
                None => Span::styled(
                    "(not set)",
                    Style::default().fg(state.theme.label_secondary),
                ),
            },
            Span::styled(
                " (press Enter to change)",
                Style::default().fg(state.theme.label_secondary),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "Agent Issues:  ",
                Style::default().fg(state.theme.label_secondary),
            ),
            if repo.allow_agent_issue_creation {
                Span::styled("Enabled", Style::default().fg(state.theme.status_completed))
            } else {
                Span::styled("Disabled", Style::default().fg(state.theme.label_secondary))
            },
            Span::styled(
                " (press Enter to toggle)",
                Style::default().fg(state.theme.label_secondary),
            ),
        ]),
    ];

    // Apply highlight to the focused row when info pane is focused
    if info_focused {
        let row = state.repo_detail_info_row;
        if let Some(line) = lines.get_mut(row) {
            *line = std::mem::take(line).style(Style::default().add_modifier(Modifier::REVERSED));
        }
    }

    let info = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(info_border_color))
            .title(" Info "),
    );

    frame.render_widget(info, layout[0]);

    // Scoped worktrees
    let wt_focused = state.column_focus == ColumnFocus::Content
        && state.repo_detail_focus == RepoDetailFocus::Worktrees;
    let wt_border = if wt_focused {
        Style::default().fg(state.theme.border_focused)
    } else {
        Style::default().fg(state.theme.border_inactive)
    };
    let wt_items: Vec<ListItem> = state
        .detail_worktrees
        .iter()
        .enumerate()
        .map(|(i, wt)| {
            let prefix = state
                .detail_wt_tree_positions
                .get(i)
                .map(|pos| pos.to_prefix())
                .unwrap_or_default();
            super::common::worktree_list_item_with_prefix(wt, state, None, true, &prefix)
        })
        .collect();

    let wt_title = format!(
        " Worktrees{} ",
        search_title_suffix(state, SearchPane::RepoWorktrees)
    );
    let wt_list = List::new(wt_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(wt_border)
                .title(wt_title),
        )
        .highlight_style(
            Style::default()
                .bg(state.theme.highlight_bg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("");

    let mut wt_state = ListState::default();
    if wt_focused && !state.detail_worktrees.is_empty() {
        wt_state.select(Some(state.detail_wt_index));
    }
    let wt_area = reserve_search_bar(frame, layout[1], state, SearchPane::RepoWorktrees);
    frame.render_stateful_widget(wt_list, wt_area, &mut wt_state);

    // Scoped tickets
    let ticket_focused = state.column_focus == ColumnFocus::Content
        && state.repo_detail_focus == RepoDetailFocus::Tickets;
    let ticket_border = if ticket_focused {
        Style::default().fg(state.theme.border_focused)
    } else {
        Style::default().fg(state.theme.border_inactive)
    };
    let detail_filter = state.search_query(SearchPane::RepoTickets);

    // Compute column widths from the same closed-ticket-filtered set that is
    // shown, but ignoring the text query so widths stay stable while typing.
    const MAX_ASSIGNEE_DISPLAY: usize = 20;
    let width_tickets = state
        .detail_tickets
        .iter()
        .filter(|t| state.show_closed_tickets || t.state != "closed");
    let id_width = width_tickets
        .clone()
        .map(|t| t.source_id.len())
        .max()
        .unwrap_or(4);
    let assignee_width = width_tickets
        .map(|t| match t.assignee.as_deref() {
            Some(login) => (login.len() + 1).min(MAX_ASSIGNEE_DISPLAY), // +1 for @
            None => "unclaimed".len(),
        })
        .max()
        .unwrap_or("unclaimed".len());

    let has_source = state
        .selected_repo_id
        .as_ref()
        .and_then(|id| state.data.repo_has_issue_source.get(id))
        .copied()
        .unwrap_or(false);

    let mut ticket_items: Vec<ListItem> = state
        .filtered_detail_tickets
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let default_pos = TreePosition::default();
            let pos = state
                .detail_ticket_tree_positions
                .get(i)
                .unwrap_or(&default_pos);

            let is_parent = pos.is_parent;
            let is_collapsed = state.collapsed_ticket_ids.contains(&t.id);

            let is_blocked = state
                .data
                .ticket_dependencies
                .get(&t.id)
                .is_some_and(|d| d.is_actively_blocked());

            let tree_prefix = pos.to_prefix();
            let toggle_glyph = if is_parent {
                if is_collapsed {
                    "▶ "
                } else {
                    "▼ "
                }
            } else {
                ""
            };

            let mut spans: Vec<Span> = Vec::new();

            if !tree_prefix.is_empty() {
                spans.push(Span::styled(
                    tree_prefix,
                    Style::default().fg(state.theme.label_secondary),
                ));
            }
            if !toggle_glyph.is_empty() {
                spans.push(Span::raw(toggle_glyph));
            }
            if is_blocked {
                spans.push(Span::styled(
                    "⊘ ",
                    Style::default().fg(state.theme.label_error),
                ));
            } else {
                spans.push(super::common::ticket_worktree_dot_span(state, &t.id));
            }
            let id_str = super::common::truncate(&t.source_id, id_width);
            spans.push(Span::styled(
                format!("#{:<width$} ", id_str, width = id_width),
                Style::default().fg(state.theme.group_header),
            ));

            match &t.assignee {
                Some(login) => {
                    let login_str =
                        super::common::truncate(login, assignee_width.saturating_sub(1));
                    spans.push(Span::styled(
                        format!(
                            "@{:<width$} ",
                            login_str,
                            width = assignee_width.saturating_sub(1)
                        ),
                        Style::default().fg(state.theme.label_secondary),
                    ));
                }
                None => {
                    spans.push(Span::styled(
                        format!("{:<width$} ", "unclaimed", width = assignee_width),
                        Style::default().add_modifier(Modifier::DIM),
                    ));
                }
            }
            spans.push(Span::raw(&t.title));
            let labels = state
                .data
                .ticket_labels
                .get(&t.id)
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            spans.extend(super::common::ticket_label_spans_compact(
                labels,
                &state.theme,
            ));
            spans.extend(super::common::ticket_agent_total_spans(
                state, &t.id, "  ", false,
            ));
            ListItem::new(Line::from(spans))
        })
        .collect();
    if !has_source {
        ticket_items.insert(
            0,
            ListItem::new(Line::from(Span::styled(
                "⚠ No issue source configured. Press M to manage sources.",
                Style::default().fg(state.theme.label_warning),
            ))),
        );
    }

    let hiding = !state.show_closed_tickets;
    let sort_frag = state.detail_ticket_sort.title_fragment();
    let ticket_title = match (
        detail_filter.as_deref().filter(|f| !f.is_empty()),
        hiding,
        sort_frag,
    ) {
        (None, false, None) => " Tickets ".to_string(),
        (None, false, Some(s)) => format!(" Tickets ({s}) "),
        (None, true, None) => " Tickets (hiding closed) ".to_string(),
        (None, true, Some(s)) => format!(" Tickets (hiding closed, {s}) "),
        (Some(f), false, None) => format!(" Tickets (/{f}) "),
        (Some(f), false, Some(s)) => format!(" Tickets (/{f}) ({s}) "),
        (Some(f), true, None) => format!(" Tickets (/{f}) (hiding closed) "),
        (Some(f), true, Some(s)) => format!(" Tickets (/{f}) (hiding closed, {s}) "),
    };

    let ticket_list = List::new(ticket_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(ticket_border)
                .title(ticket_title),
        )
        .highlight_style(
            Style::default()
                .bg(state.theme.highlight_bg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("");

    let mut ticket_state = ListState::default();
    if ticket_focused && !state.filtered_detail_tickets.is_empty() {
        ticket_state.select(Some(state.detail_ticket_index));
    }
    let ticket_area = reserve_search_bar(frame, layout[3], state, SearchPane::RepoTickets);
    frame.render_stateful_widget(ticket_list, ticket_area, &mut ticket_state);

    // PRs pane
    let pr_focused = state.column_focus == ColumnFocus::Content
        && state.repo_detail_focus == RepoDetailFocus::Prs;
    let pr_border = if pr_focused {
        Style::default().fg(state.theme.border_focused)
    } else {
        Style::default().fg(state.theme.border_inactive)
    };

    let pr_items: Vec<ListItem> = if state.filtered_detail_prs.is_empty() {
        let placeholder = if !state.detail_prs.is_empty() {
            "(no PRs match the search)"
        } else if state.pr_last_fetched_at.is_some() {
            "(no open PRs)"
        } else {
            "(loading\u{2026})"
        };
        vec![ListItem::new(Line::from(Span::styled(
            placeholder,
            Style::default().fg(state.theme.label_secondary),
        )))]
    } else {
        let mut items: Vec<ListItem> = Vec::new();
        let mut prev_group = "";
        for pr in &state.filtered_detail_prs {
            let group = pr_group_key(pr);
            if group != prev_group {
                items.push(ListItem::new(Line::from(Span::styled(
                    group,
                    Style::default()
                        .fg(state.theme.label_secondary)
                        .add_modifier(Modifier::BOLD),
                ))));
                prev_group = group;
            }
            let (badge_text, badge_color) = match group {
                "Changes Requested" => ("[changes requested]", state.theme.status_failed),
                "Approved" => ("[approved]", state.theme.status_completed),
                "Draft" => ("[draft]", state.theme.label_secondary),
                _ => ("[review required]", state.theme.label_warning),
            };
            let branch = &pr.head_ref_name;
            let branch_display = if branch.chars().count() > 30 {
                format!(
                    "{}\u{2026}",
                    &branch[..branch
                        .char_indices()
                        .nth(30)
                        .map(|(i, _)| i)
                        .unwrap_or(branch.len())]
                )
            } else {
                branch.clone()
            };
            let spans = vec![
                Span::raw("\u{2514} "),
                Span::styled(
                    format!("#{} ", pr.number),
                    Style::default().fg(state.theme.group_header),
                ),
                Span::raw(&pr.title),
                Span::raw("  "),
                Span::styled(badge_text, Style::default().fg(badge_color)),
                Span::styled(
                    format!("  {branch_display}"),
                    Style::default().fg(state.theme.label_secondary),
                ),
            ];
            items.push(ListItem::new(Line::from(spans)));
        }
        items
    };

    let pr_search_suffix = search_title_suffix(state, SearchPane::RepoPrs);
    let pr_title = if pr_focused && !state.filtered_detail_prs.is_empty() {
        format!(" PRs{pr_search_suffix}  r:run workflow ")
    } else {
        format!(" PRs{pr_search_suffix} ")
    };

    let pr_list = List::new(pr_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(pr_border)
                .title(pr_title),
        )
        .highlight_style(
            Style::default()
                .bg(state.theme.highlight_bg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("");

    let mut pr_list_state = ListState::default();
    if pr_focused && !state.filtered_detail_prs.is_empty() {
        let visual_idx = visual_idx_with_headers(
            &state.filtered_detail_prs,
            pr_group_key,
            state
                .detail_pr_index
                .min(state.filtered_detail_prs.len().saturating_sub(1)),
        );
        pr_list_state.select(Some(visual_idx));
    }
    let pr_area = reserve_search_bar(frame, layout[2], state, SearchPane::RepoPrs);
    frame.render_stateful_widget(pr_list, pr_area, &mut pr_list_state);
}

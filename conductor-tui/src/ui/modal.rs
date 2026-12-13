use ratatui::layout::{Constraint, Direction, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use tui_textarea::TextArea;

use conductor_core::agent::TicketAgentTotals;
use conductor_core::github::DiscoveredRepo;
use conductor_core::issue_source::IssueSource;
use conductor_core::tickets::{Ticket, TicketDependencies, TicketLabel};
use conductor_core::worktree::Worktree;

use crate::theme::Theme;

/// Data bundle passed to [`render_ticket_info`], grouping the ticket and its
/// associated metadata so the function signature stays within clippy's argument limit.
pub struct TicketInfoData<'a> {
    pub ticket: &'a Ticket,
    pub agent_totals: Option<&'a TicketAgentTotals>,
    pub worktrees: Option<&'a Vec<Worktree>>,
    pub labels: Option<&'a [TicketLabel]>,
    pub dependencies: Option<&'a TicketDependencies>,
}

pub fn render_confirm(frame: &mut Frame, area: Rect, title: &str, message: &str, theme: &Theme) {
    let popup = centered_rect(50, 30, area);
    frame.render_widget(Clear, popup);

    let content = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::raw(message)),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "  y",
                Style::default()
                    .fg(theme.status_completed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("/Enter = confirm    "),
            Span::styled(
                "n",
                Style::default()
                    .fg(theme.status_failed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" = cancel"),
        ]),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.label_warning))
            .title(format!(" {title} ")),
    );

    frame.render_widget(content, popup);
}

pub fn render_confirm_by_name(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    message: &str,
    expected: &str,
    value: &str,
    theme: &Theme,
) {
    let popup = centered_rect(55, 40, area);
    frame.render_widget(Clear, popup);

    let matches = value == expected;
    let border_color = if matches {
        theme.status_completed
    } else {
        theme.status_failed
    };
    let input_style = if matches {
        Style::default()
            .fg(theme.status_completed)
            .add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default()
            .fg(theme.status_failed)
            .add_modifier(Modifier::UNDERLINED)
    };

    let content = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            message,
            Style::default().fg(theme.label_warning),
        )),
        Line::from(""),
        Line::from(vec![
            Span::raw("  Type "),
            Span::styled(
                expected,
                Style::default()
                    .fg(theme.label_primary)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" to confirm:"),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(theme.border_focused)),
            Span::styled(value, input_style),
            Span::styled("_", Style::default().fg(theme.border_focused)),
        ]),
        Line::from(""),
        Line::from(if matches {
            vec![
                Span::styled(
                    "  Enter",
                    Style::default()
                        .fg(theme.status_completed)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" = confirm    "),
                Span::styled(
                    "Esc",
                    Style::default()
                        .fg(theme.label_warning)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" = cancel"),
            ]
        } else {
            vec![Span::styled(
                "  Esc to cancel",
                Style::default().fg(theme.label_secondary),
            )]
        }),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .title(format!(" {title} ")),
    )
    .wrap(Wrap { trim: false });

    frame.render_widget(content, popup);
}

pub fn render_input(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    prompt: &str,
    value: &str,
    theme: &Theme,
) {
    let popup = centered_rect(50, 30, area);
    frame.render_widget(Clear, popup);

    let content = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::raw(prompt)),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(theme.border_focused)),
            Span::styled(value, Style::default().add_modifier(Modifier::UNDERLINED)),
            Span::styled("_", Style::default().fg(theme.border_focused)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "  Enter to submit, Esc to cancel",
            Style::default().fg(theme.label_secondary),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focused))
            .title(format!(" {title} ")),
    );

    frame.render_widget(content, popup);
}

pub fn render_error(frame: &mut Frame, area: Rect, message: &str, theme: &Theme) {
    let popup = centered_rect(60, 50, area);
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line> = vec![Line::from("")];
    for part in message.split('\n') {
        lines.push(Line::from(Span::styled(
            part.to_string(),
            Style::default().fg(theme.label_error),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  y: copy  Esc/Enter: dismiss",
        Style::default().fg(theme.label_secondary),
    )));

    let content = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.status_failed))
            .title(" Error "),
    );

    frame.render_widget(content, popup);
}

pub fn render_progress(frame: &mut Frame, area: Rect, message: &str, theme: &Theme) {
    let popup = centered_rect(50, 25, area);
    frame.render_widget(Clear, popup);

    let content = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            message,
            Style::default().fg(theme.label_primary),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "  Please wait…",
            Style::default().fg(theme.label_secondary),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.status_running))
            .title(" In Progress "),
    );

    frame.render_widget(content, popup);
}

pub fn render_ticket_info(frame: &mut Frame, area: Rect, data: &TicketInfoData<'_>, theme: &Theme) {
    let ticket = data.ticket;
    let agent_totals = data.agent_totals;
    let worktrees = data.worktrees;
    let labels = data.labels;
    let dependencies = data.dependencies;

    let popup = centered_rect(60, 70, area);
    frame.render_widget(Clear, popup);

    let label_style = Style::default()
        .fg(theme.label_accent)
        .add_modifier(Modifier::BOLD);
    let value_style = Style::default().fg(theme.label_primary);
    let dim_style = Style::default().fg(theme.label_secondary);

    let state_color = match ticket.state.as_str() {
        "open" => theme.status_completed,
        "closed" => theme.status_failed,
        _ => theme.label_warning,
    };

    let body_text = if ticket.body.is_empty() {
        "(no description)".to_string()
    } else if ticket.body.chars().count() > 500 {
        let s: String = ticket.body.chars().take(500).collect();
        format!("{s}...")
    } else {
        ticket.body.clone()
    };

    let assignee_text = ticket.assignee.as_deref().unwrap_or("unassigned");

    // Build the labels line — colored badge chips if rich label data is available,
    // otherwise fall back to the raw comma-separated string.
    let labels_line = {
        let mut spans: Vec<Span<'static>> = vec![Span::styled("  Labels:    ", label_style)];
        let rich = labels.unwrap_or(&[]);
        if rich.is_empty() && ticket.labels.is_empty() {
            spans.push(Span::styled("none", value_style));
        } else if !rich.is_empty() {
            let mut shown = 0usize;
            for lbl in rich.iter().take(5) {
                let bg = lbl
                    .color
                    .as_deref()
                    .map(super::common::hex_to_color)
                    .unwrap_or(theme.label_secondary);
                let fg = super::common::label_fg(bg);
                if shown > 0 {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled(
                    format!(" {} ", lbl.label.clone()),
                    Style::default().fg(fg).bg(bg),
                ));
                shown += 1;
            }
            let remaining = rich.len().saturating_sub(shown);
            if remaining > 0 {
                spans.push(Span::styled(
                    format!(" +{remaining}"),
                    Style::default().fg(theme.label_secondary),
                ));
            }
        } else {
            spans.push(Span::styled(ticket.labels.clone(), value_style));
        }
        Line::from(spans)
    };

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("  State:     ", label_style),
            Span::styled(
                format!("[{}]", ticket.state),
                Style::default()
                    .fg(state_color)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Source:    ", label_style),
            Span::styled(
                format!("#{} ({})", ticket.source_id, ticket.source_type),
                value_style,
            ),
        ]),
        Line::from(vec![
            Span::styled("  Assignee:  ", label_style),
            Span::styled(assignee_text, value_style),
        ]),
        labels_line,
        Line::from(vec![
            Span::styled("  URL:       ", label_style),
            Span::styled(&ticket.url, Style::default().fg(theme.label_url)),
        ]),
        Line::from(""),
    ];

    if let Some(totals) = agent_totals {
        let dur_secs = totals.total_duration_ms as f64 / 1000.0;
        let mins = (dur_secs / 60.0) as i64;
        let secs = (dur_secs % 60.0) as i64;
        lines.push(Line::from(Span::styled("  Agent Totals:", label_style)));
        let fmt_k = |n: i64| -> String {
            if n >= 1000 {
                format!("{:.1}k", n as f64 / 1000.0)
            } else {
                n.to_string()
            }
        };
        lines.push(Line::from(vec![
            Span::styled("    Tokens:  ", dim_style),
            Span::styled(
                format!("→ {} ", fmt_k(totals.total_input_tokens)),
                Style::default().fg(theme.status_waiting),
            ),
            Span::styled("⊙", dim_style),
            Span::styled(
                format!(" {} →", fmt_k(totals.total_output_tokens)),
                Style::default().fg(theme.status_waiting),
            ),
            Span::styled("   Turns: ", dim_style),
            Span::styled(
                format!("{}", totals.total_turns),
                Style::default().fg(theme.status_waiting),
            ),
            Span::styled("   Time: ", dim_style),
            Span::styled(
                format!("{}m{:02}s", mins, secs),
                Style::default().fg(theme.status_waiting),
            ),
            Span::styled("   Runs: ", dim_style),
            Span::styled(
                format!("{}", totals.total_runs),
                Style::default().fg(theme.status_waiting),
            ),
        ]));
        lines.push(Line::from(""));
    }

    if let Some(wts) = worktrees {
        if !wts.is_empty() {
            lines.push(Line::from(Span::styled("  Worktrees:", label_style)));
            for wt in wts {
                let (indicator, color) = if wt.is_active() {
                    ("●", theme.status_completed)
                } else {
                    ("○", theme.label_secondary)
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("    {indicator} "), Style::default().fg(color)),
                    Span::styled(&wt.slug, value_style),
                    Span::styled(format!("  [{}]", wt.status), Style::default().fg(color)),
                    Span::styled(format!("  {}", wt.branch), dim_style),
                ]));
            }
            lines.push(Line::from(""));
        }
    }

    if let Some(deps) = dependencies {
        let has_deps = !deps.blocked_by.is_empty()
            || !deps.blocks.is_empty()
            || deps.parent.is_some()
            || !deps.children.is_empty();
        if has_deps {
            lines.push(Line::from(Span::styled("  Dependencies:", label_style)));
            for t in &deps.blocked_by {
                lines.push(Line::from(vec![
                    Span::styled("    Blocked by:  ", label_style),
                    Span::styled(format!("#{} {}", t.source_id, t.title), value_style),
                ]));
            }
            for t in &deps.blocks {
                lines.push(Line::from(vec![
                    Span::styled("    Blocks:      ", label_style),
                    Span::styled(format!("#{} {}", t.source_id, t.title), value_style),
                ]));
            }
            if let Some(ref p) = deps.parent {
                lines.push(Line::from(vec![
                    Span::styled("    Parent:      ", label_style),
                    Span::styled(format!("#{} {}", p.source_id, p.title), value_style),
                ]));
            }
            for (i, t) in deps.children.iter().enumerate() {
                let label = if i == 0 {
                    "    Children:    "
                } else {
                    "                "
                };
                lines.push(Line::from(vec![
                    Span::styled(label, label_style),
                    Span::styled(format!("#{} {}", t.source_id, t.title), value_style),
                ]));
            }
            lines.push(Line::from(""));
        }
    }

    lines.push(Line::from(Span::styled("  Description:", label_style)));

    // Add body lines with word wrapping (indented)
    for body_line in body_text.lines() {
        lines.push(Line::from(Span::styled(
            format!("  {body_line}"),
            dim_style,
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            "  o",
            Style::default()
                .fg(theme.status_completed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" = open in browser    ", dim_style),
        Span::styled(
            "Esc",
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" = close", dim_style),
    ]));

    let title = format!(" #{} {} ", ticket.source_id, ticket.title);
    let title_display = if title.len() > (popup.width as usize).saturating_sub(2) {
        format!("{}...", &title[..popup.width as usize - 5])
    } else {
        title
    };

    let content = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focused))
                .title(title_display),
        )
        .wrap(Wrap { trim: false });

    frame.render_widget(content, popup);
}

pub fn render_form(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    fields: &[crate::state::FormField],
    active_field: usize,
    theme: &Theme,
) {
    let popup = centered_rect(60, 50, area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![Line::from("")];

    for (i, field) in fields.iter().enumerate() {
        // Readonly fields: render as plain label: value display, no cursor or edit hints
        if field.readonly {
            let label_style = Style::default().fg(theme.label_secondary);
            lines.push(Line::from(Span::styled(
                format!("  {}", field.label),
                label_style,
            )));
            lines.push(Line::from(Span::styled(
                format!("    {}", field.value),
                Style::default().fg(theme.label_secondary),
            )));
            lines.push(Line::from(""));
            continue;
        }

        let is_active = i == active_field;
        let label_style = if is_active {
            Style::default()
                .fg(theme.border_focused)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.label_secondary)
        };

        // Build label with required indicator and auto hint
        let required_mark = if field.required { "*" } else { "" };
        let auto_hint = if !field.required && !field.manually_edited {
            " (auto)"
        } else {
            ""
        };
        let label_text = format!("  {}{}{}", field.label, required_mark, auto_hint);
        lines.push(Line::from(Span::styled(label_text, label_style)));

        // Value line
        if matches!(field.field_type, crate::state::FormFieldType::Boolean) {
            let checked = field.value == "true";
            let box_str = if checked { "[x]" } else { "[ ]" };
            let style = if is_active {
                Style::default()
                    .fg(theme.border_focused)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.label_secondary)
            };
            lines.push(Line::from(Span::styled(
                format!("    {box_str}  Space to toggle"),
                style,
            )));
        } else if is_active {
            lines.push(Line::from(vec![
                Span::styled("  > ", Style::default().fg(theme.border_focused)),
                Span::styled(
                    &field.value,
                    Style::default().add_modifier(Modifier::UNDERLINED),
                ),
                Span::styled("_", Style::default().fg(theme.border_focused)),
            ]));
        } else if field.value.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("    {}", field.placeholder),
                Style::default().fg(theme.label_secondary),
            )));
        } else {
            lines.push(Line::from(Span::raw(format!("    {}", field.value))));
        }

        lines.push(Line::from(""));
    }

    let has_boolean = fields
        .iter()
        .any(|f| !f.readonly && matches!(f.field_type, crate::state::FormFieldType::Boolean));
    let has_editable = fields.iter().any(|f| !f.readonly);
    let hint = if has_editable && has_boolean {
        "  Tab next field  Space toggle  Enter submit  Esc cancel"
    } else if has_editable {
        "  Tab next field  Enter submit  Esc cancel"
    } else {
        "  Enter submit  Esc cancel"
    };
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(theme.label_secondary),
    )));

    let content = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focused))
            .title(format!(" {title} ")),
    );

    frame.render_widget(content, popup);
}

/// Configuration for a numbered picker modal.
struct NumberedPickerConfig<'a> {
    title: &'a str,
    subtitle: &'a str,
    labels: &'a [&'a str],
    selected: usize,
    hint: &'a str,
}

/// Shared rendering for numbered picker modals (branch picker, post-create picker, etc.).
fn render_numbered_picker(
    frame: &mut Frame,
    area: Rect,
    cfg: &NumberedPickerConfig,
    theme: &Theme,
) {
    let height = (cfg.labels.len() as u16 + 6).min(20);
    let percent_y = ((height as f32 / area.height as f32) * 100.0) as u16;
    let popup = centered_rect(50, percent_y.max(25), area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  {}", cfg.subtitle),
            Style::default().fg(theme.label_accent),
        )),
        Line::from(""),
    ];

    for (i, label) in cfg.labels.iter().enumerate() {
        let is_selected = i == cfg.selected;
        let prefix = if is_selected { "▸ " } else { "  " };
        let number = format!("{}. ", i + 1);

        let style = if is_selected {
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.label_primary)
        };

        lines.push(Line::from(vec![
            Span::styled(format!("  {prefix}{number}"), style),
            Span::styled(*label, style),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("  {}", cfg.hint),
        Style::default().fg(theme.label_secondary),
    )));

    let content = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focused))
            .title(format!(" {} ", cfg.title)),
    );

    frame.render_widget(content, popup);
}

pub fn render_branch_picker(
    frame: &mut Frame,
    area: Rect,
    items: &[crate::state::BranchPickerItem],
    tree_positions: &[crate::state::TreePosition],
    selected: usize,
    theme: &Theme,
) {
    let label_strings: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let tree_prefix = tree_positions
                .get(i)
                .map(|pos| pos.to_prefix())
                .unwrap_or_default();
            match &item.branch {
                None => "default branch".to_string(),
                Some(branch) => {
                    let mut parts = Vec::new();
                    if item.worktree_count > 0 {
                        parts.push(format!(
                            "{} worktree{}",
                            item.worktree_count,
                            if item.worktree_count == 1 { "" } else { "s" }
                        ));
                    }
                    if item.ticket_count > 0 {
                        parts.push(format!(
                            "{} ticket{}",
                            item.ticket_count,
                            if item.ticket_count == 1 { "" } else { "s" }
                        ));
                    }
                    if let Some(days) = item.stale_days {
                        parts.push(format!("\u{26a0} stale {days}d"));
                    }
                    if let Some(milestone) = &item.inferred_from {
                        parts.push(format!("inferred from milestone: {milestone}"));
                    }
                    let label = if parts.is_empty() {
                        branch.clone()
                    } else {
                        format!("{} ({})", branch, parts.join(", "))
                    };
                    format!("{tree_prefix}{label}")
                }
            }
        })
        .collect();
    let labels: Vec<&str> = label_strings.iter().map(|s| s.as_str()).collect();
    render_numbered_picker(
        frame,
        area,
        &NumberedPickerConfig {
            title: "Branch Picker",
            subtitle: "Target branch:",
            labels: &labels,
            selected,
            hint: "1-9 select  Enter confirm  Esc cancel",
        },
        theme,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn render_workflow_picker(
    frame: &mut Frame,
    area: Rect,
    target: &crate::state::WorkflowPickerTarget,
    items: &[crate::state::WorkflowPickerItem],
    selected: usize,
    scroll_offset: u16,
    ticket_source_id: Option<&str>,
    theme: &Theme,
) {
    use crate::state::WorkflowPickerTarget;

    let (title, subtitle) = match target {
        WorkflowPickerTarget::Worktree { worktree_path, .. } => {
            let short = worktree_path.rsplit('/').next().unwrap_or(worktree_path);
            (
                " Run Workflow ".to_string(),
                format!("  on worktree: {short}"),
            )
        }
        WorkflowPickerTarget::Pr {
            pr_number,
            pr_title,
        } => (
            " Run Workflow on PR ".to_string(),
            format!("  PR #{pr_number}: {pr_title}"),
        ),
        WorkflowPickerTarget::Ticket {
            ticket_title,
            ticket_id,
            ..
        } => (
            " Run Workflow on Ticket ".to_string(),
            format!("  {ticket_title} ({ticket_id})"),
        ),
        WorkflowPickerTarget::Repo { repo_name, .. } => (
            " Run Workflow on Repo ".to_string(),
            format!("  {repo_name}"),
        ),
        WorkflowPickerTarget::WorkflowRun {
            workflow_name,
            workflow_run_id,
            ..
        } => {
            let short_id = &workflow_run_id[..8.min(workflow_run_id.len())];
            (
                " Run Workflow on Run ".to_string(),
                format!("  {workflow_name} ({short_id}…)"),
            )
        }
        WorkflowPickerTarget::PostCreate { .. } => {
            let sid = ticket_source_id.unwrap_or("?");
            (
                " Post-Create Actions ".to_string(),
                format!("  Start work on #{sid}?"),
            )
        }
    };

    let header_count = items
        .iter()
        .filter(|i| matches!(i, crate::state::WorkflowPickerItem::Header(_)))
        .count() as u16;
    let height = (items.len() as u16 + header_count + 7).min(area.height.saturating_sub(4));
    let percent_y = ((height as f32 / area.height as f32) * 100.0) as u16;
    let popup = centered_rect(60, percent_y.max(25), area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            subtitle,
            Style::default().fg(theme.label_accent),
        )),
        Line::from(""),
    ];

    for (i, item) in items.iter().enumerate() {
        use crate::state::WorkflowPickerItem;
        match item {
            WorkflowPickerItem::Header(label) => {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("  {label}"),
                    Style::default()
                        .fg(theme.label_accent)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            _ => {
                let is_selected = i == selected;
                let prefix = if is_selected { "▸ " } else { "  " };

                let style = if is_selected {
                    Style::default()
                        .fg(theme.label_warning)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.label_primary)
                };

                let name = item.name();
                let description = item.description();
                let mut row = vec![
                    Span::styled(format!("  {prefix}"), style),
                    Span::styled(name, style),
                ];
                if !description.is_empty() {
                    row.push(Span::styled(
                        format!("  — {description}"),
                        Style::default().fg(theme.label_secondary),
                    ));
                }
                lines.push(Line::from(row));
            }
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  j/k navigate  Enter confirm  Esc cancel",
        Style::default().fg(theme.label_secondary),
    )));

    let content = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focused))
                .title(title),
        )
        .scroll((scroll_offset, 0));

    frame.render_widget(content, popup);
}

pub fn render_agent_prompt(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    prompt: &str,
    textarea: &TextArea<'_>,
    theme: &Theme,
) {
    let popup = centered_rect(70, 50, area);
    frame.render_widget(Clear, popup);

    // Outer block for the modal border
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focused))
        .title(format!(" {title} "));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // Split inner area: prompt line + textarea + hint line
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // prompt text
            Constraint::Min(3),    // textarea
            Constraint::Length(1), // hint
        ])
        .split(inner);

    // Prompt label
    let prompt_widget = Paragraph::new(vec![
        Line::from(Span::styled(
            format!(" {prompt}"),
            Style::default().fg(theme.label_accent),
        )),
        Line::from(""),
    ]);
    frame.render_widget(prompt_widget, chunks[0]);

    // Textarea (renders itself with cursor)
    frame.render_widget(textarea, chunks[1]);

    // Hint line
    let hint = Paragraph::new(Line::from(Span::styled(
        " Enter for newline, Ctrl+S to submit, Ctrl+D to clear, Esc to cancel",
        Style::default().fg(theme.label_secondary),
    )));
    frame.render_widget(hint, chunks[2]);
}

/// Render a plain (no tier badge) model row used for custom claude models and non-claude runtimes.
fn plain_model_row(
    model_str: &str,
    flat_idx: usize,
    selected: usize,
    effective_default: Option<&str>,
    dim: Style,
    theme: &Theme,
) -> Line<'static> {
    let is_selected = flat_idx == selected;
    let is_current = effective_default.is_some_and(|d| d == model_str);
    let prefix = if is_selected { "\u{25b8} " } else { "  " };
    let current_marker = if is_current { " (current)" } else { "" };
    let style = if is_selected {
        Style::default()
            .fg(theme.label_warning)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.label_primary)
    };
    Line::from(vec![
        Span::styled(format!("  {prefix}"), style),
        Span::styled("\u{00b7} ", dim),
        Span::styled(model_str.to_string(), style),
        Span::styled(
            current_marker.to_string(),
            Style::default().fg(theme.label_secondary),
        ),
    ])
}

#[allow(clippy::too_many_arguments)]
pub fn render_model_picker(
    frame: &mut Frame,
    area: Rect,
    context_label: &str,
    effective_default: Option<&str>,
    effective_source: &str,
    selected: usize,
    runtime_sections: &[crate::state::RuntimeSection],
    suggested: Option<&str>,
    allow_default: bool,
    theme: &Theme,
) {
    use conductor_core::models::KNOWN_MODELS;

    let popup = centered_rect(55, 65, area);
    frame.render_widget(Clear, popup);

    let dim = Style::default().fg(theme.label_secondary);
    let cyan_bold = Style::default()
        .fg(theme.label_accent)
        .add_modifier(Modifier::BOLD);

    let mut lines = vec![Line::from("")];

    // Context label
    lines.push(Line::from(Span::styled(
        format!("  {context_label}"),
        cyan_bold,
    )));
    lines.push(Line::from(""));

    // Effective default display
    let default_display = match effective_default {
        Some(m) => format!("Using: {m}  (from {effective_source})"),
        None => format!("Using: claude default  ({effective_source})"),
    };
    lines.push(Line::from(Span::styled(
        format!("  {default_display}"),
        Style::default().fg(theme.label_warning),
    )));
    lines.push(Line::from(Span::styled(
        "         \u{2191} override with:",
        dim,
    )));
    lines.push(Line::from(""));

    // "Default" row — only shown in run-time pickers (allow_default: true)
    let offset = if allow_default { 1 } else { 0 };
    if allow_default {
        let is_selected = selected == 0;
        let style = if is_selected {
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.label_primary)
        };
        let prefix = if is_selected { "\u{25b8} " } else { "  " };
        lines.push(Line::from(vec![
            Span::styled(format!("  {prefix}"), style),
            Span::styled("Default", style),
            Span::styled(
                "  \u{2014} use each agent's frontmatter / claude default",
                dim,
            ),
        ]));
    }

    // Render sections: built-in "claude" first, then user runtimes
    let mut flat_idx = offset; // index into selectable rows (excluding headers + Default)

    for section in runtime_sections {
        let is_claude = section.name == "claude";

        // Section header (non-selectable)
        let header_label = if is_claude {
            " claude (built-in) ".to_string()
        } else {
            format!(" {} ", section.name)
        };
        lines.push(Line::from(Span::styled(header_label, cyan_bold)));

        for model_str in &section.models {
            if is_claude {
                // Look up the KNOWN_MODELS entry by alias or id
                let known = KNOWN_MODELS
                    .iter()
                    .find(|m| m.alias == model_str.as_str() || m.id == model_str.as_str());

                if let Some(model) = known {
                    let is_selected = flat_idx == selected;
                    let is_current =
                        effective_default.is_some_and(|d| d == model.id || d == model.alias);
                    let prefix = if is_selected { "\u{25b8} " } else { "  " };
                    let current_marker = if is_current { " (current)" } else { "" };
                    let suggested_marker = if suggested == Some(model.alias) && !is_current {
                        " [Suggested]"
                    } else {
                        ""
                    };
                    let style = if is_selected {
                        Style::default()
                            .fg(theme.label_warning)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.label_primary)
                    };
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {prefix}"), style),
                        Span::styled(
                            format!("{} ", model.tier_stars()),
                            Style::default().fg(match model.tier {
                                conductor_core::models::ModelTier::Powerful => theme.status_waiting,
                                conductor_core::models::ModelTier::Balanced => theme.label_accent,
                                conductor_core::models::ModelTier::Fast => theme.status_completed,
                            }),
                        ),
                        Span::styled(format!("{:<7}", model.alias), style),
                        Span::styled(format!(" \u{2014} {}", model.description), dim),
                        Span::styled(current_marker, Style::default().fg(theme.label_secondary)),
                        Span::styled(
                            suggested_marker,
                            Style::default()
                                .fg(theme.status_completed)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                } else {
                    // Custom model string inside claude section (from migration)
                    lines.push(plain_model_row(
                        model_str,
                        flat_idx,
                        selected,
                        effective_default,
                        dim,
                        theme,
                    ));
                }
            } else {
                // Non-claude runtime: plain string, no tier badges
                lines.push(plain_model_row(
                    model_str,
                    flat_idx,
                    selected,
                    effective_default,
                    dim,
                    theme,
                ));
            }
            flat_idx += 1;
        }

        lines.push(Line::from(""));
    }

    // Clear option
    lines.push(Line::from(Span::styled(
        "  (Backspace to clear model override)",
        dim,
    )));

    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            "  j/k",
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" navigate sections  ", dim),
        Span::styled(
            "Enter",
            Style::default()
                .fg(theme.status_completed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" select  ", dim),
        Span::styled(
            "Esc",
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" cancel", dim),
    ]));

    let content = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focused))
            .title(" Model Picker "),
    );

    frame.render_widget(content, popup);
}

pub fn render_issue_source_manager(
    frame: &mut Frame,
    area: Rect,
    repo_slug: &str,
    sources: &[IssueSource],
    selected: usize,
    theme: &Theme,
) {
    let popup = centered_rect(55, 50, area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  Issue Sources for {repo_slug}"),
            Style::default()
                .fg(theme.label_accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];

    if sources.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no sources configured)",
            Style::default().fg(theme.label_secondary),
        )));
    } else {
        for (i, source) in sources.iter().enumerate() {
            let is_selected = i == selected;
            let prefix = if is_selected { "▸ " } else { "  " };

            let style = if is_selected {
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.label_primary)
            };

            let config_style = Style::default().fg(theme.label_secondary);

            lines.push(Line::from(vec![
                Span::styled(format!("  {prefix}"), style),
                Span::styled(&source.source_type, style),
            ]));

            // Show config details on indented lines below the source type
            for detail in format_source_config_lines(source) {
                lines.push(Line::from(Span::styled(
                    format!("      {detail}"),
                    config_style,
                )));
            }
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            "  a",
            Style::default()
                .fg(theme.status_completed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" add  ", Style::default().fg(theme.label_secondary)),
        Span::styled(
            "d",
            Style::default()
                .fg(theme.status_failed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" delete  ", Style::default().fg(theme.label_secondary)),
        Span::styled(
            "Esc",
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" close", Style::default().fg(theme.label_secondary)),
    ]));

    let content = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focused))
                .title(" Issue Source Manager "),
        )
        .wrap(Wrap { trim: false });

    frame.render_widget(content, popup);
}

pub fn render_github_discover_orgs(
    frame: &mut Frame,
    area: Rect,
    orgs: &[String],
    cursor: usize,
    loading: bool,
    error: Option<&str>,
    theme: &Theme,
) {
    let popup = centered_rect(50, 60, area);
    frame.render_widget(Clear, popup);

    let dim = Style::default().fg(theme.label_secondary);

    let mut lines = vec![Line::from("")];

    if loading {
        lines.push(Line::from(Span::styled(
            "  Fetching organizations...",
            Style::default().fg(theme.status_running),
        )));
    } else if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            format!("  Error: {err}"),
            Style::default().fg(theme.label_error),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("  Esc to close", dim)));
    } else {
        lines.push(Line::from(Span::styled(
            "  Select an account or organization:",
            Style::default()
                .fg(theme.label_accent)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));

        for (i, owner) in orgs.iter().enumerate() {
            let is_cursor = i == cursor;
            let label = if owner.is_empty() {
                "Personal (your repos)"
            } else {
                owner.as_str()
            };
            let prefix = if is_cursor { "▸ " } else { "  " };
            let style = if is_cursor {
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.label_primary)
            };

            lines.push(Line::from(vec![
                Span::styled(format!("  {prefix}"), style),
                Span::styled(label, style),
            ]));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "  j/k",
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" navigate  ", dim),
            Span::styled(
                "Enter",
                Style::default()
                    .fg(theme.status_completed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" browse repos  ", dim),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" cancel", dim),
        ]));
    }

    // Lines 0..3 = blank + header + blank; each org is 1 line after that.
    let cursor_abs_line = (3 + cursor) as u16;
    let inner_h = popup.height.saturating_sub(2);
    let scroll_offset = cursor_abs_line.saturating_sub(inner_h / 2);

    let content = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focused))
                .title(" Discover GitHub Repos "),
        )
        .scroll((scroll_offset, 0));

    frame.render_widget(content, popup);
}

#[allow(clippy::too_many_arguments)]
pub fn render_github_discover(
    frame: &mut Frame,
    area: Rect,
    repos: &[DiscoveredRepo],
    registered_urls: &[String],
    selected: &[bool],
    cursor: usize,
    loading: bool,
    error: Option<&str>,
    theme: &Theme,
) {
    let popup = centered_rect(65, 75, area);
    frame.render_widget(Clear, popup);

    let dim = Style::default().fg(theme.label_secondary);
    let cyan = Style::default()
        .fg(theme.label_accent)
        .add_modifier(Modifier::BOLD);

    let mut lines = vec![Line::from("")];
    let mut cursor_abs_line: usize = 0;

    if loading {
        lines.push(Line::from(Span::styled(
            "  Fetching repos from GitHub...",
            Style::default().fg(theme.status_running),
        )));
    } else if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            format!("  Error: {err}"),
            Style::default().fg(theme.label_error),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("  Esc to close", dim)));
    } else if repos.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No repos found (check `gh` auth).",
            dim,
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("  Esc to close", dim)));
    } else {
        lines.push(Line::from(vec![
            Span::styled("  Repos from GitHub", cyan),
            Span::styled(format!("  ({} total)", repos.len()), dim),
        ]));
        lines.push(Line::from(""));

        // Lines 0..3 are: blank + header + blank.  Count lines up to cursor so
        // we can compute the scroll offset needed to keep it in view.
        const HEADER_LINES: usize = 3; // blank + "Repos from GitHub" + blank
        cursor_abs_line = HEADER_LINES;
        for (i, repo) in repos.iter().enumerate() {
            if i == cursor {
                break;
            }
            cursor_abs_line += 1; // name line
            if !repo.description.is_empty() {
                cursor_abs_line += 1;
            }
        }

        for (i, repo) in repos.iter().enumerate() {
            let is_cursor = i == cursor;
            let is_checked = selected.get(i).copied().unwrap_or(false);
            let is_registered = registered_urls
                .iter()
                .any(|u| u == &repo.clone_url || u == &repo.ssh_url);

            let checkbox = if is_registered {
                "[✓]"
            } else if is_checked {
                "[x]"
            } else {
                "[ ]"
            };

            let checkbox_style = if is_registered {
                Style::default().fg(theme.label_secondary)
            } else if is_checked {
                Style::default()
                    .fg(theme.status_completed)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.label_primary)
            };

            let name_style = if is_cursor {
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD)
            } else if is_registered {
                Style::default().fg(theme.label_secondary)
            } else {
                Style::default().fg(theme.label_primary)
            };

            let prefix = if is_cursor { "▸ " } else { "  " };

            let mut spans = vec![
                Span::styled(format!("  {prefix}"), name_style),
                Span::styled(checkbox, checkbox_style),
                Span::raw(" "),
                Span::styled(&repo.full_name, name_style),
            ];

            if repo.private {
                spans.push(Span::styled(" [private]", dim));
            }
            if is_registered {
                spans.push(Span::styled(" [registered]", dim));
            }

            lines.push(Line::from(spans));

            if !repo.description.is_empty() {
                let desc = if repo.description.chars().count() > 60 {
                    let s: String = repo.description.chars().take(57).collect();
                    format!("{s}...")
                } else {
                    repo.description.clone()
                };
                lines.push(Line::from(Span::styled(format!("       {desc}"), dim)));
            }
        }

        let selected_count = selected.iter().filter(|&&s| s).count();
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled(
                "  j/k",
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" navigate  ", dim),
            Span::styled(
                "Space",
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" toggle  ", dim),
            Span::styled(
                "a",
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" select all  ", dim),
            Span::styled(
                "i",
                Style::default()
                    .fg(theme.status_completed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" import ({selected_count})  "), dim),
            Span::styled(
                "Esc",
                Style::default()
                    .fg(theme.label_warning)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" cancel", dim),
        ]));
    }

    // Scroll so the cursor row stays roughly centred in the visible area.
    let inner_h = popup.height.saturating_sub(2) as usize; // exclude borders
    let scroll_offset = cursor_abs_line.saturating_sub(inner_h / 2) as u16;

    let content = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focused))
                .title(" Discover GitHub Repos "),
        )
        .scroll((scroll_offset, 0));

    frame.render_widget(content, popup);
}

#[allow(clippy::too_many_arguments)]
pub fn render_event_detail(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    body: &str,
    line_count: usize,
    scroll_offset: u16,
    horizontal_offset: u16,
    search: &crate::state::SearchState,
    theme: &Theme,
) {
    let popup = centered_rect(85, 85, area);
    frame.render_widget(Clear, popup);

    let hint = format!(
        " j/k=scroll  h/l=pan  g/G=top/bot  /=find  n/N=next/prev  q/Esc=close  (line {}/{})",
        scroll_offset + 1,
        line_count.max(1),
    );

    let max_title_chars = (popup.width as usize).saturating_sub(7);
    let search_suffix = search.title_suffix();
    let title_display = if title.chars().count() > (popup.width as usize).saturating_sub(4) {
        let truncated: String = title.chars().take(max_title_chars).collect();
        format!(" {truncated}...{search_suffix} ")
    } else {
        format!(" {title}{search_suffix} ")
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border_focused))
        .title(title_display);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    // Split: body (fill) + hint line (1)
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    // Find (#3658): highlight every match of the event detail search, but only
    // on the lines the body shows (#3714). The paragraph doesn't wrap, so line
    // `i` is drawn iff it lies in `scroll_offset..scroll_offset + height`.
    let find_query = search.query_lower();
    let start = scroll_offset as usize;
    let window = start..start + chunks[0].height as usize;
    let lines: Vec<Line> = body
        .lines()
        .enumerate()
        .map(|(idx, l)| {
            Line::from(super::common::highlight_matches(
                l.to_string(),
                super::common::visible_query(find_query.as_deref(), &window, idx),
                Style::default(),
                theme,
            ))
        })
        .collect();

    let body_widget = Paragraph::new(lines).scroll((scroll_offset, horizontal_offset));
    frame.render_widget(body_widget, chunks[0]);

    // While the find query is being typed, the hint line shows the search bar.
    let hint_line = if search.editing {
        super::common::search_bar_line(search, theme)
    } else {
        Line::from(Span::styled(
            hint,
            Style::default().fg(theme.label_secondary),
        ))
    };
    frame.render_widget(Paragraph::new(hint_line), chunks[1]);
}

fn format_source_config_lines(source: &IssueSource) -> Vec<String> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&source.config_json) {
        match source.source_type.as_str() {
            "github" => {
                let owner = val["owner"].as_str().unwrap_or("?");
                let repo = val["repo"].as_str().unwrap_or("?");
                vec![format!("{owner}/{repo}")]
            }
            "jira" => {
                let url = val["url"].as_str().unwrap_or("?");
                let jql = val["jql"].as_str().unwrap_or("?");
                vec![format!("URL: {url}"), format!("JQL: {jql}")]
            }
            _ => vec![source.config_json.clone()],
        }
    } else {
        vec![source.config_json.clone()]
    }
}

/// What the gate modal shows.
pub struct GateActionView<'a> {
    pub gate_prompt: &'a str,
    pub feedback: &'a str,
    pub options: &'a [String],
    pub selected: &'a [bool],
    pub focused_option: usize,
    /// First visible row of the wrapped prompt; limited to the prompt's length when drawn.
    pub scroll_offset: u16,
}

/// Where the parts of the gate modal go.
struct GateActionLayout {
    popup: Rect,
    heading: Rect,
    prompt: Rect,
    /// The feedback input or the checklist, always below the prompt.
    answer: Rect,
    /// Highest scroll offset that still fills the prompt area; 0 when the prompt fits.
    max_scroll: u16,
}

/// Rows `paragraph` takes when wrapped to `width`.
fn wrapped_rows(paragraph: &Paragraph, width: u16) -> u16 {
    u16::try_from(paragraph.line_count(width)).unwrap_or(u16::MAX)
}

fn wrapped(lines: Vec<Line<'_>>) -> Paragraph<'_> {
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

impl<'a> GateActionView<'a> {
    fn prompt(&self) -> Paragraph<'a> {
        wrapped(self.gate_prompt.lines().map(Line::from).collect())
    }

    /// The feedback input or the checklist.
    fn answer_lines(&self, theme: &Theme) -> Vec<Line<'a>> {
        if self.options.is_empty() {
            // Binary approve/reject mode.
            return vec![
                Line::from(Span::styled(
                    "Feedback (optional):",
                    Style::default().fg(theme.label_secondary),
                )),
                Line::from(vec![
                    Span::styled("> ", Style::default().fg(theme.border_focused)),
                    Span::styled(
                        self.feedback,
                        Style::default().add_modifier(Modifier::UNDERLINED),
                    ),
                    Span::styled("_", Style::default().fg(theme.border_focused)),
                ]),
            ];
        }
        // Checklist mode.
        let mut lines = vec![
            Line::from(Span::styled(
                "Select items (Space to toggle):",
                Style::default().fg(theme.label_secondary),
            )),
            Line::from(""),
        ];
        for (i, (opt, &chk)) in self.options.iter().zip(self.selected).enumerate() {
            let checkbox = if chk { "[x] " } else { "[ ] " };
            let row_style = if i == self.focused_option {
                Style::default()
                    .fg(theme.border_focused)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                format!("  {checkbox}{opt}"),
                row_style,
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("  j/k", Style::default().fg(theme.label_secondary)),
            Span::raw(" = move  "),
            Span::styled("Space", Style::default().fg(theme.label_secondary)),
            Span::raw(" = toggle  "),
            Span::styled(
                "Enter",
                Style::default()
                    .fg(theme.status_completed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" = submit  "),
            Span::styled("n", Style::default().fg(theme.status_failed)),
            Span::raw(" = reject  "),
            Span::styled("Esc", Style::default().fg(theme.label_secondary)),
            Span::raw(" = cancel"),
        ]));
        lines
    }

    fn layout(&self, area: Rect, theme: &Theme) -> GateActionLayout {
        let height = if self.options.is_empty() { 40 } else { 60 };
        let popup = centered_rect(60, height, area);
        let inner = Block::bordered().inner(popup);
        let prompt_rows = wrapped_rows(&self.prompt(), inner.width);
        let answer_rows = wrapped_rows(&wrapped(self.answer_lines(theme)), inner.width);

        // A blank line and the heading above the prompt, a blank line below it. The answer
        // gets the rows it needs, but a long one leaves a few for the prompt.
        let free = inner.height.saturating_sub(3);
        let answer_height = answer_rows.min(free - prompt_rows.min(3).min(free / 2));
        let prompt_height = prompt_rows.min(free - answer_height);
        let [heading, prompt, _, answer] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Length(prompt_height),
            Constraint::Length(1),
            Constraint::Length(answer_height),
        ])
        .flex(Flex::Start)
        .areas(inner);
        GateActionLayout {
            popup,
            heading,
            prompt,
            answer,
            max_scroll: prompt_rows - prompt_height,
        }
    }

    /// The scroll offset after paging the prompt in a terminal of size `area`. It never goes
    /// past the end, so paging back up moves at once.
    // Used by the binary (`app`), which the lib target doesn't compile.
    #[allow(dead_code)]
    pub fn paged_offset(&self, area: Rect, theme: &Theme, down: bool) -> u16 {
        let layout = self.layout(area, theme);
        // Keep one row of the previous page in view.
        let page = layout.prompt.height.saturating_sub(1).max(1);
        let offset = self.scroll_offset.min(layout.max_scroll);
        if down {
            offset.saturating_add(page).min(layout.max_scroll)
        } else {
            offset.saturating_sub(page)
        }
    }
}

pub fn render_gate_action(frame: &mut Frame, area: Rect, view: &GateActionView<'_>, theme: &Theme) {
    let layout = view.layout(area, theme);
    frame.render_widget(Clear, layout.popup);

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.label_warning))
        .title(" Gate Action ");
    if layout.max_scroll > 0 {
        block = block.title_top(
            Line::from(vec![
                Span::styled(" PgUp/PgDn", Style::default().fg(theme.label_secondary)),
                Span::raw(" scroll "),
            ])
            .right_aligned(),
        );
    }
    if view.options.is_empty() {
        // On the border, so a long prompt or note can't push the hints out of view.
        block = block.title_bottom(Line::from(vec![
            Span::styled(
                " Enter",
                Style::default()
                    .fg(theme.status_completed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" approve  "),
            Span::styled(
                "Ctrl+R",
                Style::default()
                    .fg(theme.status_failed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" reject  "),
            Span::styled("Esc", Style::default().fg(theme.label_secondary)),
            Span::raw(" cancel "),
        ]));
    }
    frame.render_widget(block, layout.popup);

    let heading = vec![
        Line::from(""),
        Line::from(Span::styled(
            "Gate Prompt:",
            Style::default()
                .fg(theme.group_header)
                .add_modifier(Modifier::BOLD),
        )),
    ];
    frame.render_widget(Paragraph::new(heading), layout.heading);
    let offset = view.scroll_offset.min(layout.max_scroll);
    frame.render_widget(view.prompt().scroll((offset, 0)), layout.prompt);

    // When the answer doesn't fit, keep the end of the note or the focused option in view.
    let lines = view.answer_lines(theme);
    let shown = if view.options.is_empty() {
        lines.len()
    } else {
        (view.focused_option + 3).min(lines.len())
    };
    let last_row = wrapped_rows(&wrapped(lines[..shown].to_vec()), layout.answer.width);
    let answer_offset = last_row.saturating_sub(layout.answer.height);
    frame.render_widget(wrapped(lines).scroll((answer_offset, 0)), layout.answer);
}

/// Render the in-TUI theme picker modal.
///
/// `selected` is the hovered index into `KNOWN_THEMES`.
/// `original_name` is the theme name that was active when the picker opened
/// (used to show the `(current)` marker).
/// `theme` is the *current live preview* theme (may differ from `original_name`).
pub fn render_theme_picker(
    frame: &mut Frame,
    area: Rect,
    themes: &[(String, String)],
    selected: usize,
    original_name: &str,
    theme: &Theme,
) {
    let popup = centered_rect(40, 50, area);
    frame.render_widget(Clear, popup);

    let dim = Style::default().fg(theme.label_secondary);
    let hint_style = Style::default().fg(theme.label_accent);

    let mut lines = vec![Line::from("")];

    // Hint line
    lines.push(Line::from(Span::styled(
        "  [\u{2191}\u{2193}] browse  [\u{23ce}] apply  [Esc] cancel",
        hint_style,
    )));
    lines.push(Line::from(""));

    // Theme list
    for (i, (name, label)) in themes.iter().enumerate() {
        let is_selected = i == selected;
        let is_original = name == original_name;

        let prefix = if is_selected { "\u{25b8} " } else { "  " };
        let current_marker = if is_original { " (current)" } else { "" };

        let style = if is_selected {
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.label_primary)
        };

        lines.push(Line::from(vec![
            Span::styled(format!("  {prefix}{label}"), style),
            Span::styled(current_marker, dim),
        ]));
    }

    lines.push(Line::from(""));

    let content = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(theme.border_focused))
                .title(" Theme Picker "),
        )
        .wrap(Wrap { trim: false });

    frame.render_widget(content, popup);
}

pub fn render_template_picker(
    frame: &mut Frame,
    area: Rect,
    items: &[conductor_core::workflow_template::WorkflowTemplate],
    selected: usize,
    repo_slug: &str,
    theme: &Theme,
) {
    let height = (items.len() as u16 + 7).min(25);
    let percent_y = ((height as f32 / area.height as f32) * 100.0) as u16;
    let popup = centered_rect(60, percent_y.max(25), area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  Scaffold workflow from template for {repo_slug}"),
            Style::default().fg(theme.label_accent),
        )),
        Line::from(""),
    ];

    for (i, item) in items.iter().enumerate() {
        let is_selected = i == selected;
        let prefix = if is_selected { "▸ " } else { "  " };
        let num = if i < 9 {
            format!("{} ", i + 1)
        } else {
            "  ".to_string()
        };

        let style = if is_selected {
            Style::default()
                .fg(theme.label_warning)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.label_primary)
        };

        let name = &item.metadata.name;
        let description = &item.metadata.description;
        let version = &item.metadata.version;
        let mut row = vec![
            Span::styled(format!("  {prefix}{num}"), style),
            Span::styled(name.as_str(), style),
            Span::styled(
                format!(" v{version}"),
                Style::default().fg(theme.label_secondary),
            ),
        ];
        if !description.is_empty() {
            row.push(Span::styled(
                format!("  — {description}"),
                Style::default().fg(theme.label_secondary),
            ));
        }
        lines.push(Line::from(row));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  1-9 select  Enter confirm  Esc cancel",
        Style::default().fg(theme.label_secondary),
    )));

    let content = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border_focused))
            .title(" From Template "),
    );

    frame.render_widget(content, popup);
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::vertical([Constraint::Percentage(percent_y)])
        .flex(Flex::Center)
        .split(area);
    Layout::horizontal([Constraint::Percentage(percent_x)])
        .flex(Flex::Center)
        .split(vertical[0])[0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn gate_view(gate_prompt: &str, scroll_offset: u16) -> GateActionView<'_> {
        GateActionView {
            gate_prompt,
            feedback: "",
            options: &[],
            selected: &[],
            focused_option: 0,
            scroll_offset,
        }
    }

    #[test]
    fn gate_prompt_paging_stops_at_both_ends() {
        let theme = Theme::default();
        let area = Rect::new(0, 0, 120, 40);
        let long: String = (0..60).map(|i| format!("line {i}\n")).collect();
        let max = gate_view(&long, 0).layout(area, &theme).max_scroll;
        assert!(max > 0);

        let mut offset = 0;
        for _ in 0..60 {
            offset = gate_view(&long, offset).paged_offset(area, &theme, true);
        }
        assert_eq!(offset, max, "paging past the end stops at the last page");
        let up = gate_view(&long, offset).paged_offset(area, &theme, false);
        assert!(up < max, "one page up moves at once");
        // An offset left over from a smaller terminal is past the end.
        let stale = gate_view(&long, u16::MAX).paged_offset(area, &theme, false);
        assert_eq!(stale, up);
        for _ in 0..60 {
            offset = gate_view(&long, offset).paged_offset(area, &theme, false);
        }
        assert_eq!(offset, 0);

        assert_eq!(
            gate_view("Approve?", 0).paged_offset(area, &theme, true),
            0,
            "a prompt that fits doesn't scroll"
        );
    }

    #[test]
    fn gate_layout_survives_a_tiny_terminal() {
        let theme = Theme::default();
        let long = "word ".repeat(200);
        for (w, h) in [(1, 1), (4, 3), (10, 6), (30, 12)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| render_gate_action(f, f.area(), &gate_view(&long, 7), &theme))
                .unwrap();
        }
    }

    /// With a find query on a long body, only the lines on screen run
    /// `match_ranges`, and those still show the match style (#3714).
    #[test]
    fn event_detail_highlights_only_visible_lines() {
        let theme = Theme::default();
        let body: String = (0..500)
            .map(|i| format!("line {i} — needle “quoted”\n"))
            .collect();
        let search = crate::state::SearchState {
            editing: false,
            query: "needle".into(),
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).unwrap();

        crate::state::reset_match_ranges_calls();
        terminal
            .draw(|f| {
                render_event_detail(f, f.area(), "Event", &body, 500, 200, 0, &search, &theme)
            })
            .unwrap();
        let calls = crate::state::match_ranges_calls();
        assert!(calls > 0, "visible lines must still be highlighted");
        assert!(
            calls <= 40,
            "match_ranges ran {calls} times for a 40-row screen"
        );

        let buf = terminal.backend().buffer();
        let highlighted = buf
            .content()
            .iter()
            .filter(|c| c.bg == theme.label_warning)
            .count();
        assert!(
            highlighted >= "needle".len(),
            "a visible match carries the find-match style"
        );
    }
}

use conductor_core::tickets::TicketLabel;
use conductor_core::workflow::GateType;
use conductor_core::worktree::{Worktree, WorktreeStatus};
use std::ops::Range;

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{ListItem, Paragraph};
use ratatui::Frame;

use crate::state::{match_ranges, AppState, SearchPane, SearchState, View};
use crate::theme::Theme;

/// Parse a 6-digit hex color string (with or without `#`) into `Color::Rgb`.
/// Falls back to `Color::DarkGray` on any parse error.
pub fn hex_to_color(hex: &str) -> Color {
    let h = hex.trim_start_matches('#');
    // Support 3-digit shorthand
    let full = if h.len() == 3 {
        format!(
            "{}{}{}{}{}{}",
            &h[0..1],
            &h[0..1],
            &h[1..2],
            &h[1..2],
            &h[2..3],
            &h[2..3]
        )
    } else {
        h.to_string()
    };
    if full.len() != 6 {
        return Color::DarkGray;
    }
    let r = u8::from_str_radix(&full[0..2], 16).unwrap_or(128);
    let g = u8::from_str_radix(&full[2..4], 16).unwrap_or(128);
    let b = u8::from_str_radix(&full[4..6], 16).unwrap_or(128);
    Color::Rgb(r, g, b)
}

/// Choose black or white foreground for maximum contrast against a colored background.
pub fn label_fg(bg: Color) -> Color {
    match bg {
        Color::Rgb(r, g, b) => {
            let luminance = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
            if luminance > 128.0 {
                Color::Black
            } else {
                Color::White
            }
        }
        _ => Color::White,
    }
}

/// Build compact fg-only label spans for a ticket row (up to 3 labels + `+N` overflow).
pub fn ticket_label_spans_compact(
    labels: &[TicketLabel],
    theme: &crate::theme::Theme,
) -> Vec<Span<'static>> {
    if labels.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut shown = 0usize;
    for lbl in labels.iter().take(3) {
        let color = lbl
            .color
            .as_deref()
            .map(hex_to_color)
            .unwrap_or(theme.label_secondary);
        spans.push(Span::raw("  "));
        spans.push(Span::styled(lbl.label.clone(), Style::default().fg(color)));
        shown += 1;
    }
    let remaining = labels.len().saturating_sub(shown);
    if remaining > 0 {
        spans.push(Span::styled(
            format!(" +{remaining}"),
            Style::default().fg(theme.label_secondary),
        ));
    }
    spans
}

/// Footer warning for conductor processes running an older build than their binary.
fn stale_footer_warning(state: &AppState) -> Option<String> {
    if state.tui_is_stale {
        Some("⚠ TUI is on an old build — restart it  ".to_string())
    } else if state.stale_process_count > 0 {
        Some(format!(
            "⚠ {} stale conductor process(es) (conductor dev processes)  ",
            state.stale_process_count
        ))
    } else {
        None
    }
}

pub fn render_footer(frame: &mut Frame, area: Rect, state: &AppState) {
    let msg = if let Some(f) = state.active_filter() {
        format!("/{} ", f.text)
    } else if let Some(ref msg) = state.status_message {
        msg.clone()
    } else {
        let view_name = match state.view {
            View::Dashboard => "Dashboard",
            View::RepoDetail => "Repo Detail",
            View::WorktreeDetail => "Worktree Detail",
            View::WorkflowRunDetail => "Workflow Run",
            View::Settings => "Settings",
        };
        if state.view == View::Settings {
            format!("[{view_name}]  Tab:pane  j/k:nav  Enter:edit  c:cycle  Esc:back")
        } else {
            format!("[{view_name}]  Tab:panel  h/l:column  \\:workflows  [S]:settings  q:quit")
        }
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    if let Some(warning) = stale_footer_warning(state) {
        spans.push(Span::styled(
            warning,
            Style::default().fg(state.theme.label_warning),
        ));
    }
    spans.push(Span::styled(
        msg,
        Style::default().fg(state.theme.label_secondary),
    ));

    let bar = Paragraph::new(Line::from(spans));
    frame.render_widget(bar, area);
}

/// Build a `ListItem` for a worktree row.
///
/// Both the dashboard and repo-detail worktree panes use this so the
/// format stays consistent.  Pass `repo_prefix` to prepend the repo
/// slug (dashboard style) and `show_branch` to append the branch name
/// (repo-detail style).  `list_prefix` is prepended as-is (used for
/// tree-indent connectors).
pub fn worktree_list_item_with_prefix(
    wt: &Worktree,
    state: &AppState,
    repo_prefix: Option<&str>,
    show_branch: bool,
    list_prefix: &str,
) -> ListItem<'static> {
    let is_active = wt.is_active();
    let status_color = match wt.status {
        WorktreeStatus::Active => state.theme.status_completed,
        WorktreeStatus::Merged => state.theme.label_info,
        WorktreeStatus::Abandoned => state.theme.status_failed,
    };
    let text_style = if is_active {
        Style::default()
    } else {
        Style::default().fg(state.theme.label_secondary)
    };

    let mut spans: Vec<Span<'static>> = Vec::new();

    if !list_prefix.is_empty() {
        spans.push(Span::raw(list_prefix.to_string()));
    }

    if let Some(prefix) = repo_prefix {
        spans.push(Span::styled(
            format!("{prefix}/"),
            Style::default().fg(state.theme.label_secondary),
        ));
    }

    // Ticket state icon + number — moved to front so it's visible before the slug.
    // ○ = open, ● = closed, ◉ = in_progress
    if let Some(ticket) = wt
        .ticket_id
        .as_ref()
        .and_then(|tid| state.data.ticket_map.get(tid))
    {
        let (icon, ticket_state_color) = match ticket.state.as_str() {
            "open" => ("○", state.theme.status_completed),
            "closed" => ("●", state.theme.label_secondary),
            "in_progress" => ("◉", state.theme.status_running),
            _ => ("·", state.theme.label_primary),
        };
        spans.push(Span::styled(
            format!("{} #{}  ", icon, ticket.source_id),
            Style::default().fg(ticket_state_color),
        ));
    }

    // Non-active status badge — also surfaced before the slug.
    if !is_active {
        spans.push(Span::styled(
            format!("[{}]  ", wt.status),
            Style::default().fg(status_color),
        ));
    }

    // Combined status symbol + workflow name/step — surfaced before the slug.
    // Agent takes symbol precedence over workflow; workflow name provides the label text.
    use conductor_core::agent::AgentRunStatus;
    use conductor_core::workflow::WorkflowRunStatus;
    let agent_run = state.data.latest_agent_runs.get(&wt.id);
    let wf_run = state.data.latest_workflow_runs_by_worktree.get(&wt.id);

    // Symbol priority: an active workflow run (Running/Waiting) always wins so the
    // root-level status is shown even when an agent step has already completed.
    // Agent status wins only when no active workflow run is present.
    let wf_active = wf_run.is_some_and(|wf| {
        matches!(
            wf.status,
            WorkflowRunStatus::Running | WorkflowRunStatus::Waiting
        )
    });
    let status_symbol: Option<(&'static str, ratatui::style::Color)> = if wf_active {
        wf_run.and_then(|wf| match wf.status {
            WorkflowRunStatus::Running => Some(("⚙", state.theme.label_accent)),
            WorkflowRunStatus::Waiting => Some(("⏸", state.theme.status_waiting)),
            _ => None,
        })
    } else if let Some(run) = agent_run {
        Some(match run.status {
            AgentRunStatus::Running => ("⚙", state.theme.status_running),
            AgentRunStatus::WaitingForFeedback => ("⏸", state.theme.status_waiting),
            AgentRunStatus::Idle => (IDLE_SYMBOL, state.theme.status_idle),
            AgentRunStatus::Completed => ("✓", state.theme.status_completed),
            AgentRunStatus::Failed => ("✗", state.theme.status_failed),
            AgentRunStatus::Cancelled => ("⊘", state.theme.status_cancelled),
        })
    } else {
        wf_run.and_then(|wf| match wf.status {
            WorkflowRunStatus::Running => Some(("⚙", state.theme.label_accent)),
            WorkflowRunStatus::Waiting => Some(("⏸", state.theme.status_waiting)),
            WorkflowRunStatus::Completed => Some(("✓", state.theme.label_secondary)),
            WorkflowRunStatus::Stopped => Some(("■", state.theme.label_warning)),
            WorkflowRunStatus::Failed if wf.stop_reason.is_some() => {
                Some(("■", state.theme.label_warning))
            }
            WorkflowRunStatus::Failed => Some(("✗", state.theme.status_failed)),
            _ => None,
        })
    };

    // Workflow label text (no symbol): "name › step" when active, "name" otherwise.
    let wf_label: Option<String> = wf_run.and_then(|wf| match wf.status {
        WorkflowRunStatus::Pending | WorkflowRunStatus::Cancelled => None,
        _ => {
            let is_active = matches!(
                wf.status,
                WorkflowRunStatus::Running | WorkflowRunStatus::Waiting
            );
            Some(if is_active {
                state
                    .data
                    .workflow_step_summaries
                    .get(&wf.id)
                    .map(
                        |s| match state.data.workflow_current_step_attempts.get(&wf.id) {
                            Some(a) => format!(
                                "{} › {} {}",
                                wf.display_name(),
                                s.step_name,
                                a.short_label()
                            ),
                            None => format!("{} › {}", wf.display_name(), s.step_name),
                        },
                    )
                    .unwrap_or_else(|| wf.display_name().to_string())
            } else {
                wf.display_name().to_string()
            })
        }
    });

    if let Some((symbol, color)) = status_symbol {
        let text = match &wf_label {
            Some(label) => format!("{symbol} {label}  "),
            None => format!("{symbol}  "),
        };
        spans.push(Span::styled(text, Style::default().fg(color)));
    }

    // Slug or branch — trailing identifier.
    // In repo-detail context (show_branch=true): show branch name.
    // In dashboard context (show_branch=false): show slug.
    if show_branch {
        spans.push(Span::styled(
            wt.branch.clone(),
            text_style.add_modifier(if is_active {
                Modifier::BOLD
            } else {
                Modifier::DIM
            }),
        ));
    } else {
        spans.push(Span::styled(
            wt.slug.clone(),
            text_style.add_modifier(if is_active {
                Modifier::BOLD
            } else {
                Modifier::DIM
            }),
        ));
    }

    // Show cumulative token totals: completed runs + active run overlay.
    let (mut total_in, mut total_out) = state
        .data
        .completed_token_totals_by_worktree
        .get(&wt.id)
        .copied()
        .unwrap_or((0, 0));

    // Add live-run tokens only if the run is still active (not yet counted in DB aggregate).
    if let Some(run) = agent_run {
        if run.is_active() {
            total_in += run.input_tokens.unwrap_or(0);
            total_out += run.output_tokens.unwrap_or(0);
        }
    }

    if total_in > 0 || total_out > 0 {
        spans.extend(token_flow_spans(
            &fmt_tokens_k(total_in),
            &fmt_tokens_k(total_out),
            &state.theme,
        ));
    }

    ListItem::new(Line::from(spans))
}

/// Build a single worktree-indicator dot span for a ticket row.
///
/// Always returns a span — `●` (green) when an active worktree exists,
/// `○` (dark gray) otherwise — so columns stay aligned.
pub fn ticket_worktree_dot_span(state: &AppState, ticket_id: &str) -> Span<'static> {
    let has_active = state
        .data
        .ticket_worktrees
        .get(ticket_id)
        .and_then(|wts| wts.iter().find(|w| w.is_active()))
        .is_some();
    if has_active {
        Span::styled("● ", Style::default().fg(state.theme.status_completed))
    } else {
        Span::styled("○ ", Style::default().fg(state.theme.label_secondary))
    }
}

/// Format a token count as `X.Xk` for values ≥ 1000, or plain integer otherwise.
pub(super) fn fmt_tokens_k(n: i64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Build a 3-span flow-format token display: `→ {in_k} ⊙ {out_k} →`
///
/// The `⊙` separator is styled dim (label_secondary) to visually distinguish
/// it from the counts, which use status_waiting color.
pub(super) fn token_flow_spans(in_k: &str, out_k: &str, theme: &Theme) -> Vec<Span<'static>> {
    vec![
        Span::styled(
            format!("  → {in_k} "),
            Style::default().fg(theme.status_waiting),
        ),
        Span::styled("⊙", Style::default().fg(theme.label_secondary)),
        Span::styled(
            format!(" {out_k} →"),
            Style::default().fg(theme.status_waiting),
        ),
    ]
}

/// Build optional agent-totals spans for a ticket row.
///
/// Compact views (dashboard, repo-detail) pass `show_duration: false`
/// to get `X.Xk↓ X.Xk↑ Xt`.  The full Tickets view passes `true` to also
/// show `Xm XXs`.
pub fn ticket_agent_total_spans(
    state: &AppState,
    ticket_id: &str,
    leading: &str,
    show_duration: bool,
) -> Vec<Span<'static>> {
    let Some(totals) = state.data.ticket_agent_totals.get(ticket_id) else {
        return Vec::new();
    };
    let in_k = fmt_tokens_k(totals.total_input_tokens);
    let out_k = fmt_tokens_k(totals.total_output_tokens);
    let suffix = if show_duration {
        let dur_secs = totals.total_duration_ms as f64 / 1000.0;
        let mins = (dur_secs / 60.0) as i64;
        let secs = (dur_secs % 60.0) as i64;
        format!(" {}t  {}m{:02}s", totals.total_turns, mins, secs)
    } else {
        format!(" {}t", totals.total_turns)
    };
    vec![
        Span::styled(
            format!("{leading}→ {in_k} "),
            Style::default().fg(state.theme.status_waiting),
        ),
        Span::styled("⊙", Style::default().fg(state.theme.label_secondary)),
        Span::styled(
            format!(" {out_k} →{suffix}"),
            Style::default().fg(state.theme.status_waiting),
        ),
    ]
}

/// Return the canonical (icon, color) pair for a gate type.
///
/// Used by both the pending-gates panel and the workflow run list to ensure
/// consistent iconography across views.
pub fn gate_type_icon(gate_type: Option<&GateType>, theme: &Theme) -> (&'static str, Color) {
    match gate_type {
        Some(GateType::PrChecks) => ("⏳", theme.status_waiting),
        Some(GateType::PrApproval | GateType::HumanApproval | GateType::HumanReview) => {
            ("👤", theme.label_warning)
        }
        Some(GateType::QualityGate) => ("🔍", theme.status_waiting),
        Some(GateType::Other(_)) | None => ("⏸", theme.status_waiting),
    }
}

/// Format an ISO 8601 timestamp as a compact elapsed duration string.
///
/// Returns strings like `"3m"`, `"1h 20m"`, `"2d 5h"`.
/// Returns an empty string if parsing fails or the timestamp is in the future.
pub fn format_elapsed(started_at: &str) -> String {
    format_elapsed_at(started_at, chrono::Utc::now())
}

/// [`format_elapsed`] measured against `now` instead of the real clock.
pub fn format_elapsed_at(started_at: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let parsed = chrono::DateTime::parse_from_rfc3339(started_at).or_else(|_| {
        // Also accept "YYYY-MM-DD HH:MM:SS" (no timezone) as UTC
        let with_tz = format!("{started_at}Z")
            .replace(' ', "T")
            .replace("ZZ", "Z");
        chrono::DateTime::parse_from_rfc3339(&with_tz)
    });

    let Ok(started) = parsed else {
        return String::new();
    };

    let elapsed = now.signed_duration_since(started);
    if elapsed.num_seconds() <= 0 {
        return String::new();
    }

    format_duration_compact(elapsed)
}

/// Format a chrono Duration as a compact human-readable string.
fn format_duration_compact(elapsed: chrono::Duration) -> String {
    let total_secs = elapsed.num_seconds();
    let mins = total_secs / 60;
    let hours = mins / 60;
    let days = hours / 24;

    if days > 0 {
        let remaining_hours = hours % 24;
        if remaining_hours > 0 {
            format!("{days}d {remaining_hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        let remaining_mins = mins % 60;
        if remaining_mins > 0 {
            format!("{hours}h {remaining_mins}m")
        } else {
            format!("{hours}h")
        }
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        "<1m".to_string()
    }
}

/// Status symbol for an idle interactive session (RFC 021). Distinct from the
/// running (⚙), waiting (⏸), completed (✓), failed (✗) and cancelled (⊘) symbols.
pub const IDLE_SYMBOL: &str = "◌";

/// Format an RFC 3339 timestamp as local `HH:MM`, or `None` if unparseable.
pub fn format_local_hhmm(ts: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
}

/// "idle since HH:MM" text for an idle run, followed by the last assistant
/// message (`result_text`) collapsed to a single truncated line.
pub fn idle_detail_text(run: &conductor_core::agent::AgentRun, max_message: usize) -> String {
    let since = run
        .idle_since
        .as_deref()
        .and_then(format_local_hhmm)
        .map(|t| format!(" idle since {t}"))
        .unwrap_or_default();
    let message = run
        .result_text
        .as_deref()
        .map(|m| m.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|m| !m.is_empty())
        .map(|m| format!(" — {}", truncate(&m, max_message)))
        .unwrap_or_default();
    format!("{since}{message}")
}

/// The `Agent: [idle] …` detail line shared by the repo and worktree detail views.
pub fn idle_status_line<'a>(
    run: &conductor_core::agent::AgentRun,
    theme: &crate::theme::Theme,
) -> ratatui::text::Line<'a> {
    use ratatui::style::Style;
    use ratatui::text::{Line, Span};
    Line::from(vec![
        Span::styled("Agent: ", Style::default().fg(theme.label_secondary)),
        Span::styled("[idle]", Style::default().fg(theme.status_idle)),
        Span::styled(
            idle_detail_text(run, 80),
            Style::default().fg(theme.label_secondary),
        ),
    ])
}

/// Truncate a string to at most `max` characters, appending "…" if truncated.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

// ── Per-pane `/` search (#3658) ─────────────────────────────────────────────

/// `" (/query)"` for a pane title when the pane's search has a query, else empty.
pub fn search_title_suffix(state: &AppState, pane: SearchPane) -> String {
    state.search(pane).title_suffix()
}

/// While `pane`'s search is being typed, take the bottom line of `area` for the
/// search bar and draw it there. Returns the area left for the pane.
pub fn reserve_search_bar(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    pane: SearchPane,
) -> Rect {
    let search = state.search(pane);
    if !search.editing || area.height <= 1 {
        return area;
    }
    let bar = Rect {
        y: area.y + area.height - 1,
        height: 1,
        ..area
    };
    frame.render_widget(Paragraph::new(search_bar_line(search, &state.theme)), bar);
    Rect {
        height: area.height - 1,
        ..area
    }
}

/// The one-line search bar (`/query█`) for `search`.
pub fn search_bar_line(search: &SearchState, theme: &Theme) -> Line<'static> {
    let accent = Style::default().fg(theme.label_accent);
    Line::from(vec![
        Span::styled("/", accent),
        Span::raw(search.query.clone()),
        Span::styled("\u{2588}", accent),
    ])
}

/// Style of a find match inside a highlighted row.
pub fn search_match_style(theme: &Theme) -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(theme.label_warning)
        .add_modifier(Modifier::BOLD)
}

/// The rows of a `List` of `len` single-line items that ratatui draws in a
/// viewport `height` rows tall, given the list state's `selected` and `offset`.
/// Reproduces ratatui 0.29's `List` scrolling (no scroll padding): offset and
/// selection are clamped to the last item, then the window moves just enough
/// to keep the selection visible. Find highlighting is built only for these
/// rows (#3714).
pub fn list_visible_window(
    len: usize,
    selected: Option<usize>,
    offset: usize,
    height: usize,
) -> Range<usize> {
    if len == 0 || height == 0 {
        return 0..0;
    }
    let mut first = offset.min(len - 1);
    // ratatui treats no selection as row 0 when scrolling, so an offset past
    // row 0 snaps back to it.
    let sel = selected.unwrap_or(0).min(len - 1);
    if sel >= first + height {
        first = sel + 1 - height;
    }
    if sel < first {
        first = sel;
    }
    first..(first + height).min(len)
}

/// `query_lower` for row `idx` when it is inside the visible `window`, else
/// `None`, so off-screen rows skip `match_ranges` entirely.
pub fn visible_query<'a>(
    query_lower: Option<&'a str>,
    window: &Range<usize>,
    idx: usize,
) -> Option<&'a str> {
    query_lower.filter(|_| window.contains(&idx))
}

/// Split `text` into spans with `base` style, marking every case-insensitive
/// match of `query_lower` with the find-match style.
pub fn highlight_matches(
    text: String,
    query_lower: Option<&str>,
    base: Style,
    theme: &Theme,
) -> Vec<Span<'static>> {
    let ranges = query_lower
        .map(|q| match_ranges(&text, q))
        .unwrap_or_default();
    if ranges.is_empty() {
        return vec![Span::styled(text, base)];
    }
    let hit = base.patch(search_match_style(theme));
    let mut spans = Vec::with_capacity(ranges.len() * 2 + 1);
    let mut pos = 0;
    for r in ranges {
        if r.start > pos {
            spans.push(Span::styled(text[pos..r.start].to_string(), base));
        }
        spans.push(Span::styled(text[r.start..r.end].to_string(), hit));
        pos = r.end;
    }
    if pos < text.len() {
        spans.push(Span::styled(text[pos..].to_string(), base));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use conductor_core::test_helpers::t0;

    // ── list_visible_window (#3714) ─────────────────────────────────────────

    /// The window ratatui's `List` actually draws for these inputs.
    fn ratatui_window(
        len: usize,
        selected: Option<usize>,
        offset: usize,
        height: usize,
    ) -> Range<usize> {
        use ratatui::backend::TestBackend;
        use ratatui::widgets::{List, ListState};
        use ratatui::Terminal;

        let mut terminal = Terminal::new(TestBackend::new(20, height as u16)).unwrap();
        let items: Vec<ListItem> = (0..len).map(|i| ListItem::new(format!("{i}"))).collect();
        let mut state = ListState::default().with_offset(offset);
        state.select(selected);
        terminal
            .draw(|f| f.render_stateful_widget(List::new(items), f.area(), &mut state))
            .unwrap();
        state.offset()..(state.offset() + height).min(len)
    }

    #[test]
    fn list_visible_window_matches_ratatui_list_rendering() {
        for len in [1usize, 2, 5, 50] {
            for height in [1usize, 3, 10] {
                for offset in [0, 1, len / 2, len.saturating_sub(1), len + 3] {
                    for selected in [None, Some(0), Some(len / 2), Some(len - 1), Some(len + 2)] {
                        assert_eq!(
                            list_visible_window(len, selected, offset, height),
                            ratatui_window(len, selected, offset, height),
                            "len={len} height={height} offset={offset} selected={selected:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn list_visible_window_edge_cases() {
        assert_eq!(list_visible_window(0, Some(3), 2, 10), 0..0);
        assert_eq!(list_visible_window(10, Some(3), 0, 0), 0..0);
        // Shorter than the viewport: every row.
        assert_eq!(list_visible_window(4, Some(2), 0, 10), 0..4);
        // Selection below the viewport scrolls down to it.
        assert_eq!(list_visible_window(100, Some(40), 0, 10), 31..41);
        // Selection above the offset scrolls up to it.
        assert_eq!(list_visible_window(100, Some(5), 20, 10), 5..15);
    }

    #[test]
    fn visible_query_only_inside_window() {
        let window = 10..20;
        assert_eq!(visible_query(Some("q"), &window, 10), Some("q"));
        assert_eq!(visible_query(Some("q"), &window, 19), Some("q"));
        assert_eq!(visible_query(Some("q"), &window, 20), None);
        assert_eq!(visible_query(Some("q"), &window, 3), None);
        assert_eq!(visible_query(None, &window, 12), None);
    }

    #[test]
    fn off_screen_row_is_one_plain_span_and_skips_match_ranges() {
        let theme = Theme::default();
        let base = Style::default();
        let text = "a match — here".to_string();
        let window = 0..5;

        crate::state::reset_match_ranges_calls();
        let off = highlight_matches(
            text.clone(),
            visible_query(Some("match"), &window, 7),
            base,
            &theme,
        );
        assert_eq!(crate::state::match_ranges_calls(), 0);
        assert_eq!(off, vec![Span::styled(text.clone(), base)]);

        let on = highlight_matches(
            text.clone(),
            visible_query(Some("match"), &window, 2),
            base,
            &theme,
        );
        assert_eq!(crate::state::match_ranges_calls(), 1);
        let hit: Vec<_> = on
            .iter()
            .filter(|s| s.style == base.patch(search_match_style(&theme)))
            .collect();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].content, "match");
        let joined: String = on.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn stale_footer_warning_messages() {
        let mut state = AppState::new();
        assert!(stale_footer_warning(&state).is_none());
        state.stale_process_count = 2;
        assert!(stale_footer_warning(&state).unwrap().contains("2 stale"));
        state.tui_is_stale = true;
        assert!(stale_footer_warning(&state)
            .unwrap()
            .contains("TUI is on an old build"));
    }

    fn idle_run(
        result_text: Option<&str>,
        idle_since: Option<&str>,
    ) -> conductor_core::agent::AgentRun {
        conductor_core::agent::AgentRun {
            id: "r".into(),
            worktree_id: Some("w".into()),
            repo_id: None,
            session_id: None,
            prompt: String::new(),
            status: conductor_core::agent::AgentRunStatus::Idle,
            result_text: result_text.map(str::to_string),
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
            runtime: "interactive".into(),
            idle_since: idle_since.map(str::to_string),
            subprocess_started_at: None,
            usage_estimated: false,
        }
    }

    #[test]
    fn idle_detail_text_since_and_message() {
        let run = idle_run(Some("All done"), Some("2026-01-01T12:34:56Z"));
        let text = idle_detail_text(&run, 80);
        assert!(text.starts_with(" idle since "), "{text}");
        assert!(text.ends_with(" — All done"), "{text}");
    }

    #[test]
    fn idle_detail_text_missing_result_text() {
        let run = idle_run(None, Some("2026-01-01T12:34:56Z"));
        let text = idle_detail_text(&run, 80);
        assert!(text.starts_with(" idle since "), "{text}");
        assert!(!text.contains('—'), "{text}");
        let blank = idle_run(Some("  \n "), Some("2026-01-01T12:34:56Z"));
        assert!(!idle_detail_text(&blank, 80).contains('—'));
    }

    #[test]
    fn idle_detail_text_truncates_and_collapses_whitespace() {
        let run = idle_run(Some("one\n\ntwo   three four five six"), None);
        assert_eq!(idle_detail_text(&run, 80), " — one two three four five six");
        let long = idle_run(Some(&"x".repeat(100)), None);
        let text = idle_detail_text(&long, 20);
        assert_eq!(text, format!(" — {}...", "x".repeat(17)));
    }

    #[test]
    fn idle_detail_text_invalid_timestamp_omits_since() {
        let run = idle_run(Some("hi"), Some("not-a-time"));
        assert_eq!(idle_detail_text(&run, 80), " — hi");
        assert_eq!(idle_detail_text(&idle_run(None, None), 80), "");
    }

    #[test]
    fn idle_symbol_differs_from_other_statuses() {
        for other in ["⚙", "⏸", "✓", "✗", "⊘"] {
            assert_ne!(IDLE_SYMBOL, other);
        }
    }

    #[test]
    fn format_local_hhmm_parses_and_rejects() {
        let out = format_local_hhmm("2026-01-01T12:34:56Z").unwrap();
        assert_eq!(out.len(), 5);
        assert_eq!(&out[2..3], ":");
        assert!(format_local_hhmm("nope").is_none());
    }

    #[test]
    fn format_elapsed_minutes() {
        let ts = (t0() - chrono::Duration::minutes(3)).to_rfc3339();
        assert_eq!(format_elapsed_at(&ts, t0()), "3m");
    }

    #[test]
    fn format_elapsed_hours_and_minutes() {
        let ts = (t0() - chrono::Duration::minutes(80)).to_rfc3339();
        assert_eq!(format_elapsed_at(&ts, t0()), "1h 20m");
    }

    #[test]
    fn format_elapsed_days_and_hours() {
        let ts = (t0() - chrono::Duration::hours(53)).to_rfc3339();
        assert_eq!(format_elapsed_at(&ts, t0()), "2d 5h");
    }

    #[test]
    fn format_elapsed_less_than_one_minute() {
        let ts = (t0() - chrono::Duration::seconds(30)).to_rfc3339();
        assert_eq!(format_elapsed_at(&ts, t0()), "<1m");
    }

    #[test]
    fn format_elapsed_future_timestamp_returns_empty() {
        let ts = (t0() + chrono::Duration::hours(1)).to_rfc3339();
        assert_eq!(format_elapsed_at(&ts, t0()), "");
    }

    #[test]
    fn format_elapsed_invalid_input_returns_empty() {
        assert_eq!(format_elapsed_at("not-a-date", t0()), "");
        assert_eq!(format_elapsed_at("", t0()), "");
    }

    #[test]
    fn format_elapsed_fractional_seconds() {
        let ts = (t0() - chrono::Duration::minutes(5))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        assert_eq!(format_elapsed_at(&ts, t0()), "5m");
    }

    #[test]
    fn format_elapsed_with_timezone_offset() {
        // Use a fixed offset timestamp that is 2 hours ago
        let now = t0();
        let two_hours_ago = now - chrono::Duration::hours(2);
        let offset = chrono::FixedOffset::east_opt(5 * 3600).unwrap();
        let with_offset = two_hours_ago.with_timezone(&offset).to_rfc3339();
        assert_eq!(format_elapsed_at(&with_offset, now), "2h");
    }

    // ── fmt_tokens_k ────────────────────────────────────────────────────

    #[test]
    fn fmt_tokens_k_below_1000() {
        assert_eq!(fmt_tokens_k(0), "0");
        assert_eq!(fmt_tokens_k(999), "999");
    }

    #[test]
    fn fmt_tokens_k_at_1000() {
        assert_eq!(fmt_tokens_k(1000), "1.0k");
    }

    #[test]
    fn fmt_tokens_k_large() {
        assert_eq!(fmt_tokens_k(12500), "12.5k");
        assert_eq!(fmt_tokens_k(100000), "100.0k");
    }

    // ── hex_to_color ────────────────────────────────────────────────────

    #[test]
    fn hex_to_color_six_digit() {
        assert_eq!(hex_to_color("#ff0000"), Color::Rgb(255, 0, 0));
        assert_eq!(hex_to_color("00ff00"), Color::Rgb(0, 255, 0));
    }

    #[test]
    fn hex_to_color_three_digit_shorthand() {
        assert_eq!(hex_to_color("#f00"), Color::Rgb(255, 0, 0));
    }

    #[test]
    fn hex_to_color_invalid_fallback() {
        // Empty and wrong-length strings return DarkGray
        assert_eq!(hex_to_color(""), Color::DarkGray);
        assert_eq!(hex_to_color("12345"), Color::DarkGray);
        assert_eq!(hex_to_color("1"), Color::DarkGray);
    }

    // ── label_fg ────────────────────────────────────────────────────────

    #[test]
    fn label_fg_dark_bg_returns_white() {
        assert_eq!(label_fg(Color::Rgb(0, 0, 0)), Color::White);
    }

    #[test]
    fn label_fg_light_bg_returns_black() {
        assert_eq!(label_fg(Color::Rgb(255, 255, 255)), Color::Black);
    }

    #[test]
    fn label_fg_non_rgb_returns_white() {
        assert_eq!(label_fg(Color::Blue), Color::White);
    }

    // ── truncate ────────────────────────────────────────────────────────

    #[test]
    fn truncate_short_string() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn truncate_exact_length() {
        assert_eq!(truncate("hello", 5), "hello");
    }

    #[test]
    fn truncate_long_string() {
        let result = truncate("hello world this is long", 10);
        assert!(result.ends_with("..."));
        assert!(result.chars().count() <= 10);
    }

    // ── format_duration_compact ─────────────────────────────────────────

    #[test]
    fn format_duration_exact_hours() {
        let d = chrono::Duration::hours(3);
        assert_eq!(format_duration_compact(d), "3h");
    }

    #[test]
    fn format_duration_exact_days() {
        let d = chrono::Duration::days(2);
        assert_eq!(format_duration_compact(d), "2d");
    }
}

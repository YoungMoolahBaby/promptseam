//! Everything that is drawn: Strip mode, Full Chain + Trust/Needs mode, and Inline Diff.
//!
//! Accessibility: every semantic color is paired with a distinct symbol and plain text
//! (colorblind-safe), uses ANSI theme colors, and automatically honors `NO_COLOR`.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Padding, Paragraph, Wrap},
};

use crate::{
    app::{App, DiffView, NodeId, RowKind, SessionView, TreeRow, check_label},
    chain::{CheckStatus, PromptTurn, SeamStatus, SeamSummary},
    protocol::{self, AttentionState},
};

/// Calm, accessible semantic style palette (respects terminal theme & `NO_COLOR`).
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub color: bool,
}

impl Theme {
    pub fn from_env() -> Self {
        Self {
            color: std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()),
        }
    }

    pub fn mono() -> Self {
        Self { color: false }
    }

    pub fn ok(self) -> Style {
        if self.color {
            Style::new().fg(Color::Green)
        } else {
            Style::new()
        }
    }

    pub fn warn(self) -> Style {
        if self.color {
            Style::new().fg(Color::Yellow)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        }
    }

    pub fn err(self) -> Style {
        if self.color {
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        }
    }

    pub fn accent(self) -> Style {
        if self.color {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().add_modifier(Modifier::BOLD)
        }
    }

    pub fn muted(self) -> Style {
        Style::new().add_modifier(Modifier::DIM)
    }

    pub fn selected(self) -> Style {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    }

    pub fn check_style(self, status: &CheckStatus) -> Style {
        match status {
            CheckStatus::Passed => self.ok(),
            CheckStatus::Failed => self.err(),
            CheckStatus::Stale { .. } => self.warn(),
            CheckStatus::NotChecked => self.muted(),
        }
    }

    pub fn seam_style(self, summary: SeamSummary) -> Style {
        match summary {
            SeamSummary::Clean => self.ok(),
            SeamSummary::Changed(_) | SeamSummary::SharedDir => self.warn(),
            SeamSummary::NotChecked => self.muted(),
        }
    }
}

/// Height threshold at or below which `promptseam` switches to compact Strip mode.
pub const STRIP_MAX_HEIGHT: u16 = 8;

/// Top-level draw entry point (uses `NO_COLOR` env automatically).
pub fn draw(frame: &mut Frame, app: &App) {
    draw_with_theme(frame, app, Theme::from_env());
}

/// Draw with an explicit `Theme` (used by `TestBackend` tests for color & mono checks).
pub fn draw_with_theme(frame: &mut Frame, app: &App, theme: Theme) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    if let Some(diff) = &app.diff {
        draw_diff(frame, area, diff, theme);
        return;
    }

    if app.sessions.is_empty() {
        draw_empty_state(frame, area, theme);
        return;
    }

    // Height <= STRIP_MAX_HEIGHT: ultra-compact multi-session Strip above/below a 2x2 grid.
    if area.height <= STRIP_MAX_HEIGHT {
        draw_strip(frame, area, app, theme);
    } else {
        draw_full(frame, area, app, theme);
    }
}

/// Empty state when started outside any Git repository with no registered sessions.
fn draw_empty_state(frame: &mut Frame, area: Rect, theme: Theme) {
    let [title, body, help] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);

    frame.render_widget(
        Line::from(Span::styled(" promptseam", theme.accent())),
        title,
    );

    let msg = vec![
        Line::from(Span::styled(
            "Not connected to a Git repository or agent session yet.",
            theme.muted(),
        )),
        Line::from(""),
        Line::from("Run promptseam inside a Git repo, or emit events with `promptseam emit`."),
    ];
    let panel = Paragraph::new(msg).wrap(Wrap { trim: true }).block(
        Block::bordered()
            .title(" Status ")
            .border_style(theme.muted())
            .padding(Padding::symmetric(2, 1)),
    );
    frame.render_widget(panel, body);
    frame.render_widget(
        Line::from(Span::styled(" r refresh  q quit", theme.muted())),
        help,
    );
}

/// Depth 0 Strip mode: 1 calm line per session (up to 4) for 2×2 grid workflows.
fn draw_strip(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    let show_help = area.height > app.sessions.len() as u16;
    let [rows_area, help_area] = if show_help {
        Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area)
    } else {
        Layout::vertical([Constraint::Min(0), Constraint::Length(0)]).areas(area)
    };

    let mut lines = Vec::with_capacity(app.sessions.len());
    for (idx, session) in app.sessions.iter().enumerate() {
        let is_selected = idx == app.active_session;
        lines.push(format_strip_row(idx + 1, session, is_selected, theme));
    }
    frame.render_widget(Paragraph::new(lines), rows_area);

    if show_help {
        let help = format_help_line(area.width, app.status_note.as_deref(), true, theme);
        frame.render_widget(help, help_area);
    }
}

fn format_strip_row(
    slot_num: usize,
    session: &SessionView,
    is_selected: bool,
    theme: Theme,
) -> Line<'static> {
    let c = &session.chain;
    let branch = c.branch.as_deref().unwrap_or("no-branch");
    let safe = match &c.safe_commit {
        Some(sc) => format!(
            "safe {} {}",
            sc.short_sha,
            protocol::short_clock(&sc.time).unwrap_or_else(|| "--:--".to_string())
        ),
        None => "no commits".to_string(),
    };

    let active_part = if !c.active.prompts.is_empty() {
        let last_clock = c
            .active
            .prompts
            .last()
            .and_then(|p| protocol::short_clock(&p.time_start))
            .unwrap_or_else(|| "--:--".to_string());
        format!("{}p ({last_clock})", c.active.prompts.len())
    } else if !c.active.uncommitted_files.is_empty() {
        format!("{}f dirty", c.active.uncommitted_files.len())
    } else {
        "clean".to_string()
    };

    let seam_text = match c.seam_summary {
        SeamSummary::Clean => "seams ✓".to_string(),
        SeamSummary::Changed(n) => format!("{n} gap !"),
        SeamSummary::SharedDir => "shared ~".to_string(),
        SeamSummary::NotChecked => "seams ?".to_string(),
    };
    let seam_style = theme.seam_style(c.seam_summary);

    let check_text = format!("checks {}", c.active.check_summary.symbol());
    let check_style = theme.check_style(&c.active.check_summary);

    let (attn_text, attn_style) = format_attention(
        c.attention,
        c.attention_reason.as_deref(),
        c.connected,
        theme,
    );

    let prefix = if is_selected { ">" } else { " " };
    let base_style = if is_selected {
        theme.selected()
    } else {
        Style::new()
    };

    let mut spans = vec![
        Span::styled(format!("{prefix}[{slot_num}] "), theme.accent()),
        Span::styled(format!("{}/{branch}", session.label), base_style),
        Span::styled(format!("  {safe} │ "), theme.muted()),
        Span::styled(active_part, base_style),
        Span::styled(" │ ", theme.muted()),
        Span::styled(seam_text, seam_style),
        Span::styled(" │ ", theme.muted()),
        Span::styled(check_text, check_style),
        Span::styled(" │ ", theme.muted()),
        Span::styled(attn_text, attn_style),
    ];

    if is_selected {
        // Strip DIM so inverted selection stays crisp and high-contrast across terminal themes.
        for sp in &mut spans {
            sp.style = sp
                .style
                .remove_modifier(Modifier::DIM)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
    }
    Line::from(spans)
}

/// Depth 1–2 Full mode: Orientation + Session bar, Chain tree, and Needs You / Can You Trust It?.
fn draw_full(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    let [header_area, body_area, help_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, header_area, app, theme);

    let Some(session) = app.current_session() else {
        return;
    };
    let rows = app.visible_rows();
    let selected_row = app
        .selected
        .as_ref()
        .and_then(|id| rows.iter().find(|r| &r.id == id));

    if area.width >= 84 {
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(54), Constraint::Percentage(46)])
                .areas(body_area);
        let [needs_area, trust_area] =
            Layout::vertical([Constraint::Length(5), Constraint::Min(0)]).areas(right);

        draw_chain_panel(frame, left, session, &rows, app.selected.as_ref(), theme);
        draw_needs_panel(frame, needs_area, session, theme);
        draw_trust_panel(frame, trust_area, session, selected_row, theme);
    } else {
        // Narrow side-by-side split pane: 1-line Needs banner + Chain + compact Trust below.
        let detail_height = (body_area.height / 3).clamp(5, 10);
        let [needs_line, chain_area, detail_area] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(detail_height),
        ])
        .areas(body_area);

        frame.render_widget(narrow_needs_line(session, theme), needs_line);
        draw_chain_panel(
            frame,
            chain_area,
            session,
            &rows,
            app.selected.as_ref(),
            theme,
        );
        draw_trust_panel(frame, detail_area, session, selected_row, theme);
    }

    let help = format_help_line(area.width, app.status_note.as_deref(), false, theme);
    frame.render_widget(help, help_area);
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    let mut spans = vec![Span::styled(" promptseam", theme.accent())];
    if app.sessions.len() > 1 {
        spans.push(Span::styled(" │ ", theme.muted()));
        for (i, s) in app.sessions.iter().enumerate() {
            let tag = format!("[{}] {}", i + 1, s.label);
            let style = if i == app.active_session {
                theme.selected()
            } else {
                theme.muted()
            };
            spans.push(Span::styled(tag, style));
            spans.push(Span::raw(" "));
        }
    }

    if let Some(session) = app.current_session() {
        let c = &session.chain;
        let branch = c.branch.as_deref().unwrap_or("no-branch");
        let safe = match &c.safe_commit {
            Some(sc) => format!(
                "safe {} {}",
                sc.short_sha,
                protocol::short_clock(&sc.time).unwrap_or_else(|| "--:--".to_string())
            ),
            None => "no commits".to_string(),
        };
        let harness = if c.connected {
            c.harness.as_deref().unwrap_or("connected")
        } else {
            "hooks off"
        };
        spans.push(Span::styled(
            format!(" · {} ({branch}) · {safe} · {harness}", session.label),
            theme.muted(),
        ));
    }

    frame.render_widget(Line::from(spans), area);
}

fn draw_chain_panel(
    frame: &mut Frame,
    area: Rect,
    session: &SessionView,
    rows: &[TreeRow],
    selected: Option<&NodeId>,
    theme: Theme,
) {
    let c = &session.chain;
    let title = format!(
        " Chain ({} commits · {} active prompts) ",
        c.commits.len(),
        c.active.prompts.len()
    );
    let block = Block::bordered()
        .title(title)
        .border_style(theme.muted())
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No commits or prompts recorded yet.",
                theme.muted(),
            ))
            .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }

    let sel_idx = selected
        .and_then(|id| rows.iter().position(|r| &r.id == id))
        .unwrap_or(0);
    let height = inner.height as usize;
    let scroll = if height == 0 || sel_idx < height {
        0
    } else {
        sel_idx + 1 - height
    };

    let lines: Vec<Line<'static>> = rows
        .iter()
        .skip(scroll)
        .take(height.max(1))
        .map(|row| render_tree_row(session, row, selected == Some(&row.id), theme))
        .collect();

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_tree_row(
    session: &SessionView,
    row: &TreeRow,
    is_selected: bool,
    theme: Theme,
) -> Line<'static> {
    let indent = "  ".repeat(row.depth as usize);
    let caret = if row.expandable {
        if row.expanded { "▾ " } else { "▸ " }
    } else {
        "  "
    };

    let mut spans = vec![Span::raw(indent), Span::styled(caret, theme.muted())];

    match &row.kind {
        RowKind::Commit(ci) => {
            let commit = &session.chain.commits[*ci];
            let clock = protocol::short_clock(&commit.time).unwrap_or_else(|| "--:--".to_string());
            let prompt_badge = if commit.prompts.is_empty() {
                String::new()
            } else {
                format!(" ({}p)", commit.prompts.len())
            };
            spans.push(Span::styled("✓ ", theme.ok()));
            spans.push(Span::styled(
                format!("{clock} {} ", commit.short_sha),
                theme.muted(),
            ));
            spans.push(Span::raw(commit.subject.clone()));
            if !prompt_badge.is_empty() {
                spans.push(Span::styled(prompt_badge, theme.muted()));
            }
            if !commit.checks.is_empty() {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(
                    commit.check_summary.symbol().to_string(),
                    theme.check_style(&commit.check_summary),
                ));
            }
        }
        RowKind::ActiveHeader => {
            let files_n = session.chain.active.uncommitted_files.len();
            match session.chain.active.heading.as_deref() {
                Some(heading) if !heading.is_empty() => {
                    spans.push(Span::styled("● Active: ", theme.accent()));
                    spans.push(Span::raw(sanitize_inline(heading)));
                }
                _ => {
                    spans.push(Span::styled("● Active", theme.accent()));
                }
            }
            if files_n > 0 {
                spans.push(Span::styled(format!(" ({files_n}f)"), theme.muted()));
            }
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                session.chain.active.check_summary.symbol().to_string(),
                theme.check_style(&session.chain.active.check_summary),
            ));
        }
        RowKind::Prompt {
            commit_idx,
            prompt_idx,
        } => {
            let turn = get_prompt(session, *commit_idx, *prompt_idx);
            let clock =
                protocol::short_clock(&turn.time_start).unwrap_or_else(|| "--:--".to_string());
            let snippet = one_line_snippet(&turn.prompt, 46);
            spans.push(Span::styled(format!("{clock} "), theme.muted()));
            spans.push(Span::raw(format!("\"{snippet}\"")));
            if turn.in_progress {
                spans.push(Span::styled(" (working)", theme.accent()));
            } else if !turn.files.is_empty() {
                let (add, del) = sum_stats(&turn.files);
                spans.push(Span::styled(
                    format!(" +{} -{} ({}f)", add, del, turn.files.len()),
                    theme.muted(),
                ));
            }
        }
        RowKind::Seam {
            status,
            time,
            label,
        } => {
            let clock = time
                .as_deref()
                .and_then(protocol::short_clock)
                .map(|c| format!("{c} "))
                .unwrap_or_default();
            let (msg, style) = match status {
                SeamStatus::Changed {
                    files, head_moved, ..
                } => {
                    let extra = if *head_moved { ", HEAD moved" } else { "" };
                    (
                        format!(
                            "! {clock}{label}: {} file(s) changed outside prompt{extra}",
                            files.len()
                        ),
                        theme.warn(),
                    )
                }
                SeamStatus::SharedDirAmbiguous => (
                    format!("~ {clock}{label}: shared dir (ambiguous)"),
                    theme.warn(),
                ),
                SeamStatus::NotChecked(reason) => (
                    format!("? {clock}{label}: not checked ({reason})"),
                    theme.muted(),
                ),
                SeamStatus::Clean => (format!("✓ {clock}{label}: clean"), theme.ok()),
            };
            spans.push(Span::styled(msg, style));
        }
        RowKind::File {
            stat, has_counts, ..
        } => {
            spans.push(Span::raw(stat.path.clone()));
            if stat.binary {
                spans.push(Span::styled(" (binary)", theme.muted()));
            } else if *has_counts && (stat.added > 0 || stat.removed > 0) {
                spans.push(Span::styled(format!(" +{}", stat.added), theme.ok()));
                spans.push(Span::styled(format!(" -{}", stat.removed), theme.err()));
            }
        }
    }

    if is_selected {
        for sp in &mut spans {
            sp.style = sp
                .style
                .remove_modifier(Modifier::DIM)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD);
        }
    }
    Line::from(spans)
}

/// Single-line Needs You banner for narrow split panes so urgent states are never hidden.
fn narrow_needs_line(session: &SessionView, theme: Theme) -> Line<'static> {
    let c = &session.chain;
    if !c.connected {
        return Line::from(Span::styled(
            " ? Hooks off — prompts & gaps not checked",
            theme.muted(),
        ));
    }
    if c.attention == AttentionState::Waiting {
        let (msg, style) =
            format_attention(c.attention, c.attention_reason.as_deref(), true, theme);
        return Line::from(Span::styled(format!(" {msg}"), style));
    }
    if let SeamSummary::Changed(n) = c.seam_summary {
        return Line::from(Span::styled(
            format!(" ! {n} between-prompt gap(s) changed (press d for diff)"),
            theme.warn(),
        ));
    }
    if !c.active.overlaps.is_empty() {
        return Line::from(Span::styled(
            format!(
                " ~ {} file(s) re-touched after earlier commit",
                c.active.overlaps.len()
            ),
            theme.warn(),
        ));
    }
    let (msg, style) = format_attention(c.attention, c.attention_reason.as_deref(), true, theme);
    Line::from(vec![
        Span::styled(" Needs you: ", theme.muted()),
        Span::styled(msg, style),
    ])
}

fn draw_needs_panel(frame: &mut Frame, area: Rect, session: &SessionView, theme: Theme) {
    let c = &session.chain;
    let mut lines = Vec::new();

    if !c.connected {
        lines.push(Line::from(Span::styled(
            "? No harness connected (Git-only mode).",
            theme.muted(),
        )));
        lines.push(Line::from(Span::styled(
            "  Prompts & between-prompt seams: not checked.",
            theme.muted(),
        )));
    } else {
        let (attn_text, attn_style) =
            format_attention(c.attention, c.attention_reason.as_deref(), true, theme);
        lines.push(Line::from(Span::styled(attn_text, attn_style)));

        if let SeamSummary::Changed(n) = c.seam_summary {
            lines.push(Line::from(Span::styled(
                format!("! {n} between-prompt gap(s) changed — press d to inspect."),
                theme.warn(),
            )));
        } else if !c.active.overlaps.is_empty() {
            lines.push(Line::from(Span::styled(
                format!(
                    "~ {} file(s) re-touched after earlier commit.",
                    c.active.overlaps.len()
                ),
                theme.warn(),
            )));
        } else if !c.active.is_empty() && c.attention == AttentionState::Idle {
            lines.push(Line::from("Ready to review & commit active work."));
        } else {
            lines.push(Line::from(Span::styled(
                "Nothing urgent right now.",
                theme.muted(),
            )));
        }
    }

    if c.skipped_event_lines > 0 {
        lines.push(Line::from(Span::styled(
            format!(
                "? {} unreadable event line(s) skipped.",
                c.skipped_event_lines
            ),
            theme.warn(),
        )));
    }

    let panel = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::bordered()
            .title(" Needs you ")
            .border_style(theme.muted())
            .padding(Padding::horizontal(1)),
    );
    frame.render_widget(panel, area);
}

fn draw_trust_panel(
    frame: &mut Frame,
    area: Rect,
    session: &SessionView,
    selected: Option<&TreeRow>,
    theme: Theme,
) {
    let mut lines: Vec<Line<'static>> = Vec::new();

    match selected.map(|r| &r.kind) {
        Some(RowKind::Prompt {
            commit_idx,
            prompt_idx,
        }) => {
            let turn = get_prompt(session, *commit_idx, *prompt_idx);
            let start = protocol::short_clock(&turn.time_start).unwrap_or_else(|| "--:--".into());
            let end = turn
                .time_end
                .as_deref()
                .and_then(protocol::short_clock)
                .unwrap_or_else(|| {
                    if turn.in_progress {
                        "now".to_string()
                    } else {
                        "ended?".to_string()
                    }
                });
            lines.push(Line::from(Span::styled(
                format!("Prompt {start} → {end} ({})", turn.harness),
                theme.accent(),
            )));
            lines.push(Line::from(format!("\"{}\"", turn.prompt)));
            lines.push(Line::from(""));
            lines.push(seam_detail_line("Seam before: ", &turn.seam_before, theme));
            push_check_lines(&mut lines, &turn.checks, theme);
            if !turn.files.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("Files ({}):", turn.files.len()),
                    theme.muted(),
                )));
                for f in turn.files.iter().take(6) {
                    lines.push(Line::from(format!(
                        "  {} (+{} -{})",
                        f.path, f.added, f.removed
                    )));
                }
                if turn.files.len() > 6 {
                    lines.push(Line::from(Span::styled(
                        format!("  … +{} more", turn.files.len() - 6),
                        theme.muted(),
                    )));
                }
            }
        }
        Some(RowKind::Commit(ci)) => {
            let commit = &session.chain.commits[*ci];
            let clock = protocol::short_clock(&commit.time).unwrap_or_else(|| "--:--".into());
            lines.push(Line::from(Span::styled(
                format!("Commit {} at {clock}", commit.short_sha),
                theme.accent(),
            )));
            lines.push(Line::from(commit.subject.clone()));
            lines.push(Line::from(Span::styled(
                format!("Prompts recorded: {}", commit.prompts.len()),
                theme.muted(),
            )));
            push_check_lines(&mut lines, &commit.checks, theme);
            if !commit.files.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("Files ({}):", commit.files.len()),
                    theme.muted(),
                )));
                for f in commit.files.iter().take(6) {
                    lines.push(Line::from(format!("  {f}")));
                }
                if commit.files.len() > 6 {
                    lines.push(Line::from(Span::styled(
                        format!("  … +{} more", commit.files.len() - 6),
                        theme.muted(),
                    )));
                }
            }
        }
        Some(RowKind::Seam { status, label, .. }) => {
            lines.push(Line::from(Span::styled(
                format!("Gap check ({label})"),
                theme.accent(),
            )));
            lines.push(seam_detail_line("Status: ", status, theme));
            if let SeamStatus::Changed { files, .. } = status {
                for f in files.iter().take(8) {
                    lines.push(Line::from(format!(
                        "  {} (+{} -{})",
                        f.path, f.added, f.removed
                    )));
                }
                lines.push(Line::from(Span::styled(
                    "Press Enter or d to inspect exact diff.",
                    theme.muted(),
                )));
            }
        }
        Some(RowKind::File {
            stat, has_counts, ..
        }) => {
            lines.push(Line::from(Span::styled(stat.path.clone(), theme.accent())));
            if stat.binary {
                lines.push(Line::from(Span::styled("Binary file", theme.muted())));
            } else if *has_counts {
                lines.push(Line::from(format!("+{} -{}", stat.added, stat.removed)));
            } else {
                lines.push(Line::from(Span::styled(
                    "File touched in commit",
                    theme.muted(),
                )));
            }
            lines.push(Line::from(Span::styled(
                "Press Enter or d to view inline diff.",
                theme.muted(),
            )));
        }
        Some(RowKind::ActiveHeader) | None => {
            let a = &session.chain.active;
            lines.push(Line::from(Span::styled(
                "Active uncommitted work",
                theme.accent(),
            )));
            lines.push(seam_detail_line("Live seam:   ", &a.live_seam, theme));
            if a.overlaps.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled("Overlap:     ", theme.muted()),
                    Span::styled("✓ none", theme.ok()),
                ]));
            } else {
                for ov in &a.overlaps {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "~ Overlap: {} (settled in {} {})",
                            ov.path, ov.settled_sha, ov.settled_subject
                        ),
                        theme.warn(),
                    )));
                }
            }
            push_check_lines(&mut lines, &a.checks, theme);
            if !a.uncommitted_files.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("Uncommitted files ({}):", a.uncommitted_files.len()),
                    theme.muted(),
                )));
                for f in a.uncommitted_files.iter().take(6) {
                    lines.push(Line::from(format!(
                        "  {} (+{} -{})",
                        f.path, f.added, f.removed
                    )));
                }
                if a.uncommitted_files.len() > 6 {
                    lines.push(Line::from(Span::styled(
                        format!("  … +{} more", a.uncommitted_files.len() - 6),
                        theme.muted(),
                    )));
                }
            }
        }
    }

    let panel = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::bordered()
            .title(" Can you trust it? ")
            .border_style(theme.muted())
            .padding(Padding::horizontal(1)),
    );
    frame.render_widget(panel, area);
}

fn seam_detail_line(prefix: &'static str, status: &SeamStatus, theme: Theme) -> Line<'static> {
    let (text, style) = match status {
        SeamStatus::Clean => ("✓ verified clean".to_string(), theme.ok()),
        SeamStatus::Changed {
            files, head_moved, ..
        } => {
            let extra = if *head_moved { " (HEAD moved)" } else { "" };
            (
                format!("! {} file(s) changed outside prompt{extra}", files.len()),
                theme.warn(),
            )
        }
        SeamStatus::SharedDirAmbiguous => {
            ("~ shared dir — seam ambiguous".to_string(), theme.warn())
        }
        SeamStatus::NotChecked(reason) => (format!("? not checked ({reason})"), theme.muted()),
    };
    Line::from(vec![
        Span::styled(prefix, theme.muted()),
        Span::styled(text, style),
    ])
}

fn push_check_lines(
    lines: &mut Vec<Line<'static>>,
    checks: &[crate::chain::CheckRecord],
    theme: Theme,
) {
    if checks.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("Checks:      ", theme.muted()),
            Span::styled("? not checked", theme.muted()),
        ]));
        return;
    }
    lines.push(Line::from(Span::styled("Checks:", theme.muted())));
    for check in checks.iter().rev().take(4) {
        let clock = protocol::short_clock(&check.time).unwrap_or_else(|| "--:--".into());
        lines.push(Line::from(vec![
            Span::styled(format!("  {clock} {}  ", check.cmd), Style::new()),
            Span::styled(check_label(&check.status), theme.check_style(&check.status)),
        ]));
    }
}

/// Depth 3 Inline Diff Viewer.
fn draw_diff(frame: &mut Frame, area: Rect, diff: &DiffView, theme: Theme) {
    let [header_area, body_area, help_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);

    let total = diff.lines.len().max(1);
    let pos = (diff.scroll + 1).min(total);
    let header = Line::from(vec![
        Span::styled(" diff · ", theme.accent()),
        Span::raw(diff.title.clone()),
        Span::styled(format!("  ({pos}/{total})"), theme.muted()),
    ]);
    frame.render_widget(header, header_area);

    let block = Block::bordered()
        .border_style(theme.muted())
        .padding(Padding::horizontal(1));
    let inner = block.inner(body_area);
    frame.render_widget(block, body_area);

    let visible: Vec<Line<'static>> = diff
        .lines
        .iter()
        .skip(diff.scroll)
        .take(inner.height as usize)
        .map(|l| style_diff_line(l, theme))
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);

    frame.render_widget(
        Line::from(Span::styled(
            " ↑/↓ scroll  PgUp/PgDn page  Esc/d back  q quit",
            theme.muted(),
        )),
        help_area,
    );
}

fn style_diff_line(line: &str, theme: Theme) -> Line<'static> {
    let clean = sanitize_diff_line(line);
    let style = if clean.starts_with('+') && !clean.starts_with("+++") {
        theme.ok()
    } else if clean.starts_with('-') && !clean.starts_with("---") {
        theme.err()
    } else if clean.starts_with("@@") {
        theme.accent()
    } else if clean.starts_with("diff ") || clean.starts_with("---") || clean.starts_with("+++") {
        theme.muted()
    } else {
        Style::new()
    };
    Line::from(Span::styled(clean, style))
}

/// Expands tabs to 4 spaces and strips raw control characters so diffs never corrupt box borders.
fn sanitize_diff_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        if ch == '\t' {
            out.push_str("    ");
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

/// Strips control characters from single-line labels/prompts.
fn sanitize_inline(text: &str) -> String {
    text.chars()
        .map(|ch| if ch == '\t' { ' ' } else { ch })
        .filter(|ch| !ch.is_control())
        .collect()
}

fn format_attention(
    state: AttentionState,
    reason: Option<&str>,
    connected: bool,
    theme: Theme,
) -> (String, Style) {
    if !connected {
        return ("? hooks off".to_string(), theme.muted());
    }
    match state {
        AttentionState::Waiting => {
            let msg = match reason {
                Some(r) if !r.trim().is_empty() => format!("! WAIT: {r}"),
                _ => "! WAITING for you".to_string(),
            };
            (msg, theme.warn())
        }
        AttentionState::Working => ("● working".to_string(), theme.accent()),
        AttentionState::Idle => ("idle".to_string(), theme.muted()),
    }
}

fn format_help_line(width: u16, note: Option<&str>, strip: bool, theme: Theme) -> Line<'static> {
    if let Some(note) = note {
        return Line::from(Span::styled(format!(" {note}"), theme.accent()));
    }
    let text = if width < 45 {
        " ↑/↓  Enter  d diff  q quit"
    } else if strip {
        " 1-4 session  [/] pin slot  r refresh  q quit"
    } else {
        " 1-4 session  [/] pin  ↑/↓ move  ▸/▾ Enter/←/→  d diff  r refresh  q quit"
    };
    Line::from(Span::styled(text, theme.muted()))
}

fn get_prompt(session: &SessionView, commit_idx: Option<usize>, prompt_idx: usize) -> &PromptTurn {
    match commit_idx {
        Some(ci) => &session.chain.commits[ci].prompts[prompt_idx],
        None => &session.chain.active.prompts[prompt_idx],
    }
}

fn sum_stats(files: &[crate::git::FileStat]) -> (usize, usize) {
    files
        .iter()
        .fold((0, 0), |(a, r), f| (a + f.added, r + f.removed))
}

fn one_line_snippet(text: &str, max_chars: usize) -> String {
    let first = sanitize_inline(
        text.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(""),
    );
    let count = first.chars().count();
    if count <= max_chars {
        first
    } else {
        let mut s: String = first.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chain::{self, SessionMeta},
        git::{CommitInfo, FileStat, LiveRepoState},
        protocol::{Event, EventPayload, GitSnapshot, PROTOCOL_VERSION},
    };
    use ratatui::{Terminal, backend::TestBackend};

    fn render(app: &App, width: u16, height: u16, theme: Theme) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| draw_with_theme(f, app, theme)).unwrap();
        terminal.backend().to_string()
    }

    fn rich_app() -> App {
        let commits = vec![CommitInfo {
            sha: "0f142ae000".to_string(),
            short_sha: "0f142ae".to_string(),
            parent_sha: None,
            time: "2026-12-22T21:35:00-08:00".to_string(),
            tree: "t1".to_string(),
            subject: "Start calm UI".to_string(),
            files: vec!["src/ui.rs".to_string()],
        }];
        let events = vec![
            Event {
                v: PROTOCOL_VERSION,
                time: "2026-12-22T21:38:00-08:00".to_string(),
                harness: "claude".to_string(),
                session_id: "s1".to_string(),
                repo: "C:/dev/promptseam".to_string(),
                slot: Some(1),
                payload: EventPayload::PromptStart {
                    prompt: "Add dropdown layers".to_string(),
                    git: Some(GitSnapshot {
                        head: Some("0f142ae000".to_string()),
                        tree: Some("t1".to_string()),
                    }),
                },
            },
            Event {
                v: PROTOCOL_VERSION,
                time: "2026-12-22T21:39:00-08:00".to_string(),
                harness: "claude".to_string(),
                session_id: "s1".to_string(),
                repo: "C:/dev/promptseam".to_string(),
                slot: Some(1),
                payload: EventPayload::PromptEnd {
                    git: Some(GitSnapshot {
                        head: Some("0f142ae000".to_string()),
                        tree: Some("t2".to_string()),
                    }),
                },
            },
        ];
        let live = LiveRepoState {
            branch: Some("main".to_string()),
            head: Some("0f142ae000".to_string()),
            tree: Some("t2".to_string()),
        };
        let chain = chain::build_chain(
            &commits,
            &events,
            &live,
            &SessionMeta {
                harness: Some("claude".to_string()),
                session_id: Some("s1".to_string()),
                ..SessionMeta::default()
            },
            |from, to| {
                if from == "t1" && to == "t2" {
                    vec![FileStat {
                        path: "src/ui.rs".to_string(),
                        added: 12,
                        removed: 3,
                        binary: false,
                    }]
                } else {
                    Vec::new()
                }
            },
        );
        App::from_sessions(vec![SessionView {
            label: "promptseam".to_string(),
            repo: "C:/dev/promptseam".to_string(),
            git_dir: "C:/dev/promptseam/.git".to_string(),
            session_id: Some("s1".to_string()),
            slot: Some(1),
            chain,
        }])
    }

    #[test]
    fn wide_full_mode_shows_chain_needs_trust_and_timestamps() {
        let app = rich_app();
        let screen = render(&app, 110, 20, Theme { color: true });
        assert!(screen.contains("promptseam"));
        assert!(screen.contains("safe 0f142ae 21:35"));
        assert!(screen.contains("Start calm UI"));
        assert!(screen.contains("21:38"));
        assert!(screen.contains("Add dropdown layers"));
        assert!(screen.contains("Needs you"));
        assert!(screen.contains("Can you trust it?"));
        assert!(screen.contains("? not checked"));
    }

    #[test]
    fn strip_mode_renders_compact_rows_for_2x2_grid() {
        let app = rich_app();
        let screen = render(&app, 100, 5, Theme::mono());
        assert!(screen.contains("[1]"));
        assert!(screen.contains("promptseam/main"));
        assert!(screen.contains("safe 0f142ae 21:35"));
        assert!(screen.contains("seams ✓"));
        assert!(screen.contains("checks ?"));
    }

    #[test]
    fn inline_diff_renders_cleanly_in_mono_and_color() {
        let mut app = rich_app();
        app.diff = Some(DiffView {
            title: "Gap diff".to_string(),
            lines: vec![
                "@@ -1,2 +1,3 @@".to_string(),
                " hello".to_string(),
                "+world".to_string(),
                "-old".to_string(),
            ],
            scroll: 0,
        });
        let screen = render(&app, 80, 12, Theme::mono());
        assert!(screen.contains("Gap diff"));
        assert!(screen.contains("+world"));
        assert!(screen.contains("-old"));
    }

    #[test]
    fn empty_state_does_not_claim_all_clear() {
        let app = App::from_sessions(Vec::new());
        let screen = render(&app, 80, 12, Theme { color: true });
        assert!(screen.contains("Not connected"));
        assert!(screen.contains("q quit"));
    }

    #[test]
    fn survives_tiny_and_narrow_windows() {
        let app = rich_app();
        for (w, h) in [(1, 1), (5, 2), (20, 4), (45, 7), (60, 14), (83, 18)] {
            render(&app, w, h, Theme { color: true });
            render(&app, w, h, Theme::mono());
        }
    }

    #[test]
    fn narrow_pane_surfaces_waiting_attention_banner() {
        let mut app = rich_app();
        app.sessions[0].chain.attention = AttentionState::Waiting;
        app.sessions[0].chain.attention_reason = Some("Approve bash".to_string());
        let screen = render(&app, 64, 16, Theme::mono());
        assert!(screen.contains("! WAIT: Approve bash"));
    }

    #[test]
    fn active_header_does_not_stutter_and_diff_sanitizes_tabs_and_control_chars() {
        let mut app = rich_app();
        app.sessions[0].chain.active.heading = None;
        let screen = render(&app, 100, 16, Theme::mono());
        assert!(!screen.contains("Active: Active"));
        assert!(screen.contains("● Active"));

        app.diff = Some(DiffView {
            title: "Makefile".to_string(),
            lines: vec!["+\t\x1b[31mbuild\x07".to_string()],
            scroll: 0,
        });
        let diff_screen = render(&app, 80, 10, Theme::mono());
        assert!(diff_screen.contains("+    [31mbuild"));
        assert!(!diff_screen.contains('\t'));
        assert!(!diff_screen.contains('\x1b'));
        assert!(!diff_screen.contains('\x07'));
    }
}

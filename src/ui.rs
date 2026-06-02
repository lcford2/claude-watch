use ansi_to_tui::IntoText;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph},
    Frame,
};

use crate::app::{App, InputMode};
use crate::session::SessionStatus;

/// Top-level render function. Splits the screen into a two-column layout
/// with a bottom bar (footer or compose bar), then delegates to helpers.
pub fn render(f: &mut Frame, app: &App, left_width_pct: u16) {
    let area = f.area();

    // In compose mode the bottom bar is taller (input + hints).
    let bottom_height = match app.mode {
        InputMode::Normal | InputMode::Filter | InputMode::Interact | InputMode::Help => 1,
        InputMode::Compose => 5,
    };

    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(bottom_height)])
        .split(area);
    let body = outer[0];
    let bottom = outer[1];

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(left_width_pct),
            Constraint::Percentage(100u16.saturating_sub(left_width_pct)),
        ])
        .split(body);
    let left = cols[0];
    let right = cols[1];

    let left_split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(11)])
        .split(left);

    render_session_list(f, app, left_split[0]);
    render_stats(f, app, left_split[1]);
    render_preview(f, app, right);

    match app.mode {
        // Help overlays the normal view, so the footer stays underneath it.
        InputMode::Normal | InputMode::Help => render_footer(f, app, bottom),
        InputMode::Compose => render_compose(f, app, bottom),
        InputMode::Filter => render_filter_bar(f, app, bottom),
        InputMode::Interact => render_interact_bar(f, app, bottom),
    }

    if app.mode == InputMode::Help {
        render_help(f, area);
    }
}

fn status_glyph(status: &SessionStatus) -> (&'static str, Color) {
    match status {
        SessionStatus::Working => ("●", Color::Green),
        SessionStatus::NeedsInput => ("●", Color::Magenta),
        SessionStatus::WaitingApproval => ("●", Color::Yellow),
        SessionStatus::Compacting => ("●", Color::Cyan),
        SessionStatus::Idle => ("●", Color::Blue),
    }
}

fn status_label(status: &SessionStatus) -> &'static str {
    match status {
        SessionStatus::Working => "working",
        SessionStatus::NeedsInput => "needs input",
        SessionStatus::WaitingApproval => "approval",
        SessionStatus::Compacting => "compacting",
        SessionStatus::Idle => "idle",
    }
}

fn render_session_list(f: &mut Frame, app: &App, area: Rect) {
    let visible = app.visible_sessions();
    let items: Vec<ListItem> = if visible.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "No Claude sessions found",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        visible
            .iter()
            .map(|s| {
                let (glyph, color) = status_glyph(&s.status);
                let approval = if s.approval { " ⚡" } else { "" };
                let line = Line::from(vec![
                    Span::styled(glyph, Style::default().fg(color)),
                    Span::raw(" "),
                    Span::raw(s.name.clone()),
                    Span::styled(
                        approval,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]);
                ListItem::new(line)
            })
            .collect()
    };

    let list = List::new(items)
        .block(
            Block::default()
                .title(aggregate_title(app))
                .borders(Borders::ALL),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    let mut state = ListState::default();
    if !visible.is_empty() {
        state.select(Some(app.selected));
    }
    f.render_stateful_widget(list, area, &mut state);
}

fn render_stats(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default().title(" Stats ").borders(Borders::ALL);
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let Some(session) = app.selected_session() else {
        return;
    };

    let Some(stats) = &session.stats else {
        f.render_widget(
            Paragraph::new(" no transcript").style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // 0: header (session name)
            Constraint::Length(1), // 1: model
            Constraint::Length(1), // 2: tokens
            Constraint::Length(1), // 3: gauge
            Constraint::Length(1), // 4: cost
            Constraint::Length(1), // 5: tools
            Constraint::Length(1), // 6: status
            Constraint::Length(1), // 7: duration
            Constraint::Length(1), // 8: pending request (tool info)
            Constraint::Min(0),
        ])
        .split(inner);

    f.render_widget(
        Paragraph::new(format!(" {}", session.name))
            .style(Style::default().add_modifier(Modifier::BOLD)),
        rows[0],
    );

    f.render_widget(
        Paragraph::new(format!(" Model  {}", pretty_model(&stats.model)))
            .style(Style::default().fg(Color::Magenta)),
        rows[1],
    );

    f.render_widget(
        Paragraph::new(format!(
            " Tokens {}/{}",
            format_tokens(stats.input_tokens),
            format_tokens(stats.context_limit),
        )),
        rows[2],
    );

    let pct = if stats.context_limit == 0 {
        0
    } else {
        ((stats.input_tokens as f64 / stats.context_limit as f64) * 100.0).min(100.0) as u16
    };
    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(gauge_color(pct)))
        .percent(pct)
        .label(format!("{pct}%"));
    f.render_widget(gauge, rows[3]);

    f.render_widget(
        Paragraph::new(format!(" Cost   ${:.2}", stats.cost_usd)),
        rows[4],
    );
    f.render_widget(
        Paragraph::new(format!(" Tools  {}", stats.tool_calls)),
        rows[5],
    );

    let (_, color) = status_glyph(&session.status);
    f.render_widget(
        Paragraph::new(format!(" Status {}", status_label(&session.status)))
            .style(Style::default().fg(color)),
        rows[6],
    );

    if let Some(start) = &stats.start_time {
        if let Ok(elapsed) = start.elapsed() {
            f.render_widget(
                Paragraph::new(format!(" Uptime {}", format_duration(elapsed))),
                rows[7],
            );
        }
    }

    if let Some(req) = app.selected_pending_request() {
        let summary = format_tool_request(&req.tool_name, &req.tool_input);
        f.render_widget(
            Paragraph::new(format!(" Asking {summary}")).style(Style::default().fg(Color::Yellow)),
            rows[8],
        );
    }
}

/// Shorten a Claude model identifier for display: strips the redundant
/// `claude-` prefix and leaves the version + optional `[1m]` variant tag
/// alone. `"claude-opus-4-6[1m]"` -> `"opus-4-6[1m]"`.
fn pretty_model(model: &str) -> String {
    if model.is_empty() {
        return "—".to_string();
    }
    model.strip_prefix("claude-").unwrap_or(model).to_string()
}

fn aggregate_title(app: &App) -> Line<'static> {
    if app.sessions.is_empty() {
        return Line::from(" Sessions ");
    }
    let total = app.sessions.len();
    let visible = app.visible_sessions().len();
    let total_cost: f64 = app
        .sessions
        .iter()
        .filter_map(|s| s.stats.as_ref())
        .map(|st| st.cost_usd)
        .sum();
    let total_tools: u64 = app
        .sessions
        .iter()
        .filter_map(|s| s.stats.as_ref())
        .map(|st| st.tool_calls)
        .sum();

    // Lead with attention badges so a session needing the user can't hide in
    // a long list: a yellow ⚡ for actionable approvals, then a magenta ● for
    // finished turns awaiting a reply — colours that match the list glyphs.
    let approvals = app.attention_count();
    let needs = app.needs_input_count();
    let mut spans: Vec<Span> = vec![Span::raw(" ")];
    if approvals > 0 {
        spans.push(Span::styled(
            format!("\u{26a1}{approvals} "),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if needs > 0 {
        spans.push(Span::styled(
            format!("\u{25cf}{needs} "),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if approvals > 0 || needs > 0 {
        spans.push(Span::raw("\u{00b7} "));
    }

    let rest = if !app.filter.is_empty() {
        format!("Sessions ({visible}/{total}) \u{00b7} /{} ", app.filter)
    } else if total_cost > 0.005 {
        format!("Sessions ({total}) \u{00b7} ${total_cost:.2} \u{00b7} {total_tools} tools ")
    } else {
        format!("Sessions ({total}) ")
    };
    spans.push(Span::raw(rest));
    Line::from(spans)
}

fn gauge_color(pct: u16) -> Color {
    if pct < 60 {
        Color::Green
    } else if pct < 85 {
        Color::Yellow
    } else {
        Color::Red
    }
}

/// Summarize a pending tool request for display: "Bash: npm test" or
/// "Edit: src/main.rs" — truncated to keep it on one line.
fn format_tool_request(tool_name: &str, tool_input: &serde_json::Value) -> String {
    let detail = if let Some(cmd) = tool_input.get("command").and_then(|v| v.as_str()) {
        cmd.to_string()
    } else if let Some(path) = tool_input.get("file_path").and_then(|v| v.as_str()) {
        path.to_string()
    } else {
        String::new()
    };
    if detail.is_empty() {
        tool_name.to_string()
    } else if detail.len() > 40 {
        format!("{}: {}...", tool_name, &detail[..40])
    } else {
        format!("{tool_name}: {detail}")
    }
}

fn format_duration(d: std::time::Duration) -> String {
    let total_secs = d.as_secs();
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{}m", mins.max(1))
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{}k", n / 1_000)
    } else {
        format!("{n}")
    }
}

fn render_preview(f: &mut Frame, app: &App, area: Rect) {
    // While interacting, brighten the border and title so it's unmistakable
    // that keystrokes are going to the pane rather than to claude-watch.
    let block = if app.mode == InputMode::Interact {
        let name = app
            .selected_session()
            .map(|s| s.name.as_str())
            .unwrap_or("");
        Block::default()
            .title(format!(" ● INTERACT → {name} "))
            .borders(Borders::ALL)
            .border_style(
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
    } else {
        Block::default().title(" Preview ").borders(Borders::ALL)
    };
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 || app.preview_bytes.is_empty() {
        return;
    }

    // Parse the captured ANSI bytes into styled ratatui Text. `ansi-to-tui`
    // turns each `\n`-delimited line into a Line with styled Spans; it does
    // not emulate cursor movement, which is exactly what we want for a
    // static snapshot. No width assumptions — the renderer decides what
    // fits and truncates the rest.
    let text: Text =
        app.preview_bytes.clone().into_text().unwrap_or_else(|_| {
            Text::raw(String::from_utf8_lossy(&app.preview_bytes).into_owned())
        });

    // Auto-scroll so the most recent rows are always on-screen, and let
    // Ctrl-u/d step the viewport back into history.
    let total_lines = text.lines.len() as u16;
    let bottom = total_lines.saturating_sub(inner.height);
    let offset = bottom.saturating_sub(app.preview_scroll);

    let paragraph = Paragraph::new(text).scroll((offset, 0));
    f.render_widget(paragraph, inner);
}

fn render_footer(f: &mut Frame, app: &App, area: Rect) {
    // Transient status message (e.g. "approved repo-alpha") takes priority.
    if let Some(msg) = app.active_status_message() {
        let p = Paragraph::new(format!(" {msg}")).style(
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        );
        f.render_widget(p, area);
        return;
    }
    // When the selected session is awaiting approval, show Y/N hints.
    let has_approval = app.selected_session().map(|s| s.approval).unwrap_or(false);
    let text = if has_approval {
        " [Y] approve  [N] respond  [a] next ⚡/●  [Tab] interact  [?] help  [q] quit"
    } else {
        " [j/k] nav  [a] next ⚡/●  [/] filter  [i] compose  [Tab] interact  [Enter] attach  [?] help  [q] quit"
    };
    let p = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    f.render_widget(p, area);
}

fn render_interact_bar(f: &mut Frame, app: &App, area: Rect) {
    let name = app
        .selected_session()
        .map(|s| s.name.clone())
        .unwrap_or_default();
    let line = Line::from(vec![
        Span::styled(
            " INTERACT ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" → {name}  "),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "keys go to Claude \u{00b7} Ctrl-o exit",
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

/// A centered rectangle `width`×`height` within `area`, clamped so it always
/// fits even on a small terminal.
fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    }
}

/// Render the modal help overlay: a centered popup listing every keybinding,
/// grouped by section. Sourced from [`crate::input::KEY_HELP`] so it can't
/// drift from the actual bindings.
fn render_help(f: &mut Frame, area: Rect) {
    use crate::input::KEY_HELP;

    const KEY_COL: usize = 16;

    let mut lines: Vec<Line> = Vec::new();
    let mut section = "";
    for entry in KEY_HELP {
        if entry.section != section {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                entry.section,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            section = entry.section;
        }
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {:<width$}", entry.keys, width = KEY_COL),
                Style::default().fg(Color::Yellow),
            ),
            Span::raw(entry.desc),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        format!("  {:<width$}close", "? / Esc / q", width = KEY_COL),
        Style::default().fg(Color::DarkGray),
    )));

    // Size to the widest content row (+ borders), clamped to the screen.
    let content_w = KEY_HELP
        .iter()
        .map(|e| 2 + KEY_COL + e.desc.len())
        .max()
        .unwrap_or(40);
    let width = (content_w as u16).saturating_add(4);
    let height = lines.len() as u16 + 2;
    let popup = centered_rect(width, height, area);

    let block = Block::default()
        .title(" Help ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    f.render_widget(Clear, popup);
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

fn render_filter_bar(f: &mut Frame, app: &App, area: Rect) {
    let text = format!(" /{}", app.filter);
    let p = Paragraph::new(text).style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    f.render_widget(p, area);
}

fn render_compose(f: &mut Frame, app: &App, area: Rect) {
    // Layout: header (1) + textarea (3) + hints (1) = 5 rows.
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    // Header — bright indicator of the target session.
    let header = Line::from(vec![
        Span::styled(
            " COMPOSE ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("→ {}", app.compose_target),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ]);
    f.render_widget(Paragraph::new(header), chunks[0]);

    // TextArea widget.
    if let Some(ta) = &app.textarea {
        f.render_widget(ta, chunks[1]);
    }

    // Hint bar.
    let hints = " Esc cancel  Enter send  Alt+Enter newline";
    f.render_widget(
        Paragraph::new(hints).style(Style::default().fg(Color::DarkGray)),
        chunks[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use ratatui::{backend::TestBackend, Terminal};
    use std::path::PathBuf;
    use std::time::Duration;

    /// An app with one waiting session, visible (so the list, badge, stats,
    /// and selection paths are all exercised). `filter_push`/`pop` is the
    /// public route to rebuild the visible index list without tmux.
    fn populated_app() -> App {
        let mut app = App::new(Duration::from_millis(2000), Duration::from_millis(500));
        app.sessions.push(Session {
            pane_id: "p0".into(),
            cwd: PathBuf::from("/tmp/proj"),
            name: "proj".into(),
            status: SessionStatus::WaitingApproval,
            approval: true,
            stats: None,
        });
        app.filter_push('p');
        app.filter_pop();
        app
    }

    fn render_at(app: &App, w: u16, h: u16) {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| render(f, app, 30)).unwrap();
    }

    #[test]
    fn every_mode_renders_without_panicking() {
        let modes = [
            InputMode::Normal,
            InputMode::Filter,
            InputMode::Interact,
            InputMode::Compose,
            InputMode::Help,
        ];
        for mode in modes {
            let mut app = populated_app();
            app.mode = mode;
            // A roomy terminal and a cramped one, which stresses the help
            // overlay's centered-rect clamping and the bottom-bar layout.
            render_at(&app, 100, 30);
            render_at(&app, 8, 3);
        }
    }

    #[test]
    fn help_overlay_draws_its_title() {
        let mut app = populated_app();
        app.mode = InputMode::Help;
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| render(f, &app, 30)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let dump: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(dump.contains("Help"), "help overlay title not drawn");
        assert!(
            dump.contains("interact in the preview"),
            "help body missing"
        );
    }
}

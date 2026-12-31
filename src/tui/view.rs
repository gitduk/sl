//! Screen layout: table, log pane, status bar and the open overlay.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::state::{App, Level, Mode};
use super::{dialogs, editor, logs, table, theme as t};

pub fn draw(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let log_height = if area.height >= 24 {
        (area.height / 5).max(6)
    } else {
        3
    };
    let max_hint_rows = usize::from(area.height.saturating_sub(log_height + 5 + 1)).max(1);
    let mut hint_lines = build_hint_lines(app, area.width.saturating_sub(2));
    if hint_lines.len() > max_hint_rows {
        hint_lines.truncate(max_hint_rows);
    }
    let status_height = u16::try_from(hint_lines.len())
        .unwrap_or(1)
        .saturating_add(1);
    let chunks = Layout::vertical([
        Constraint::Min(5),
        Constraint::Length(log_height),
        Constraint::Length(status_height),
    ])
    .split(area);

    table::draw(f, app, chunks[0]);
    logs::draw(f, app, chunks[1]);
    draw_status(f, app, chunks[2], hint_lines);

    match &app.mode {
        Mode::Normal => {}
        Mode::Editor(_) => editor::draw(f, app, popup(area, 78, 12)),
        Mode::Confirm(_) => dialogs::draw_confirm(f, app, popup(area, 60, 10)),
        Mode::Help => dialogs::draw_help(f, app, popup(area, 78, 22)),
    }
}

fn build_hint_lines(app: &App, max_width: u16) -> Vec<Line<'static>> {
    let budget = usize::from(max_width);
    if app.filtering {
        let suffix = "  enter: keep  esc: clear";
        let show_suffix = budget >= 2 + Span::raw(suffix).width();
        let reserved = 2 + if show_suffix {
            Span::raw(suffix).width()
        } else {
            0
        };
        let shown = tail_to_width(&app.filter, budget.saturating_sub(reserved));
        let mut spans = vec![
            Span::styled("/", Style::default().fg(t::WARNING)),
            Span::styled(shown, Style::default().fg(t::TEXT)),
            Span::styled("▏", Style::default().fg(t::PRIMARY)),
        ];
        if show_suffix {
            spans.push(Span::styled(suffix, Style::default().fg(t::MUTED)));
        }
        return vec![Line::from(spans)];
    }

    let mut lines = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut width = 0usize;
    for binding in super::keys::BINDINGS {
        let Some(label) = binding.bar else {
            continue;
        };
        let sep = if current.is_empty() { "" } else { "  " };
        let suffix = format!(" {label}");
        let item_width =
            Span::raw(sep).width() + Span::raw(binding.keys).width() + Span::raw(&suffix).width();
        if !current.is_empty() && budget > 0 && width + item_width > budget {
            lines.push(Line::from(current));
            current = Vec::new();
            width = 0;
        }
        if !current.is_empty() {
            current.push(Span::raw("  "));
            width += 2;
        }
        current.push(Span::styled(
            binding.keys,
            Style::default().fg(t::WARNING).add_modifier(Modifier::BOLD),
        ));
        current.push(Span::styled(suffix, Style::default().fg(t::MUTED)));
        width += Span::raw(binding.keys).width() + Span::raw(label).width() + 1;
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    lines
}

fn tail_to_width(text: &str, max_width: usize) -> String {
    let mut used = 0usize;
    let mut kept = Vec::new();
    for ch in text.chars().rev() {
        let mut buf = [0u8; 4];
        let w = Span::raw(ch.encode_utf8(&mut buf) as &str).width();
        if used + w > max_width {
            break;
        }
        used += w;
        kept.push(ch);
    }
    kept.into_iter().rev().collect()
}

fn draw_status(f: &mut Frame, app: &App, area: Rect, mut lines: Vec<Line<'static>>) {
    let detail = match &app.message {
        Some(message) => Line::from(Span::styled(
            format!(" {}", message.text),
            Style::default().fg(match message.level {
                Level::Info => t::TEXT,
                Level::Success => t::SUCCESS,
                Level::Error => t::ERROR,
            }),
        )),
        None => Line::from(Span::styled(
            format!(" {}", app.path.display()),
            Style::default().fg(t::MUTED),
        )),
    };
    lines.push(detail);

    f.render_widget(
        Paragraph::new(lines).block(
            ratatui::widgets::Block::default().padding(ratatui::widgets::Padding::new(1, 1, 0, 0)),
        ),
        area,
    );
}

/// A fixed-size box in the middle, clamped so a small terminal still shows it.
fn popup(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

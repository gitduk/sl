//! The forwarding table and the summary in its title.

use std::time::{Instant, SystemTime};

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Padding, Paragraph, Row, Table, TableState};

use super::state::App;
use super::theme as t;
use crate::config::Entry;
use crate::forward::Direction;
use crate::sessions::Status;

/// Every word the State cell can show; the column is as wide as the longest.
const STATES: [&str; 6] = ["disabled", "starting", "waiting", "stopped", "failed", "up"];

/// What a row reads as before the engine has said anything about it.
const UNKNOWN: Status = Status::Stopped;

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    if app.config.forward.is_empty() && app.filter.is_empty() {
        let hint = Paragraph::new(vec![
            Line::from(""),
            Line::from(t::muted("  No forwards yet")),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Press ", Style::default().fg(t::MUTED)),
                Span::styled(
                    "a",
                    Style::default().fg(t::WARNING).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" to add one, e.g. ", Style::default().fg(t::MUTED)),
                Span::styled("host:8000", Style::default().fg(t::PRIMARY)),
            ]),
        ])
        .block(Block::default().padding(Padding::new(1, 1, 1, 0)));
        f.render_widget(hint, area);
        return;
    }

    let layout = column_layout(app, area.width);
    let header_labels = ["", "Host", "Listen", "Target", "State", "Up", "Retry"];
    let header = Row::new(
        layout
            .iter()
            .map(|&(idx, _)| Cell::from(header_labels[idx])),
    )
    .style(Style::default().fg(t::MUTED).add_modifier(Modifier::BOLD));

    let visible = app.visible();
    let mut rows = Vec::with_capacity(visible.len());
    for index in visible {
        let Some(entry) = app.config.forward.get(index) else {
            continue;
        };
        let all_cells = cells(app, entry);
        let kept: Vec<Cell<'static>> = layout
            .iter()
            .map(|&(idx, _)| all_cells[idx].clone())
            .collect();
        rows.push(Row::new(kept));
    }

    let constraints: Vec<Constraint> = layout
        .iter()
        .map(|&(_, width)| Constraint::Length(width))
        .collect();
    let table = Table::new(rows, constraints)
        .header(header)
        .column_spacing(2)
        .block(Block::bordered().title(title(app)))
        .row_highlight_style(Style::default().bg(t::HIGHLIGHT_BG));

    let mut state = TableState::default();
    state.select(Some(app.selected));
    f.render_stateful_widget(table, area, &mut state);
}

/// Column widths and visible columns: fits the terminal width by shrinking
/// flexible columns first, and drops low-priority columns only below 47 cols
/// so `State` stays visible even on tiny terminals.
fn column_layout(app: &App, area_width: u16) -> Vec<(usize, u16)> {
    let mut host = span_width("Host");
    let mut listen = span_width("Listen");
    let mut target = span_width("Target");
    for entry in &app.config.forward {
        host = host.max(span_width(entry.spec.host.as_str()));
        listen = listen.max(span_width(&entry.spec.listen_display()));
        target = target.max(span_width(&entry.spec.target_display()));
    }
    let state = STATES
        .iter()
        .map(|word| span_width(word))
        .max()
        .unwrap_or(0)
        .max(span_width("State"));
    // Up fits `17h47`; Retry fits `#17280 17h47`, a day of 5s retries.
    let mut cols: Vec<(usize, u16)> = vec![
        (0, 3),
        (1, host),
        (2, listen),
        (3, target),
        (4, state),
        (5, 5),
        (6, 12),
    ];

    let needed = |cols: &[(usize, u16)]| -> u16 {
        let gaps = u16::try_from(cols.len().saturating_sub(1))
            .unwrap_or(0)
            .saturating_mul(2);
        let widths = cols.iter().map(|&(_, w)| w).fold(0u16, u16::saturating_add);
        2u16.saturating_add(gaps).saturating_add(widths)
    };

    for (target_idx, floor) in [(1usize, 4u16), (3, 6), (2, 5), (6, 5), (5, 2)] {
        let total = needed(&cols);
        if total <= area_width {
            return cols;
        }
        if let Some((_, width)) = cols.iter_mut().find(|(idx, _)| *idx == target_idx) {
            let drop = width.saturating_sub(floor).min(total - area_width);
            *width -= drop;
        }
    }

    // Below the minimum floor (47 cols), drop lower-priority columns so State fits.
    for drop_idx in [6usize, 5, 3, 2, 1] {
        if needed(&cols) <= area_width {
            break;
        }
        cols.retain(|&(idx, _)| idx != drop_idx);
    }
    cols
}

fn span_width(text: &str) -> u16 {
    u16::try_from(Span::raw(text).width()).unwrap_or(u16::MAX)
}

fn cells(app: &App, entry: &Entry) -> Vec<Cell<'static>> {
    let status = app.status_ref(&entry.spec).unwrap_or(&UNKNOWN);
    let mark_color = match entry.spec.direction {
        Direction::Local => t::SUCCESS,
        Direction::Remote => t::PRIMARY,
    };
    let up = match status {
        Status::Up { since } => elapsed(*since),
        _ => "-".to_string(),
    };
    let retry = match status {
        Status::Waiting { attempt, retry_at } => {
            let left = retry_at.saturating_duration_since(Instant::now()).as_secs();
            format!("#{attempt} {}", compact(left))
        }
        _ => "-".to_string(),
    };
    vec![
        Cell::from(Span::styled(
            format!("[{}]", entry.spec.direction.tag()),
            Style::default().fg(mark_color),
        )),
        Cell::from(Span::styled(
            entry.spec.host.to_string(),
            Style::default().fg(if entry.enabled { t::TEXT } else { t::MUTED }),
        )),
        Cell::from(entry.spec.listen_display()),
        Cell::from(entry.spec.target_display()),
        Cell::from(state_cell(entry, status)),
        Cell::from(Span::styled(up, Style::default().fg(t::MUTED))),
        Cell::from(Span::styled(retry, Style::default().fg(t::MUTED))),
    ]
}

fn state_cell(entry: &Entry, status: &Status) -> Span<'static> {
    if !entry.enabled {
        return Span::styled("disabled", Style::default().fg(t::MUTED));
    }
    match status {
        Status::Starting => Span::styled("starting", Style::default().fg(t::WARNING)),
        Status::Up { .. } => Span::styled("up", Style::default().fg(t::SUCCESS)),
        Status::Failed { .. } => Span::styled("failed", Style::default().fg(t::ERROR)),
        Status::Waiting { .. } => Span::styled("waiting", Style::default().fg(t::WARNING)),
        Status::Stopped => Span::styled("stopped", Style::default().fg(t::MUTED)),
    }
}

fn title(app: &App) -> Line<'static> {
    let statuses: Vec<Status> = app
        .config
        .forward
        .iter()
        .map(|entry| app.status_of(&entry.spec))
        .collect();
    let up = statuses.iter().filter(|status| status.is_up()).count();
    let failed = statuses
        .iter()
        .filter(|status| matches!(status, Status::Failed { .. }))
        .count();
    let mut spans = vec![
        Span::styled(
            " sl ",
            Style::default().fg(t::PRIMARY).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{} rows  ", app.config.forward.len()),
            Style::default().fg(t::MUTED),
        ),
        Span::styled(format!("{up} up"), Style::default().fg(t::SUCCESS)),
    ];
    if failed > 0 {
        spans.push(Span::styled(
            format!("  {failed} failed"),
            Style::default().fg(t::ERROR),
        ));
    }
    if !app.filter.is_empty() {
        spans.push(Span::styled(
            format!("  filter: {}", app.filter),
            Style::default().fg(t::WARNING),
        ));
    }
    Line::from(spans)
}

fn elapsed(since: SystemTime) -> String {
    let secs = SystemTime::now()
        .duration_since(since)
        .map_or(0, |d| d.as_secs());
    compact(secs)
}

/// One unit, so a duration fits a cell: `45s`, `3m`, `2h05`, `7d`.
fn compact(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h{:02}", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_is_compact() {
        let now = SystemTime::now();
        assert_eq!(elapsed(now), "0s");
        assert_eq!(elapsed(now - std::time::Duration::from_secs(90)), "1m");
        assert_eq!(elapsed(now - std::time::Duration::from_mins(65)), "1h05");
    }
}
